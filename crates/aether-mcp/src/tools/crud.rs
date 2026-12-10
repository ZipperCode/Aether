//! Direct foundational CRUD tools for Aether core resources:
//! - `manage_providers` (provider & endpoint CRUD with reference-safety checks)
//! - `manage_provider_keys` (key list/get/RMW update/set_active/archive-before-delete/clear flags)
//! - `manage_provider_models` (provider model CRUD & endpoint binding management)
//! - `manage_global_models` (global model CRUD with native Rust regex & anti-downgrade guardrails)

use crate::domain::triage::write_private_key_archive;
use crate::error::McpError;
use crate::redact::{mask_secret, redact_json_secrets, sha256_prefix12};
use crate::tools::models::model_normalizer::{
    check_mapping_downgrade_violation, validate_mapping_regex,
};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{DryRunPlan, PlannedAction, StepReport, ToolOutput};
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const DEFAULT_BACKUP_DIR: &str = "/tmp/aether-mcp-backups";

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ManageProvidersTool);
    registry.register(ManageProviderKeysTool);
    registry.register(ManageProviderModelsTool);
    registry.register(ManageGlobalModelsTool);
}

// ============================================================================
// Shared helpers
// ============================================================================

fn opt_str(args: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = args
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn require_str(args: &Value, key: &str) -> Result<String, McpError> {
    opt_str(args, &[key]).ok_or_else(|| McpError::InvalidParams(format!("`{key}` is required")))
}

fn opt_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_string_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn deep_merge_json(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            let mut merged = base_map.clone();
            for (k, v) in overlay_map {
                let next = if let Some(existing) = merged.get(k) {
                    deep_merge_json(existing, v)
                } else {
                    v.clone()
                };
                merged.insert(k.clone(), next);
            }
            Value::Object(merged)
        }
        (_, other) => other.clone(),
    }
}

fn extract_provider_obj(summary: &Value) -> &Value {
    summary.get("provider").unwrap_or(summary)
}

fn resolve_backup_dir(ctx: &ToolContext) -> PathBuf {
    ctx.backup_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BACKUP_DIR))
}

async fn find_routing_groups_referencing_token(
    ctx: &ToolContext,
    needle: &str,
) -> Result<Vec<Value>, McpError> {
    let needle_trimmed = needle.trim();
    if needle_trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let groups = match ctx.admin.list_routing_groups().await {
        Ok(g) => g,
        Err(_) => return Ok(Vec::new()),
    };
    let mut hits = Vec::new();
    for g in groups {
        let serialized = g.to_string();
        if serialized.contains(needle_trimmed) {
            hits.push(json!({
                "id": opt_str(&g, &["id"]),
                "name": opt_str(&g, &["name"]),
                "enabled": g.get("enabled").and_then(Value::as_bool),
            }));
        }
    }
    Ok(hits)
}

fn sanitize_key_view(raw: &Value) -> Value {
    let mut redacted = redact_json_secrets(raw);
    if let Some(obj) = redacted.as_object_mut() {
        for field in [
            "api_key",
            "access_token",
            "refresh_token",
            "key",
            "secret",
            "encrypted_key",
        ] {
            if let Some(Value::String(s)) = obj.get(field) {
                let masked = mask_secret(s);
                obj.insert(field.to_string(), Value::String(masked));
            }
        }
    }
    redacted
}

fn extract_mappings_from_global_model(model: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let candidates = [
        model.pointer("/config/model_mappings"),
        model.get("model_mappings"),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(arr) = candidate.as_array() {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !out.iter().any(|existing| existing == s) {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
    out
}

fn validate_global_model_mappings(
    model_name: &str,
    mappings: &[String],
    allow_downgrade: bool,
) -> Result<(), McpError> {
    for pattern in mappings {
        if let Err(reason) = validate_mapping_regex(pattern) {
            return Err(McpError::InvalidParams(format!(
                "invalid Rust regex in model_mappings `{pattern}`: {reason}"
            )));
        }
        if !allow_downgrade {
            if let Err(reason) = check_mapping_downgrade_violation(model_name, pattern) {
                return Err(McpError::InvalidParams(reason));
            }
        }
    }
    Ok(())
}

// ============================================================================
// Tool 1: manage_providers
// ============================================================================

pub struct ManageProvidersTool;

#[async_trait]
impl McpTool for ManageProvidersTool {
    fn name(&self) -> &'static str {
        "manage_providers"
    }

    fn description(&self) -> &'static str {
        "Direct CRUD for Aether providers and provider endpoints (create, update metadata/config/proxy/headers/is_active, delete with active-key & routing-group reference guardrails, and endpoint list/create/update/delete)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "create",
                        "update",
                        "delete",
                        "list_endpoints",
                        "create_endpoint",
                        "update_endpoint",
                        "delete_endpoint"
                    ]
                },
                "provider_id": { "type": "string" },
                "endpoint_id": { "type": "string" },
                "name": { "type": "string" },
                "provider_type": { "type": "string", "description": "Provider type for create (e.g. custom, openai, anthropic, gemini, deepseek, codex, antigravity)." },
                "description": { "type": "string" },
                "base_url": { "type": "string" },
                "api_format": { "type": "string" },
                "is_active": { "type": "boolean" },
                "provider_priority": { "type": "integer" },
                "enable_format_conversion": { "type": "boolean" },
                "keep_priority_on_conversion": { "type": "boolean" },
                "proxy_node_id": { "type": ["string", "null"] },
                "headers": { "type": "object", "description": "Custom HTTP headers for provider or endpoint." },
                "header_rules": { "type": "array", "items": { "type": "object" }, "description": "Endpoint header_rules array." },
                "body_rules": { "type": "array", "items": { "type": "object" }, "description": "Endpoint body_rules array." },
                "pool_advanced": { "type": "object", "description": "Deep-merged into provider pool_advanced." },
                "failover_rules": { "type": "object", "description": "Deep-merged into provider failover_rules." },
                "config": { "type": "object", "description": "Provider or endpoint config object (deep-merged on update)." },
                "patch": { "type": "object", "description": "Additional raw top-level fields merged into create/update payload." },
                "force": {
                    "type": "boolean",
                    "default": false,
                    "description": "Allow deleting a provider even if it still has active keys or routing group references."
                },
                "dry_run": {
                    "type": "boolean",
                    "default": true,
                    "description": "Default true for all mutations; pass false to apply."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = require_str(&args, "action")?;
        let dry_run = opt_bool(&args, "dry_run", true);

        match action.as_str() {
            "create" => self.handle_create(ctx, &args, dry_run).await,
            "update" => self.handle_update(ctx, &args, dry_run).await,
            "delete" => self.handle_delete(ctx, &args, dry_run).await,
            "list_endpoints" => {
                let pid = require_str(&args, "provider_id")?;
                let endpoints = ctx.admin.list_provider_endpoints(&pid).await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Listed {} endpoint(s) for provider {pid}.", endpoints.len()),
                    json!({
                        "action": "list_endpoints",
                        "provider_id": pid,
                        "count": endpoints.len(),
                        "endpoints": redact_json_secrets(&Value::Array(endpoints)),
                    }),
                ))
            }
            "create_endpoint" => self.handle_create_endpoint(ctx, &args, dry_run).await,
            "update_endpoint" => self.handle_update_endpoint(ctx, &args, dry_run).await,
            "delete_endpoint" => self.handle_delete_endpoint(ctx, &args, dry_run).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_providers action `{other}`"
            ))),
        }
    }
}

impl ManageProvidersTool {
    async fn handle_create(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let name = require_str(args, "name")?;
        let mut body = Map::new();
        body.insert("name".into(), Value::String(name.clone()));
        if let Some(pt) = opt_str(args, &["provider_type"]) {
            body.insert("provider_type".into(), Value::String(pt));
        }
        if let Some(desc) = opt_str(args, &["description"]) {
            body.insert("description".into(), Value::String(desc));
        }
        if let Some(url) = opt_str(args, &["base_url"]) {
            body.insert("base_url".into(), Value::String(url));
        }
        if let Some(fmt) = opt_str(args, &["api_format"]) {
            body.insert("api_format".into(), Value::String(fmt));
        }
        for key in [
            "is_active",
            "provider_priority",
            "enable_format_conversion",
            "keep_priority_on_conversion",
            "proxy_node_id",
            "headers",
            "pool_advanced",
            "failover_rules",
            "config",
        ] {
            if let Some(v) = args.get(key) {
                body.insert(key.into(), v.clone());
            }
        }
        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }
        let payload = Value::Object(body);

        if dry_run {
            let mut plan = DryRunPlan::new(format!("Create provider `{name}`"), Vec::new());
            plan.actions.push(PlannedAction {
                action: "create_provider".into(),
                target: name.clone(),
                method: Some("POST".into()),
                path: Some("/api/admin/providers".into()),
                details: Some(redact_json_secrets(&payload)),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would create provider `{name}`."),
                json!({ "action": "create", "dry_run": true, "plan": plan }),
            ));
        }

        let created = ctx.admin.create_provider(payload).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Created provider `{name}` and invalidated routing cache."),
            json!({
                "action": "create",
                "dry_run": false,
                "provider": redact_json_secrets(&created),
            }),
        ))
    }

    async fn handle_update(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let existing_summary = ctx.admin.get_provider_summary(&pid).await?;
        let existing_provider = extract_provider_obj(&existing_summary);

        let mut body = Map::new();
        for key in [
            "name",
            "provider_type",
            "description",
            "base_url",
            "api_format",
            "is_active",
            "provider_priority",
            "enable_format_conversion",
            "keep_priority_on_conversion",
            "proxy_node_id",
            "headers",
        ] {
            if let Some(v) = args.get(key) {
                body.insert(key.into(), v.clone());
            }
        }

        // Deep-merge nested configuration objects so unspecified sub-keys are never dropped.
        for nested_key in ["pool_advanced", "failover_rules", "config"] {
            if let Some(overlay) = args.get(nested_key) {
                let current = existing_summary
                    .get(nested_key)
                    .or_else(|| existing_provider.get(nested_key))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                body.insert(nested_key.into(), deep_merge_json(&current, overlay));
            }
        }

        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                if let Some(existing) = existing_provider.get(k) {
                    if existing.is_object() && v.is_object() {
                        body.insert(k.clone(), deep_merge_json(existing, v));
                        continue;
                    }
                }
                body.insert(k.clone(), v.clone());
            }
        }

        if body.is_empty() {
            return Err(McpError::InvalidParams(
                "at least one updatable field or `patch` must be provided for manage_providers(action=\"update\")".into(),
            ));
        }

        let payload = Value::Object(body);
        if dry_run {
            let mut plan = DryRunPlan::new(format!("Update provider `{pid}`"), Vec::new());
            plan.actions.push(PlannedAction {
                action: "update_provider".into(),
                target: pid.clone(),
                method: Some("PATCH".into()),
                path: Some(format!("/api/admin/providers/{pid}")),
                details: Some(redact_json_secrets(&payload)),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would update provider `{pid}`."),
                json!({ "action": "update", "dry_run": true, "provider_id": pid, "plan": plan }),
            ));
        }

        let updated = ctx.admin.update_provider(&pid, payload).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        let readback = ctx.admin.get_provider_summary(&pid).await.ok();
        Ok(ToolOutput::ok_with_summary(
            format!("Updated provider `{pid}` and invalidated routing cache."),
            json!({
                "action": "update",
                "dry_run": false,
                "provider_id": pid,
                "updated": redact_json_secrets(&updated),
                "readback": readback.as_ref().map(redact_json_secrets),
            }),
        ))
    }

    async fn handle_delete(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let force = opt_bool(args, "force", false);

        let summary = ctx.admin.get_provider_summary(&pid).await?;
        let provider_name = opt_str(extract_provider_obj(&summary), &["name"]).unwrap_or_default();
        let keys = ctx.admin.list_provider_keys(&pid).await.unwrap_or_default();
        let active_keys: Vec<String> = keys
            .iter()
            .filter(|k| k.get("is_active").and_then(Value::as_bool).unwrap_or(false))
            .filter_map(|k| opt_str(k, &["id", "key_id"]))
            .collect();
        let routing_refs = find_routing_groups_referencing_token(ctx, &pid).await?;

        let blocked = !force && (!active_keys.is_empty() || !routing_refs.is_empty());

        if dry_run || blocked {
            let mut plan = DryRunPlan::new(format!(
                "Delete provider `{pid}` ({provider_name}); total_keys={}, active_keys={}, routing_refs={}",
                keys.len(),
                active_keys.len(),
                routing_refs.len()
            ), Vec::new());
            if !active_keys.is_empty() {
                plan.warnings.push(format!(
                    "Provider still has {} active key(s); disable/delete keys first or pass force=true.",
                    active_keys.len()
                ));
            }
            if !routing_refs.is_empty() {
                plan.warnings.push(format!(
                    "Provider is referenced by {} routing group(s); update routing groups first or pass force=true.",
                    routing_refs.len()
                ));
            }
            plan.actions.push(PlannedAction {
                action: "delete_provider".into(),
                target: pid.clone(),
                method: Some("DELETE".into()),
                path: Some(format!("/api/admin/providers/{pid}")),
                details: Some(json!({
                    "provider_name": provider_name,
                    "total_keys": keys.len(),
                    "active_key_ids": active_keys,
                    "routing_group_references": routing_refs,
                    "force": force,
                })),
                reversible: false,
            });
            if blocked && !dry_run {
                return Ok(ToolOutput::error(
                    format!(
                        "Refused to delete provider `{pid}`: {} active key(s) and {} routing group reference(s) remain. Pass force=true to override.",
                        active_keys.len(),
                        routing_refs.len()
                    ),
                    Some(json!({
                        "action": "delete",
                        "dry_run": false,
                        "blocked": true,
                        "plan": plan,
                    })),
                ));
            }
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: inspected delete impact for provider `{pid}`."),
                json!({
                    "action": "delete",
                    "dry_run": true,
                    "blocked_without_force": blocked,
                    "plan": plan,
                }),
            ));
        }

        let deleted = ctx.admin.delete_provider(&pid).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Deleted provider `{pid}` ({provider_name}) and invalidated routing cache."),
            json!({
                "action": "delete",
                "dry_run": false,
                "provider_id": pid,
                "provider_name": provider_name,
                "result": redact_json_secrets(&deleted),
            }),
        ))
    }

    async fn handle_create_endpoint(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let base_url = require_str(args, "base_url")?;
        let api_format = require_str(args, "api_format")?;

        let mut body = Map::new();
        body.insert("base_url".into(), Value::String(base_url.clone()));
        body.insert("api_format".into(), Value::String(api_format.clone()));
        for key in [
            "name",
            "is_active",
            "headers",
            "header_rules",
            "body_rules",
            "config",
        ] {
            if let Some(v) = args.get(key) {
                body.insert(key.into(), v.clone());
            }
        }
        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }
        let payload = Value::Object(body);

        if dry_run {
            let mut plan = DryRunPlan::new(
                format!("Create endpoint `{api_format}` ({base_url}) on provider `{pid}`"),
                Vec::new(),
            );
            plan.actions.push(PlannedAction {
                action: "create_provider_endpoint".into(),
                target: pid.clone(),
                method: Some("POST".into()),
                path: Some(format!("/api/admin/endpoints/providers/{pid}/endpoints")),
                details: Some(redact_json_secrets(&payload)),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would create endpoint `{api_format}` on provider `{pid}`."),
                json!({ "action": "create_endpoint", "dry_run": true, "plan": plan }),
            ));
        }

        let created = ctx.admin.create_provider_endpoint(&pid, payload).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Created endpoint `{api_format}` on provider `{pid}`."),
            json!({
                "action": "create_endpoint",
                "dry_run": false,
                "provider_id": pid,
                "endpoint": redact_json_secrets(&created),
            }),
        ))
    }

    async fn handle_update_endpoint(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let eid = require_str(args, "endpoint_id")?;
        let existing = ctx.admin.get_endpoint(&eid).await?;
        let mut merged = existing.as_object().cloned().unwrap_or_default();

        for key in [
            "name",
            "base_url",
            "api_format",
            "is_active",
            "headers",
            "header_rules",
            "body_rules",
        ] {
            if let Some(v) = args.get(key) {
                merged.insert(key.into(), v.clone());
            }
        }
        if let Some(cfg_overlay) = args.get("config") {
            let cur = merged.get("config").cloned().unwrap_or_else(|| json!({}));
            merged.insert("config".into(), deep_merge_json(&cur, cfg_overlay));
        }
        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                merged.insert(k.clone(), v.clone());
            }
        }
        let payload = Value::Object(merged);

        if dry_run {
            let mut plan = DryRunPlan::new(format!("Update endpoint `{eid}` (RMW)"), Vec::new());
            plan.actions.push(PlannedAction {
                action: "update_endpoint".into(),
                target: eid.clone(),
                method: Some("PUT".into()),
                path: Some(format!("/api/admin/endpoints/{eid}")),
                details: Some(redact_json_secrets(&payload)),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would update endpoint `{eid}`."),
                json!({ "action": "update_endpoint", "dry_run": true, "plan": plan }),
            ));
        }

        let updated = ctx.admin.update_endpoint(&eid, payload).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Updated endpoint `{eid}` and invalidated routing cache."),
            json!({
                "action": "update_endpoint",
                "dry_run": false,
                "endpoint_id": eid,
                "endpoint": redact_json_secrets(&updated),
            }),
        ))
    }

    async fn handle_delete_endpoint(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let eid = require_str(args, "endpoint_id")?;
        let existing = ctx.admin.get_endpoint(&eid).await.ok();

        if dry_run {
            let mut plan = DryRunPlan::new(format!("Delete endpoint `{eid}`"), Vec::new());
            plan.actions.push(PlannedAction {
                action: "delete_endpoint".into(),
                target: eid.clone(),
                method: Some("DELETE".into()),
                path: Some(format!("/api/admin/endpoints/{eid}")),
                details: existing.as_ref().map(redact_json_secrets),
                reversible: false,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would delete endpoint `{eid}`."),
                json!({ "action": "delete_endpoint", "dry_run": true, "plan": plan }),
            ));
        }

        let deleted = ctx.admin.delete_endpoint(&eid).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Deleted endpoint `{eid}` and invalidated routing cache."),
            json!({
                "action": "delete_endpoint",
                "dry_run": false,
                "endpoint_id": eid,
                "result": redact_json_secrets(&deleted),
            }),
        ))
    }
}

// ============================================================================
// Tool 2: manage_provider_keys
// ============================================================================

pub struct ManageProviderKeysTool;

#[async_trait]
impl McpTool for ManageProviderKeysTool {
    fn name(&self) -> &'static str {
        "manage_provider_keys"
    }

    fn description(&self) -> &'static str {
        "Direct CRUD for provider keys without requiring plaintext key material: list/filter, get, Read-Modify-Write update by key_id, targeted set_active, explicit key_ids delete (with mandatory 0600 archive before deletion), and clear_quota_exhausted/clear_oauth_invalid."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "list",
                        "get",
                        "update",
                        "set_active",
                        "delete",
                        "clear_quota_exhausted",
                        "clear_oauth_invalid"
                    ]
                },
                "provider_id": { "type": "string", "description": "Provider ID (required for list/get/update/set_active; recommended for delete)." },
                "key_id": { "type": "string" },
                "key_ids": { "type": "array", "items": { "type": "string" } },
                "search": { "type": "string", "description": "Case-insensitive substring match on key name, ID, or note for list." },
                "status": { "type": "string", "enum": ["all", "active", "disabled"], "default": "all" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 200 },
                "name": { "type": "string" },
                "is_active": { "type": "boolean" },
                "internal_priority": { "type": "integer" },
                "rpm_limit": { "type": "integer" },
                "allowed_models": { "type": "array", "items": { "type": "string" } },
                "model_include_patterns": { "type": "array", "items": { "type": "string" } },
                "model_exclude_patterns": { "type": "array", "items": { "type": "string" } },
                "api_formats": { "type": "array", "items": { "type": "string" } },
                "auth_type": { "type": "string" },
                "auto_fetch_models": { "type": "boolean" },
                "proxy_node_id": { "type": ["string", "null"] },
                "note": { "type": "string" },
                "patch": { "type": "object", "description": "Additional fields merged into RMW PUT payload." },
                "dry_run": { "type": "boolean", "default": true }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = require_str(&args, "action")?;
        let dry_run = opt_bool(&args, "dry_run", true);

        match action.as_str() {
            "list" => self.handle_list(ctx, &args).await,
            "get" => self.handle_get(ctx, &args).await,
            "update" => self.handle_update(ctx, &args, dry_run).await,
            "set_active" => self.handle_set_active(ctx, &args, dry_run).await,
            "delete" => self.handle_delete(ctx, &args, dry_run).await,
            "clear_quota_exhausted" => self.handle_clear_flag(ctx, &args, true, dry_run).await,
            "clear_oauth_invalid" => self.handle_clear_flag(ctx, &args, false, dry_run).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_provider_keys action `{other}`"
            ))),
        }
    }
}

impl ManageProviderKeysTool {
    fn collect_target_key_ids(args: &Value) -> Result<Vec<String>, McpError> {
        let mut ids = opt_string_vec(args, "key_ids");
        if let Some(single) = opt_str(args, &["key_id"]) {
            if !ids.contains(&single) {
                ids.push(single);
            }
        }
        if ids.is_empty() {
            return Err(McpError::InvalidParams(
                "`key_id` or non-empty `key_ids` is required".into(),
            ));
        }
        Ok(ids)
    }

    async fn handle_list(&self, ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let status = opt_str(args, &["status"])
            .unwrap_or_else(|| "all".into())
            .to_ascii_lowercase();
        let search = opt_str(args, &["search"]).map(|s| s.to_ascii_lowercase());
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 2000))
            .unwrap_or(200);

        let all_keys = ctx.admin.list_provider_keys(&pid).await?;
        let total_keys = all_keys.len();
        let mut filtered: Vec<Value> = all_keys
            .into_iter()
            .filter(|k| {
                let active = k.get("is_active").and_then(Value::as_bool).unwrap_or(false);
                let status_ok = match status.as_str() {
                    "active" => active,
                    "disabled" => !active,
                    _ => true,
                };
                if !status_ok {
                    return false;
                }
                if let Some(q) = &search {
                    let hay = format!(
                        "{} {} {}",
                        opt_str(k, &["id", "key_id"]).unwrap_or_default(),
                        opt_str(k, &["name"]).unwrap_or_default(),
                        opt_str(k, &["note"]).unwrap_or_default()
                    )
                    .to_ascii_lowercase();
                    hay.contains(q)
                } else {
                    true
                }
            })
            .map(|k| sanitize_key_view(&k))
            .collect();

        let matched_count = filtered.len();
        filtered.truncate(limit);

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Listed {}/{} matching key(s) (total {} in provider {pid}).",
                filtered.len(),
                matched_count,
                total_keys
            ),
            json!({
                "action": "list",
                "provider_id": pid,
                "total_keys": total_keys,
                "matched_count": matched_count,
                "returned_count": filtered.len(),
                "keys": filtered,
            }),
        ))
    }

    async fn handle_get(&self, ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let kid = require_str(args, "key_id")?;
        let all_keys = ctx.admin.list_provider_keys(&pid).await?;
        let found = all_keys
            .into_iter()
            .find(|k| opt_str(k, &["id", "key_id"]).as_deref() == Some(kid.as_str()))
            .ok_or_else(|| {
                McpError::NotFound(format!("key `{kid}` not found in provider `{pid}`"))
            })?;

        Ok(ToolOutput::ok_with_summary(
            format!("Retrieved sanitized details for key `{kid}`."),
            json!({
                "action": "get",
                "provider_id": pid,
                "key": sanitize_key_view(&found),
            }),
        ))
    }

    async fn handle_update(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let kid = require_str(args, "key_id")?;

        let all_keys = ctx.admin.list_provider_keys(&pid).await?;
        let existing = all_keys
            .into_iter()
            .find(|k| opt_str(k, &["id", "key_id"]).as_deref() == Some(kid.as_str()))
            .ok_or_else(|| {
                McpError::NotFound(format!("key `{kid}` not found in provider `{pid}`"))
            })?;

        let mut payload = Map::new();
        // Preserve existing mutable fields on RMW PUT so omitted keys are not wiped.
        for preserve in [
            "name",
            "is_active",
            "internal_priority",
            "rpm_limit",
            "allowed_models",
            "model_include_patterns",
            "model_exclude_patterns",
            "api_formats",
            "auth_type",
            "auto_fetch_models",
            "proxy_node_id",
            "note",
        ] {
            if let Some(v) = existing.get(preserve) {
                if !v.is_null() {
                    payload.insert(preserve.into(), v.clone());
                }
            }
        }

        let mut changed_fields = Vec::new();
        for editable in [
            "name",
            "is_active",
            "internal_priority",
            "rpm_limit",
            "allowed_models",
            "model_include_patterns",
            "model_exclude_patterns",
            "api_formats",
            "auth_type",
            "auto_fetch_models",
            "proxy_node_id",
            "note",
        ] {
            if let Some(v) = args.get(editable) {
                payload.insert(editable.into(), v.clone());
                changed_fields.push(editable.to_string());
            }
        }
        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                payload.insert(k.clone(), v.clone());
                changed_fields.push(k.clone());
            }
        }

        if changed_fields.is_empty() {
            return Err(McpError::InvalidParams(
                "at least one editable field or `patch` is required for manage_provider_keys(action=\"update\")".into(),
            ));
        }

        let body = Value::Object(payload);
        if dry_run {
            let mut plan = DryRunPlan::new(
                format!("Update key `{kid}` on provider `{pid}`"),
                Vec::new(),
            );
            plan.actions.push(PlannedAction {
                action: "update_key".into(),
                target: kid.clone(),
                method: Some("PUT".into()),
                path: Some(format!("/api/admin/endpoints/keys/{kid}")),
                details: Some(json!({
                    "changed_fields": changed_fields,
                    "payload": redact_json_secrets(&body),
                })),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry-run: would update key `{kid}` ({} field(s)).",
                    changed_fields.len()
                ),
                json!({ "action": "update", "dry_run": true, "plan": plan }),
            ));
        }

        let updated = ctx.admin.update_key(&kid, body).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Updated key `{kid}` and invalidated routing cache."),
            json!({
                "action": "update",
                "dry_run": false,
                "provider_id": pid,
                "key_id": kid,
                "changed_fields": changed_fields,
                "key": sanitize_key_view(&updated),
            }),
        ))
    }

    async fn handle_set_active(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let pid = require_str(args, "provider_id")?;
        let key_ids = Self::collect_target_key_ids(args)?;
        let is_active = args
            .get("is_active")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                McpError::InvalidParams("`is_active` boolean is required for `set_active`".into())
            })?;
        let note = opt_str(args, &["note"]);

        let all_keys = ctx.admin.list_provider_keys(&pid).await?;
        let by_id: BTreeMap<String, Value> = all_keys
            .into_iter()
            .filter_map(|k| opt_str(&k, &["id", "key_id"]).map(|id| (id, k)))
            .collect();

        let missing: Vec<String> = key_ids
            .iter()
            .filter(|id| !by_id.contains_key(id.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(McpError::NotFound(format!(
                "key_ids not found in provider `{pid}`: {}",
                missing.join(", ")
            )));
        }

        if dry_run {
            let mut plan = DryRunPlan::new(
                format!(
                    "Set is_active={is_active} on {} key(s) of provider `{pid}`",
                    key_ids.len()
                ),
                Vec::new(),
            );
            for kid in &key_ids {
                plan.actions.push(PlannedAction {
                    action: "set_key_active".into(),
                    target: kid.clone(),
                    method: Some("PUT".into()),
                    path: Some(format!("/api/admin/endpoints/keys/{kid}")),
                    details: Some(json!({ "is_active": is_active, "note": note })),
                    reversible: true,
                });
            }
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry-run: would set is_active={is_active} on {} key(s).",
                    key_ids.len()
                ),
                json!({ "action": "set_active", "dry_run": true, "plan": plan }),
            ));
        }

        let mut steps = Vec::new();
        for kid in &key_ids {
            let existing = &by_id[kid];
            let mut body = Map::new();
            for preserve in [
                "name",
                "internal_priority",
                "rpm_limit",
                "allowed_models",
                "model_include_patterns",
                "model_exclude_patterns",
                "api_formats",
                "auth_type",
                "auto_fetch_models",
                "proxy_node_id",
                "note",
            ] {
                if let Some(v) = existing.get(preserve) {
                    if !v.is_null() {
                        body.insert(preserve.into(), v.clone());
                    }
                }
            }
            body.insert("is_active".into(), Value::Bool(is_active));
            if let Some(n) = &note {
                body.insert("note".into(), Value::String(n.clone()));
            }
            match ctx.admin.update_key(kid, Value::Object(body)).await {
                Ok(_) => steps.push(StepReport::ok(format!("set_active:{kid}"), None, None)),
                Err(err) => steps.push(StepReport::failed(
                    format!("set_active:{kid}"),
                    err.to_string(),
                )),
            }
        }
        let _ = ctx.admin.invalidate_routing_cache().await;
        let ok_count = steps.iter().filter(|s| s.status == "ok").count();
        Ok(ToolOutput::ok_with_summary(
            format!(
                "Updated is_active={is_active} on {ok_count}/{} key(s).",
                key_ids.len()
            ),
            json!({
                "action": "set_active",
                "dry_run": false,
                "provider_id": pid,
                "is_active": is_active,
                "updated_count": ok_count,
                "steps": steps,
            }),
        ))
    }

    async fn handle_delete(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let key_ids = Self::collect_target_key_ids(args)?;
        let provider_id = opt_str(args, &["provider_id"]);

        let existing_meta: BTreeMap<String, Value> = if let Some(pid) = &provider_id {
            ctx.admin
                .list_provider_keys(pid)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|k| opt_str(&k, &["id", "key_id"]).map(|id| (id, k)))
                .collect()
        } else {
            BTreeMap::new()
        };

        if dry_run {
            let mut plan = DryRunPlan::new(
                format!(
                    "Archive (0600) and delete {} explicit key(s)",
                    key_ids.len()
                ),
                Vec::new(),
            );
            plan.warnings.push(
                "Execution will export each key to a 0600 local backup file before calling batch-delete."
                    .into(),
            );
            for kid in &key_ids {
                let name = existing_meta
                    .get(kid)
                    .and_then(|v| opt_str(v, &["name"]))
                    .unwrap_or_default();
                plan.actions.push(PlannedAction {
                    action: "archive_and_delete_key".into(),
                    target: kid.clone(),
                    method: Some("POST".into()),
                    path: Some("/api/admin/endpoints/keys/batch-delete".into()),
                    details: Some(json!({ "provider_id": provider_id, "key_name": name })),
                    reversible: false,
                });
            }
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry-run: would archive and delete {} key(s). Pass dry_run=false to execute.",
                    key_ids.len()
                ),
                json!({ "action": "delete", "dry_run": true, "key_ids": key_ids, "plan": plan }),
            ));
        }

        // Mandatory 0600 backup archive before deleting any key.
        let mut archive_records = Vec::with_capacity(key_ids.len());
        let mut archived_fingerprints = Vec::with_capacity(key_ids.len());
        for kid in &key_ids {
            let exported = match ctx.admin.export_key(kid).await {
                Ok(v) => Some(v),
                Err(_) => ctx.admin.reveal_key(kid).await.ok(),
            };
            let secret_fp = exported.as_ref().and_then(|v| {
                opt_str(v, &["api_key", "refresh_token", "access_token", "key"])
                    .map(|s| sha256_prefix12(&s))
            });
            archived_fingerprints.push(json!({
                "key_id": kid,
                "secret_sha256_prefix12": secret_fp,
                "exported": exported.is_some(),
            }));
            archive_records.push(json!({
                "key_id": kid,
                "provider_id": provider_id,
                "metadata": existing_meta.get(kid),
                "exported_credential": exported,
            }));
        }

        let backup_dir = resolve_backup_dir(ctx);
        let archive_summary =
            write_private_key_archive(&backup_dir, "manage-deleted-keys", &archive_records)?;

        let delete_result = if key_ids.len() == 1 {
            ctx.admin.delete_key(&key_ids[0]).await?
        } else {
            ctx.admin.batch_delete_keys(&key_ids).await?
        };
        let _ = ctx.admin.invalidate_routing_cache().await;

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Archived {} key(s) to {} (0600) and executed deletion.",
                key_ids.len(),
                archive_summary.path
            ),
            json!({
                "action": "delete",
                "dry_run": false,
                "provider_id": provider_id,
                "deleted_key_ids": key_ids,
                "archive": archive_summary,
                "fingerprints": archived_fingerprints,
                "delete_result": redact_json_secrets(&delete_result),
            }),
        ))
    }

    async fn handle_clear_flag(
        &self,
        ctx: &ToolContext,
        args: &Value,
        quota_flag: bool,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let key_ids = Self::collect_target_key_ids(args)?;
        let action_name = if quota_flag {
            "clear_quota_exhausted"
        } else {
            "clear_oauth_invalid"
        };
        let suffix = if quota_flag {
            "clear-quota-exhausted"
        } else {
            "clear-oauth-invalid"
        };

        if dry_run {
            let mut plan = DryRunPlan::new(
                format!("Run {action_name} on {} key(s)", key_ids.len()),
                Vec::new(),
            );
            for kid in &key_ids {
                plan.actions.push(PlannedAction {
                    action: action_name.into(),
                    target: kid.clone(),
                    method: Some("POST".into()),
                    path: Some(format!("/api/admin/endpoints/keys/{kid}/{suffix}")),
                    details: None,
                    reversible: true,
                });
            }
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry-run: would run {action_name} on {} key(s).",
                    key_ids.len()
                ),
                json!({ "action": action_name, "dry_run": true, "plan": plan }),
            ));
        }

        let mut steps = Vec::new();
        for kid in &key_ids {
            let res = if quota_flag {
                ctx.admin.clear_key_quota_exhausted(kid).await
            } else {
                ctx.admin.clear_key_oauth_invalid(kid).await
            };
            match res {
                Ok(_) => steps.push(StepReport::ok(format!("{action_name}:{kid}"), None, None)),
                Err(err) => steps.push(StepReport::failed(
                    format!("{action_name}:{kid}"),
                    err.to_string(),
                )),
            }
        }
        let _ = ctx.admin.invalidate_routing_cache().await;
        let ok_count = steps.iter().filter(|s| s.status == "ok").count();
        Ok(ToolOutput::ok_with_summary(
            format!(
                "Completed {action_name} on {ok_count}/{} key(s).",
                key_ids.len()
            ),
            json!({
                "action": action_name,
                "dry_run": false,
                "cleared_count": ok_count,
                "steps": steps,
            }),
        ))
    }
}

// ============================================================================
// Tool 3: manage_provider_models
// ============================================================================

pub struct ManageProviderModelsTool;

#[async_trait]
impl McpTool for ManageProviderModelsTool {
    fn name(&self) -> &'static str {
        "manage_provider_models"
    }

    fn description(&self) -> &'static str {
        "Direct CRUD for a provider's model rows and model-endpoint bindings (list, get, create, update global_model_id/enabled/metadata, delete, batch_delete, bind_endpoints)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action", "provider_id"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "get", "create", "update", "delete", "batch_delete", "bind_endpoints"]
                },
                "provider_id": { "type": "string" },
                "model_id": { "type": "string", "description": "Provider model row ID (for get/update/delete/bind_endpoints)." },
                "model_ids": { "type": "array", "items": { "type": "string" }, "description": "Provider model row IDs (for batch_delete)." },
                "provider_model_name": { "type": "string", "description": "Upstream model name for create/update." },
                "global_model_id": { "type": ["string", "null"], "description": "Global model ID to associate (or null to unlink)." },
                "endpoint_ids": { "type": "array", "items": { "type": "string" }, "description": "Endpoint IDs to bind to the model." },
                "enabled": { "type": "boolean" },
                "is_active": { "type": "boolean" },
                "search": { "type": "string" },
                "unmapped_only": { "type": "boolean", "default": false },
                "enabled_only": { "type": "boolean", "default": false },
                "models": {
                    "type": "array",
                    "items": { "type": "object" },
                    "description": "Batch items for create (uses /models/batch when provided)."
                },
                "patch": { "type": "object", "description": "Additional fields merged into create/update body." },
                "dry_run": { "type": "boolean", "default": true }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = require_str(&args, "action")?;
        let pid = require_str(&args, "provider_id")?;
        let dry_run = opt_bool(&args, "dry_run", true);

        match action.as_str() {
            "list" => {
                let search = opt_str(&args, &["search"]).map(|s| s.to_ascii_lowercase());
                let unmapped_only = opt_bool(&args, "unmapped_only", false);
                let enabled_only = opt_bool(&args, "enabled_only", false);
                let all = ctx.admin.list_provider_models(&pid).await?;
                let total = all.len();
                let filtered: Vec<Value> = all
                    .into_iter()
                    .filter(|m| {
                        if unmapped_only && opt_str(m, &["global_model_id"]).is_some() {
                            return false;
                        }
                        if enabled_only
                            && !m
                                .get("enabled")
                                .or_else(|| m.get("is_active"))
                                .and_then(Value::as_bool)
                                .unwrap_or(true)
                        {
                            return false;
                        }
                        if let Some(q) = &search {
                            let hay = format!(
                                "{} {} {} {}",
                                opt_str(m, &["id"]).unwrap_or_default(),
                                opt_str(m, &["provider_model_name", "model_id", "name"])
                                    .unwrap_or_default(),
                                opt_str(m, &["global_model_id"]).unwrap_or_default(),
                                opt_str(m, &["global_model_name"]).unwrap_or_default()
                            )
                            .to_ascii_lowercase();
                            hay.contains(q)
                        } else {
                            true
                        }
                    })
                    .collect();

                Ok(ToolOutput::ok_with_summary(
                    format!(
                        "Listed {}/{} model(s) on provider `{pid}`.",
                        filtered.len(),
                        total
                    ),
                    json!({
                        "action": "list",
                        "provider_id": pid,
                        "total_models": total,
                        "returned_count": filtered.len(),
                        "models": filtered,
                    }),
                ))
            }
            "get" => {
                let mid = require_str(&args, "model_id")?;
                let model = ctx.admin.get_provider_model(&pid, &mid).await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Retrieved provider model `{mid}` on provider `{pid}`."),
                    json!({ "action": "get", "provider_id": pid, "model": model }),
                ))
            }
            "create" => {
                if let Some(batch) = args.get("models").and_then(Value::as_array) {
                    if batch.is_empty() {
                        return Err(McpError::InvalidParams(
                            "`models` array must not be empty".into(),
                        ));
                    }
                    let body = json!({ "models": batch });
                    if dry_run {
                        let mut plan = DryRunPlan::new(
                            format!("Batch create {} model(s) on provider `{pid}`", batch.len()),
                            Vec::new(),
                        );
                        plan.actions.push(PlannedAction {
                            action: "batch_create_provider_models".into(),
                            target: pid.clone(),
                            method: Some("POST".into()),
                            path: Some(format!("/api/admin/providers/{pid}/models/batch")),
                            details: Some(body),
                            reversible: true,
                        });
                        return Ok(ToolOutput::ok_with_summary(
                            format!("Dry-run: would batch create {} model(s).", batch.len()),
                            json!({ "action": "create", "dry_run": true, "plan": plan }),
                        ));
                    }
                    let resp = ctx.admin.batch_create_provider_models(&pid, body).await?;
                    let _ = ctx.admin.invalidate_routing_cache().await;
                    return Ok(ToolOutput::ok_with_summary(
                        format!(
                            "Batch created {} model(s) on provider `{pid}`.",
                            batch.len()
                        ),
                        json!({ "action": "create", "dry_run": false, "result": resp }),
                    ));
                }

                let model_name = require_str(&args, "provider_model_name")?;
                let mut body = Map::new();
                body.insert(
                    "provider_model_name".into(),
                    Value::String(model_name.clone()),
                );
                body.insert("model_id".into(), Value::String(model_name.clone()));
                for key in ["global_model_id", "endpoint_ids", "enabled", "is_active"] {
                    if let Some(v) = args.get(key) {
                        body.insert(key.into(), v.clone());
                    }
                }
                if let Some(extra) = args.get("patch").and_then(Value::as_object) {
                    for (k, v) in extra {
                        body.insert(k.clone(), v.clone());
                    }
                }
                let payload = Value::Object(body);
                if dry_run {
                    let mut plan = DryRunPlan::new(
                        format!("Create provider model `{model_name}` on provider `{pid}`"),
                        Vec::new(),
                    );
                    plan.actions.push(PlannedAction {
                        action: "create_provider_model".into(),
                        target: pid.clone(),
                        method: Some("POST".into()),
                        path: Some(format!("/api/admin/providers/{pid}/models")),
                        details: Some(payload),
                        reversible: true,
                    });
                    return Ok(ToolOutput::ok_with_summary(
                        format!("Dry-run: would create provider model `{model_name}`."),
                        json!({ "action": "create", "dry_run": true, "plan": plan }),
                    ));
                }
                let created = ctx.admin.create_provider_model(&pid, payload).await?;
                let _ = ctx.admin.invalidate_routing_cache().await;
                Ok(ToolOutput::ok_with_summary(
                    format!("Created provider model `{model_name}` on provider `{pid}`."),
                    json!({ "action": "create", "dry_run": false, "model": created }),
                ))
            }
            "update" | "bind_endpoints" => {
                let mid = require_str(&args, "model_id")?;
                let mut body = Map::new();
                if action == "bind_endpoints" {
                    let eids = opt_string_vec(&args, "endpoint_ids");
                    if eids.is_empty() {
                        return Err(McpError::InvalidParams(
                            "non-empty `endpoint_ids` is required for `bind_endpoints`".into(),
                        ));
                    }
                    body.insert("endpoint_ids".into(), json!(eids));
                } else {
                    for key in [
                        "provider_model_name",
                        "global_model_id",
                        "endpoint_ids",
                        "enabled",
                        "is_active",
                    ] {
                        if let Some(v) = args.get(key) {
                            body.insert(key.into(), v.clone());
                        }
                    }
                    if let Some(extra) = args.get("patch").and_then(Value::as_object) {
                        for (k, v) in extra {
                            body.insert(k.clone(), v.clone());
                        }
                    }
                }
                if body.is_empty() {
                    return Err(McpError::InvalidParams(
                        "at least one field or `patch` is required for update".into(),
                    ));
                }
                let payload = Value::Object(body);
                if dry_run {
                    let mut plan = DryRunPlan::new(
                        format!("{action} on provider `{pid}` model `{mid}`"),
                        Vec::new(),
                    );
                    plan.actions.push(PlannedAction {
                        action: action.clone(),
                        target: mid.clone(),
                        method: Some("PATCH".into()),
                        path: Some(format!("/api/admin/providers/{pid}/models/{mid}")),
                        details: Some(payload),
                        reversible: true,
                    });
                    return Ok(ToolOutput::ok_with_summary(
                        format!("Dry-run: would run `{action}` on model `{mid}`."),
                        json!({ "action": action, "dry_run": true, "plan": plan }),
                    ));
                }
                let updated = ctx.admin.update_provider_model(&pid, &mid, payload).await?;
                let _ = ctx.admin.invalidate_routing_cache().await;
                Ok(ToolOutput::ok_with_summary(
                    format!("Updated model `{mid}` on provider `{pid}` and invalidated cache."),
                    json!({ "action": action, "dry_run": false, "model": updated }),
                ))
            }
            "delete" => {
                let mid = require_str(&args, "model_id")?;
                if dry_run {
                    let mut plan = DryRunPlan::new(
                        format!("Delete provider model `{mid}` from provider `{pid}`"),
                        Vec::new(),
                    );
                    plan.actions.push(PlannedAction {
                        action: "delete_provider_model".into(),
                        target: mid.clone(),
                        method: Some("DELETE".into()),
                        path: Some(format!("/api/admin/providers/{pid}/models/{mid}")),
                        details: None,
                        reversible: false,
                    });
                    return Ok(ToolOutput::ok_with_summary(
                        format!("Dry-run: would delete model `{mid}` from provider `{pid}`."),
                        json!({ "action": "delete", "dry_run": true, "plan": plan }),
                    ));
                }
                let res = ctx.admin.delete_provider_model(&pid, &mid).await?;
                let _ = ctx.admin.invalidate_routing_cache().await;
                Ok(ToolOutput::ok_with_summary(
                    format!("Deleted model `{mid}` from provider `{pid}`."),
                    json!({ "action": "delete", "dry_run": false, "result": res }),
                ))
            }
            "batch_delete" => {
                let mids = opt_string_vec(&args, "model_ids");
                if mids.is_empty() {
                    return Err(McpError::InvalidParams(
                        "non-empty `model_ids` is required for `batch_delete`".into(),
                    ));
                }
                if dry_run {
                    let mut plan = DryRunPlan::new(
                        format!(
                            "Delete {} provider model(s) from provider `{pid}`",
                            mids.len()
                        ),
                        Vec::new(),
                    );
                    for mid in &mids {
                        plan.actions.push(PlannedAction {
                            action: "delete_provider_model".into(),
                            target: mid.clone(),
                            method: Some("DELETE".into()),
                            path: Some(format!("/api/admin/providers/{pid}/models/{mid}")),
                            details: None,
                            reversible: false,
                        });
                    }
                    return Ok(ToolOutput::ok_with_summary(
                        format!("Dry-run: would delete {} provider model(s).", mids.len()),
                        json!({ "action": "batch_delete", "dry_run": true, "plan": plan }),
                    ));
                }
                let mut steps = Vec::new();
                for mid in &mids {
                    match ctx.admin.delete_provider_model(&pid, mid).await {
                        Ok(_) => {
                            steps.push(StepReport::ok(format!("delete_model:{mid}"), None, None))
                        }
                        Err(err) => steps.push(StepReport::failed(
                            format!("delete_model:{mid}"),
                            err.to_string(),
                        )),
                    }
                }
                let _ = ctx.admin.invalidate_routing_cache().await;
                let ok_count = steps.iter().filter(|s| s.status == "ok").count();
                Ok(ToolOutput::ok_with_summary(
                    format!(
                        "Deleted {ok_count}/{} model(s) from provider `{pid}`.",
                        mids.len()
                    ),
                    json!({
                        "action": "batch_delete",
                        "dry_run": false,
                        "deleted_count": ok_count,
                        "steps": steps,
                    }),
                ))
            }
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_provider_models action `{other}`"
            ))),
        }
    }
}

// ============================================================================
// Tool 4: manage_global_models
// ============================================================================

pub struct ManageGlobalModelsTool;

#[async_trait]
impl McpTool for ManageGlobalModelsTool {
    fn name(&self) -> &'static str {
        "manage_global_models"
    }

    fn description(&self) -> &'static str {
        "Complete CRUD for global_models (list, get, create, update with Rust regex & anti-downgrade validation on model_mappings, delete/batch_delete with provider & routing-group reference checks, preview_mapping, list_providers, assign_to_providers)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "list",
                        "get",
                        "create",
                        "update",
                        "delete",
                        "batch_delete",
                        "preview_mapping",
                        "list_providers",
                        "assign_to_providers"
                    ]
                },
                "global_model_id": { "type": "string" },
                "global_model_ids": { "type": "array", "items": { "type": "string" } },
                "name": { "type": "string", "description": "Global model canonical name." },
                "search": { "type": "string", "description": "Case-insensitive filter on name/id/mappings for list." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 200 },
                "model_mappings": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Full replacement list of Rust regex mapping patterns."
                },
                "add_mappings": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Regex patterns to append (deduplicated) on update."
                },
                "remove_mappings": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Exact regex patterns to remove on update."
                },
                "is_active": { "type": "boolean" },
                "description": { "type": "string" },
                "config": { "type": "object", "description": "Config object (deep-merged on update)." },
                "patch": { "type": "object", "description": "Extra top-level fields merged into create/update body." },
                "provider_ids": { "type": "array", "items": { "type": "string" }, "description": "Optional target provider_ids for assign_to_providers." },
                "allow_downgrade": {
                    "type": "boolean",
                    "default": false,
                    "description": "Default false (anti-downgrade guard active). Only set true if operator explicitly approved a non-standard alias."
                },
                "force": {
                    "type": "boolean",
                    "default": false,
                    "description": "Allow deleting a global model even when providers or routing groups still reference it."
                },
                "dry_run": { "type": "boolean", "default": true }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = require_str(&args, "action")?;
        let dry_run = opt_bool(&args, "dry_run", true);

        match action.as_str() {
            "list" => self.handle_list(ctx, &args).await,
            "get" => {
                let gid = require_str(&args, "global_model_id")?;
                let model = ctx.admin.get_global_model(&gid).await?;
                let routing = ctx.admin.get_global_model_routing_preview(&gid).await.ok();
                Ok(ToolOutput::ok_with_summary(
                    format!("Retrieved global model `{gid}`."),
                    json!({
                        "action": "get",
                        "global_model": model,
                        "routing_preview": routing,
                    }),
                ))
            }
            "create" => self.handle_create(ctx, &args, dry_run).await,
            "update" => self.handle_update(ctx, &args, dry_run).await,
            "delete" => self.handle_delete(ctx, &args, dry_run).await,
            "batch_delete" => self.handle_batch_delete(ctx, &args, dry_run).await,
            "preview_mapping" => {
                let gid = require_str(&args, "global_model_id")?;
                let mappings = opt_string_vec(&args, "model_mappings");
                let body = if mappings.is_empty() {
                    json!({})
                } else {
                    for p in &mappings {
                        if let Err(reason) = validate_mapping_regex(p) {
                            return Err(McpError::InvalidParams(format!(
                                "invalid Rust regex `{p}`: {reason}"
                            )));
                        }
                    }
                    json!({ "model_mappings": mappings })
                };
                let preview = ctx.admin.preview_global_model_mapping(&gid, body).await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Previewed mapping matches for global model `{gid}`."),
                    json!({ "action": "preview_mapping", "global_model_id": gid, "preview": preview }),
                ))
            }
            "list_providers" => {
                let gid = require_str(&args, "global_model_id")?;
                let providers = ctx.admin.list_global_model_providers(&gid).await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Listed providers serving global model `{gid}`."),
                    json!({ "action": "list_providers", "global_model_id": gid, "providers": providers }),
                ))
            }
            "assign_to_providers" => {
                let gid = require_str(&args, "global_model_id")?;
                let pids = opt_string_vec(&args, "provider_ids");
                let body = if pids.is_empty() {
                    json!({})
                } else {
                    json!({ "provider_ids": pids })
                };
                if dry_run {
                    let mut plan = DryRunPlan::new(
                        format!("Assign global model `{gid}` to matching providers"),
                        Vec::new(),
                    );
                    plan.actions.push(PlannedAction {
                        action: "assign_global_model_to_providers".into(),
                        target: gid.clone(),
                        method: Some("POST".into()),
                        path: Some(format!(
                            "/api/admin/models/global/{gid}/assign-to-providers"
                        )),
                        details: Some(body),
                        reversible: true,
                    });
                    return Ok(ToolOutput::ok_with_summary(
                        format!("Dry-run: would assign global model `{gid}` to providers."),
                        json!({ "action": "assign_to_providers", "dry_run": true, "plan": plan }),
                    ));
                }
                let res = ctx
                    .admin
                    .assign_global_model_to_providers(&gid, body)
                    .await?;
                let _ = ctx.admin.invalidate_routing_cache().await;
                Ok(ToolOutput::ok_with_summary(
                    format!("Assigned global model `{gid}` to providers and invalidated cache."),
                    json!({ "action": "assign_to_providers", "dry_run": false, "result": res }),
                ))
            }
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_global_models action `{other}`"
            ))),
        }
    }
}

impl ManageGlobalModelsTool {
    async fn handle_list(&self, ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
        let search = opt_str(args, &["search"]).map(|s| s.to_ascii_lowercase());
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 1000))
            .unwrap_or(200);

        let all = ctx.admin.list_global_models(&[]).await?;
        let total = all.len();
        let mut filtered: Vec<Value> = all
            .into_iter()
            .filter(|m| {
                if let Some(q) = &search {
                    let mappings = extract_mappings_from_global_model(m).join(" ");
                    let hay = format!(
                        "{} {} {}",
                        opt_str(m, &["id", "global_model_id"]).unwrap_or_default(),
                        opt_str(m, &["name"]).unwrap_or_default(),
                        mappings
                    )
                    .to_ascii_lowercase();
                    hay.contains(q)
                } else {
                    true
                }
            })
            .collect();
        let matched = filtered.len();
        filtered.truncate(limit);

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Listed {}/{} matching global model(s) (total {}).",
                filtered.len(),
                matched,
                total
            ),
            json!({
                "action": "list",
                "total": total,
                "matched_count": matched,
                "returned_count": filtered.len(),
                "models": filtered,
            }),
        ))
    }

    async fn handle_create(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let name = require_str(args, "name")?;
        let allow_downgrade = opt_bool(args, "allow_downgrade", false);

        let mut mappings = opt_string_vec(args, "model_mappings");
        for extra in opt_string_vec(args, "add_mappings") {
            if !mappings.contains(&extra) {
                mappings.push(extra);
            }
        }
        validate_global_model_mappings(&name, &mappings, allow_downgrade)?;

        let mut cfg = args
            .get("config")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        if !mappings.is_empty() {
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("model_mappings".into(), json!(mappings));
            }
        }

        let mut body = Map::new();
        body.insert("name".into(), Value::String(name.clone()));
        if let Some(desc) = opt_str(args, &["description"]) {
            body.insert("description".into(), Value::String(desc));
        }
        if let Some(active) = args.get("is_active") {
            body.insert("is_active".into(), active.clone());
        }
        if !cfg.as_object().is_none_or(Map::is_empty) {
            body.insert("config".into(), cfg);
        }
        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }
        let payload = Value::Object(body);

        if dry_run {
            let mut plan = DryRunPlan::new(format!("Create global model `{name}`"), Vec::new());
            plan.actions.push(PlannedAction {
                action: "create_global_model".into(),
                target: name.clone(),
                method: Some("POST".into()),
                path: Some("/api/admin/models/global".into()),
                details: Some(payload),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would create global model `{name}`."),
                json!({ "action": "create", "dry_run": true, "plan": plan }),
            ));
        }

        let created = ctx.admin.create_global_model(payload).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Created global model `{name}` and invalidated routing cache."),
            json!({ "action": "create", "dry_run": false, "global_model": created }),
        ))
    }

    async fn handle_update(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let gid = require_str(args, "global_model_id")?;
        let allow_downgrade = opt_bool(args, "allow_downgrade", false);

        let existing = ctx.admin.get_global_model(&gid).await?;
        let effective_name = opt_str(args, &["name"])
            .or_else(|| opt_str(&existing, &["name"]))
            .unwrap_or_else(|| gid.clone());

        let has_replace_mappings = args.get("model_mappings").is_some();
        let add_mappings = opt_string_vec(args, "add_mappings");
        let remove_mappings = opt_string_vec(args, "remove_mappings");

        let mut merged_config = existing
            .get("config")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let mut config_touched = false;

        if let Some(cfg_overlay) = args.get("config") {
            merged_config = deep_merge_json(&merged_config, cfg_overlay);
            config_touched = true;
        }

        if has_replace_mappings || !add_mappings.is_empty() || !remove_mappings.is_empty() {
            let mut next_mappings = if has_replace_mappings {
                opt_string_vec(args, "model_mappings")
            } else {
                extract_mappings_from_global_model(&existing)
            };
            if !remove_mappings.is_empty() {
                let rm_set: BTreeSet<&str> = remove_mappings.iter().map(String::as_str).collect();
                next_mappings.retain(|p| !rm_set.contains(p.as_str()));
            }
            for pat in add_mappings {
                if !next_mappings.contains(&pat) {
                    next_mappings.push(pat);
                }
            }
            validate_global_model_mappings(&effective_name, &next_mappings, allow_downgrade)?;
            if let Some(obj) = merged_config.as_object_mut() {
                obj.insert("model_mappings".into(), json!(next_mappings));
            }
            config_touched = true;
        }

        let mut body = Map::new();
        for key in ["name", "description", "is_active"] {
            if let Some(v) = args.get(key) {
                body.insert(key.into(), v.clone());
            }
        }
        if config_touched {
            body.insert("config".into(), merged_config);
        }
        if let Some(extra) = args.get("patch").and_then(Value::as_object) {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }

        if body.is_empty() {
            return Err(McpError::InvalidParams(
                "at least one updatable field is required for manage_global_models(action=\"update\")".into(),
            ));
        }

        let payload = Value::Object(body);
        if dry_run {
            let mut plan = DryRunPlan::new(
                format!("Update global model `{gid}` ({effective_name})"),
                Vec::new(),
            );
            plan.actions.push(PlannedAction {
                action: "update_global_model".into(),
                target: gid.clone(),
                method: Some("PATCH".into()),
                path: Some(format!("/api/admin/models/global/{gid}")),
                details: Some(payload),
                reversible: true,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: would update global model `{gid}`."),
                json!({ "action": "update", "dry_run": true, "plan": plan }),
            ));
        }

        let updated = ctx.admin.update_global_model(&gid, payload).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Updated global model `{gid}` and invalidated routing cache."),
            json!({ "action": "update", "dry_run": false, "global_model": updated }),
        ))
    }

    async fn handle_delete(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let gid = require_str(args, "global_model_id")?;
        let force = opt_bool(args, "force", false);

        let existing = ctx.admin.get_global_model(&gid).await?;
        let model_name = opt_str(&existing, &["name"]).unwrap_or_else(|| gid.clone());
        let providers_val = ctx.admin.list_global_model_providers(&gid).await.ok();
        let attached_provider_count = providers_val
            .as_ref()
            .and_then(|v| {
                v.as_array()
                    .or_else(|| v.get("providers").and_then(Value::as_array))
                    .or_else(|| v.get("items").and_then(Value::as_array))
                    .map(Vec::len)
            })
            .unwrap_or(0);
        let routing_refs = find_routing_groups_referencing_token(ctx, &model_name).await?;
        let blocked = !force && (attached_provider_count > 0 || !routing_refs.is_empty());

        if dry_run || blocked {
            let mut plan = DryRunPlan::new(format!(
                "Delete global model `{gid}` ({model_name}); attached_providers={attached_provider_count}, routing_refs={}",
                routing_refs.len()
            ), Vec::new());
            if attached_provider_count > 0 {
                plan.warnings.push(format!(
                    "{attached_provider_count} provider model binding(s) still reference `{model_name}`; migrate or pass force=true."
                ));
            }
            if !routing_refs.is_empty() {
                plan.warnings.push(format!(
                    "{} routing group(s) reference `{model_name}`; clean up or pass force=true.",
                    routing_refs.len()
                ));
            }
            plan.actions.push(PlannedAction {
                action: "delete_global_model".into(),
                target: gid.clone(),
                method: Some("DELETE".into()),
                path: Some(format!("/api/admin/models/global/{gid}")),
                details: Some(json!({
                    "name": model_name,
                    "attached_provider_count": attached_provider_count,
                    "routing_group_references": routing_refs,
                    "force": force,
                })),
                reversible: false,
            });
            if blocked && !dry_run {
                return Ok(ToolOutput::error(
                    format!(
                        "Refused to delete global model `{model_name}`: still referenced by {attached_provider_count} provider(s) and {} routing group(s). Pass force=true to override.",
                        routing_refs.len()
                    ),
                    Some(json!({ "action": "delete", "dry_run": false, "blocked": true, "plan": plan })),
                ));
            }
            return Ok(ToolOutput::ok_with_summary(
                format!("Dry-run: inspected delete impact for global model `{model_name}`."),
                json!({
                    "action": "delete",
                    "dry_run": true,
                    "blocked_without_force": blocked,
                    "plan": plan,
                }),
            ));
        }

        let res = ctx.admin.delete_global_model(&gid).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!("Deleted global model `{gid}` ({model_name}) and invalidated cache."),
            json!({ "action": "delete", "dry_run": false, "result": res }),
        ))
    }

    async fn handle_batch_delete(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let gids = opt_string_vec(args, "global_model_ids");
        if gids.is_empty() {
            return Err(McpError::InvalidParams(
                "non-empty `global_model_ids` is required for `batch_delete`".into(),
            ));
        }
        let body = json!({ "ids": gids });
        if dry_run {
            let mut plan = DryRunPlan::new(
                format!("Batch delete {} global model(s)", gids.len()),
                Vec::new(),
            );
            plan.actions.push(PlannedAction {
                action: "batch_delete_global_models".into(),
                target: format!("{} global models", gids.len()),
                method: Some("POST".into()),
                path: Some("/api/admin/models/global/batch-delete".into()),
                details: Some(body),
                reversible: false,
            });
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry-run: would batch delete {} global model(s).",
                    gids.len()
                ),
                json!({ "action": "batch_delete", "dry_run": true, "plan": plan }),
            ));
        }

        let res = ctx.admin.batch_delete_global_models(body).await?;
        let _ = ctx.admin.invalidate_routing_cache().await;
        Ok(ToolOutput::ok_with_summary(
            format!(
                "Batch deleted {} global model(s) and invalidated cache.",
                gids.len()
            ),
            json!({ "action": "batch_delete", "dry_run": false, "result": res }),
        ))
    }
}

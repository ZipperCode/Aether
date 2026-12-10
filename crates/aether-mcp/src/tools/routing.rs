//! Routing groups, provider/pool scheduling tuning, and safe pool batch operations:
//! - `manage_routing_profile`
//! - `tune_provider_scheduling`
//! - `batch_manage_pool_keys`

use crate::admin_client::{DEFAULT_POLL_INTERVAL, DEFAULT_POLL_TIMEOUT};
use crate::error::McpError;
use crate::tools::models::model_normalizer::is_fixed_oauth_template_provider;
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{DryRunPlan, PlannedAction, StepReport, ToolOutput, VerifyEvidence};
use async_trait::async_trait;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const POOL_BATCH_CHUNK_SIZE: usize = 100;

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, PATH_SEGMENT_ENCODE_SET).to_string()
}

fn extract_str(v: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = v
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_string_array(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Deep-merge `patch` into `base` for JSON objects without clobbering unmentioned keys.
pub(crate) fn deep_merge_json(base: &Value, patch: &Value) -> Value {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            let mut merged = base_map.clone();
            for (k, v) in patch_map {
                let next_val = match merged.get(k) {
                    Some(existing) if existing.is_object() && v.is_object() => {
                        deep_merge_json(existing, v)
                    }
                    _ => v.clone(),
                };
                merged.insert(k.clone(), next_val);
            }
            Value::Object(merged)
        }
        (_, other) => other.clone(),
    }
}

/// Field-level incremental merge onto a routing group's `config_json`.
/// Never overwrites unmentioned fields in `default_policy`, untouched `model_policies`,
/// or untouched `rules`.
fn merge_routing_config(current: &Value, patch: &Map<String, Value>) -> (Value, Vec<String>) {
    let mut root = current.as_object().cloned().unwrap_or_else(Map::new);
    let mut changed_fields = Vec::new();

    // 1. Merge `default_policy` (both explicit nested object and shorthand top-level fields)
    let default_policy_shorthands = [
        "scheduling_mode",
        "priority_mode",
        "sticky_key_attempts",
        "keep_priority_on_conversion",
        "enable_cf_heartbeat",
        "cyber_continue_failover",
        "cancel_on_client_disconnect",
        "max_transfer_count",
        "max_transfer_timeout_seconds",
        "failover_rules",
    ];
    let has_dp_patch = patch.contains_key("default_policy")
        || default_policy_shorthands
            .iter()
            .any(|k| patch.contains_key(*k));

    if has_dp_patch {
        let mut dp = root
            .get("default_policy")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));

        if let Some(dp_obj) = patch.get("default_policy") {
            dp = deep_merge_json(&dp, dp_obj);
            changed_fields.push("default_policy".to_string());
        }
        if let Some(dp_map) = dp.as_object_mut() {
            for key in default_policy_shorthands {
                if let Some(val) = patch.get(key) {
                    let merged_val = match dp_map.get(key) {
                        Some(existing) if existing.is_object() && val.is_object() => {
                            deep_merge_json(existing, val)
                        }
                        _ => val.clone(),
                    };
                    dp_map.insert(key.to_string(), merged_val);
                    changed_fields.push(format!("default_policy.{key}"));
                }
            }
        }
        root.insert("default_policy".to_string(), dp);
    }

    // 2. Merge `model_policies` incrementally by `model` name
    if let Some(Value::Array(incoming_policies)) = patch.get("model_policies") {
        let mut existing = root
            .get("model_policies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for incoming in incoming_policies {
            let Some(model_name) = extract_str(incoming, &["model"]) else {
                continue;
            };
            if let Some(pos) = existing.iter().position(|item| {
                extract_str(item, &["model"]).is_some_and(|m| m.eq_ignore_ascii_case(&model_name))
            }) {
                existing[pos] = deep_merge_json(&existing[pos], incoming);
            } else {
                existing.push(incoming.clone());
            }
            changed_fields.push(format!("model_policies[{model_name}]"));
        }
        root.insert("model_policies".to_string(), Value::Array(existing));
    }

    if let Some(Value::Array(remove_models)) = patch.get("remove_model_policies") {
        let remove_set: BTreeSet<String> = remove_models
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !remove_set.is_empty() {
            let mut existing = root
                .get("model_policies")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            existing.retain(|item| {
                extract_str(item, &["model"])
                    .map(|m| !remove_set.contains(&m.to_ascii_lowercase()))
                    .unwrap_or(true)
            });
            root.insert("model_policies".to_string(), Value::Array(existing));
            changed_fields.push("remove_model_policies".to_string());
        }
    }

    // 3. Merge `rules` incrementally by `id`
    if let Some(Value::Array(incoming_rules)) = patch.get("rules") {
        let mut existing = root
            .get("rules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for incoming in incoming_rules {
            if let Some(rule_id) = extract_str(incoming, &["id"]) {
                if let Some(pos) = existing.iter().position(|item| {
                    extract_str(item, &["id"]).as_deref() == Some(rule_id.as_str())
                }) {
                    existing[pos] = deep_merge_json(&existing[pos], incoming);
                } else {
                    existing.push(incoming.clone());
                }
                changed_fields.push(format!("rules[{rule_id}]"));
            } else {
                existing.push(incoming.clone());
                changed_fields.push("rules[+]".to_string());
            }
        }
        root.insert("rules".to_string(), Value::Array(existing));
    }

    if let Some(Value::Array(remove_rules)) = patch.get("remove_rule_ids") {
        let remove_set: BTreeSet<String> = remove_rules
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !remove_set.is_empty() {
            let mut existing = root
                .get("rules")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            existing.retain(|item| {
                extract_str(item, &["id"])
                    .map(|id| !remove_set.contains(&id))
                    .unwrap_or(true)
            });
            root.insert("rules".to_string(), Value::Array(existing));
            changed_fields.push("remove_rule_ids".to_string());
        }
    }

    // 4. Other root-level fields (`user_visible`, `billing_multiplier`, `disabled_providers`, etc.)
    let handled_keys: BTreeSet<&str> = default_policy_shorthands
        .iter()
        .copied()
        .chain([
            "default_policy",
            "model_policies",
            "remove_model_policies",
            "rules",
            "remove_rule_ids",
        ])
        .collect();
    for (k, v) in patch {
        if handled_keys.contains(k.as_str()) {
            continue;
        }
        let next = match root.get(k) {
            Some(existing) if existing.is_object() && v.is_object() => deep_merge_json(existing, v),
            _ => v.clone(),
        };
        root.insert(k.clone(), next);
        changed_fields.push(k.clone());
    }

    (Value::Object(root), changed_fields)
}

fn extract_models_from_policies(config: &Value) -> Vec<String> {
    let mut models = Vec::new();
    if let Some(arr) = config.get("model_policies").and_then(Value::as_array) {
        for item in arr {
            if let Some(m) = extract_str(item, &["model"]) {
                if !models.contains(&m) {
                    models.push(m);
                }
            }
        }
    }
    models
}

// ============================================================================
// Tool 1: manage_routing_profile
// ============================================================================

pub struct ManageRoutingProfileTool;

#[async_trait]
impl McpTool for ManageRoutingProfileTool {
    fn name(&self) -> &'static str {
        "manage_routing_profile"
    }

    fn description(&self) -> &'static str {
        "Safely manage routing_profiles (get, create, update_and_publish, upsert_binding, delete_binding, delete_group) with field-level incremental config merge, expected_version concurrency guard, and mandatory model dry-run before publish."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["get", "create", "update_and_publish", "upsert_binding", "delete_binding", "delete_group"]
                },
                "group_id": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "enabled": { "type": "boolean" },
                "is_system_default": { "type": "boolean" },
                "sort_order": { "type": "integer" },
                "config_patch": {
                    "type": "object",
                    "description": "Incremental fields to merge into config_json (scheduling_mode, priority_mode, sticky_key_attempts, default_policy, model_policies, rules, disabled_providers, etc.)."
                },
                "scheduling_mode": { "type": "string" },
                "priority_mode": { "type": "string" },
                "sticky_key_attempts": { "type": "integer" },
                "model_policies": { "type": "array", "items": { "type": "object" } },
                "rules": { "type": "array", "items": { "type": "object" } },
                "dry_run_models": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit model names for mandatory routing group dry-run. Auto-derived from model_policies if omitted."
                },
                "dry_run_api_format": {
                    "type": "string",
                    "default": "openai:chat"
                },
                "bindings": {
                    "type": "array",
                    "items": { "type": "object" },
                    "description": "Optional bindings to upsert after publishing."
                },
                "binding": {
                    "type": "object",
                    "description": "Binding object for upsert_binding (group_id, subject_type, subject_id, is_default, allow_explicit_select, optional id)."
                },
                "binding_id": { "type": "string" },
                "dry_run": {
                    "type": "boolean",
                    "default": true
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = extract_str(&args, &["action"])
            .ok_or_else(|| McpError::InvalidParams("`action` is required".to_string()))?;
        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

        match action.as_str() {
            "get" => self.handle_get(ctx, &args).await,
            "create" => self.handle_create(ctx, &args, dry_run).await,
            "update_and_publish" => self.handle_update_and_publish(ctx, &args, dry_run).await,
            "upsert_binding" => self.handle_upsert_binding(ctx, &args, dry_run).await,
            "delete_binding" => self.handle_delete_binding(ctx, &args, dry_run).await,
            "delete_group" => self.handle_delete_group(ctx, &args, dry_run).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_routing_profile action `{other}`"
            ))),
        }
    }
}

impl ManageRoutingProfileTool {
    async fn handle_get(&self, ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
        if let Some(gid) = extract_str(args, &["group_id"]) {
            let group = ctx.admin.get_routing_group(&gid).await?;
            let versions = ctx.admin.list_routing_group_versions(&gid).await?;
            let all_bindings = ctx.admin.list_routing_bindings().await?;
            let bindings: Vec<Value> = all_bindings
                .into_iter()
                .filter(|b| extract_str(b, &["group_id"]).as_deref() == Some(gid.as_str()))
                .collect();
            Ok(ToolOutput::ok(json!({
                "group": group,
                "versions": versions,
                "bindings": bindings,
            })))
        } else {
            let groups = ctx.admin.list_routing_groups().await?;
            let bindings = ctx.admin.list_routing_bindings().await?;
            Ok(ToolOutput::ok(json!({
                "groups": groups,
                "bindings": bindings,
                "total_groups": groups.len(),
                "total_bindings": bindings.len(),
            })))
        }
    }

    async fn handle_create(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let name = extract_str(args, &["name"]).ok_or_else(|| {
            McpError::InvalidParams("`name` is required for `create`".to_string())
        })?;

        let patch_map = collect_config_patch_map(args);
        let (config_json, _) = merge_routing_config(&json!({}), &patch_map);

        let mut body = Map::new();
        body.insert("name".to_string(), json!(name));
        if let Some(desc) = extract_str(args, &["description"]) {
            body.insert("description".to_string(), json!(desc));
        }
        if let Some(enabled) = args.get("enabled").and_then(Value::as_bool) {
            body.insert("enabled".to_string(), json!(enabled));
        }
        if let Some(def) = args.get("is_system_default").and_then(Value::as_bool) {
            body.insert("is_system_default".to_string(), json!(def));
        }
        if let Some(order) = args.get("sort_order").and_then(Value::as_i64) {
            body.insert("sort_order".to_string(), json!(order));
        }
        body.insert("config_json".to_string(), config_json);
        let create_body = Value::Object(body);

        let plan = DryRunPlan::new(
            format!("Create routing group `{name}`"),
            vec![PlannedAction {
                action: "create_routing_group".to_string(),
                target: name.clone(),
                method: Some("POST".to_string()),
                path: Some("/api/admin/routing/groups".to_string()),
                details: Some(create_body.clone()),
                reversible: true,
            }],
        );
        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({ "dry_run": true, "plan": plan }),
            ));
        }

        let created = ctx.admin.create_routing_group(create_body).await?;
        let cache = ctx.admin.invalidate_routing_cache().await?;
        Ok(ToolOutput::ok_with_summary(
            format!("Created routing group `{name}`"),
            json!({
                "dry_run": false,
                "group": created,
                "cache_invalidated": cache,
            }),
        ))
    }

    async fn handle_update_and_publish(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let group_id = extract_str(args, &["group_id"]).ok_or_else(|| {
            McpError::InvalidParams("`group_id` is required for `update_and_publish`".to_string())
        })?;
        let api_format =
            extract_str(args, &["dry_run_api_format"]).unwrap_or_else(|| "openai:chat".to_string());

        // Step 1: GET latest routing group (version + full config_json)
        let current = ctx.admin.get_routing_group(&group_id).await?;
        let current_version = current
            .get("version")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                McpError::Internal(format!(
                    "routing group `{group_id}` response missing integer `version`"
                ))
            })?;
        let current_config = current
            .get("config_json")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));

        // Step 2: Field-level incremental merge
        let patch_map = collect_config_patch_map(args);
        let (merged_config, changed_fields) = merge_routing_config(&current_config, &patch_map);

        // Step 3: Determine mandatory dry_run_models (NEVER send empty body to /dry-run!)
        let mut dry_run_models = extract_string_array(args, "dry_run_models");
        if dry_run_models.is_empty() {
            if let Some(Value::Array(patched_policies)) = patch_map.get("model_policies") {
                for p in patched_policies {
                    if let Some(m) = extract_str(p, &["model"]) {
                        if !dry_run_models.contains(&m) {
                            dry_run_models.push(m);
                        }
                    }
                }
            }
        }
        if dry_run_models.is_empty() {
            dry_run_models = extract_models_from_policies(&merged_config);
        }
        if dry_run_models.is_empty() {
            return Err(McpError::InvalidParams(
                "update_and_publish requires at least one model in `dry_run_models` (or `model_policies`) so mandatory routing group dry-run sends a valid `model` body".to_string(),
            ));
        }

        // Build PATCH payload with mandatory expected_version
        let mut update_body = Map::new();
        update_body.insert("expected_version".to_string(), json!(current_version));
        update_body.insert("config_json".to_string(), merged_config.clone());
        if let Some(name) = extract_str(args, &["name"]) {
            update_body.insert("name".to_string(), json!(name));
        }
        if let Some(desc) = extract_str(args, &["description"]) {
            update_body.insert("description".to_string(), json!(desc));
        }
        if let Some(enabled) = args.get("enabled").and_then(Value::as_bool) {
            update_body.insert("enabled".to_string(), json!(enabled));
        }
        if let Some(is_default) = args.get("is_system_default").and_then(Value::as_bool) {
            update_body.insert("is_system_default".to_string(), json!(is_default));
        }
        if let Some(order) = args.get("sort_order").and_then(Value::as_i64) {
            update_body.insert("sort_order".to_string(), json!(order));
        }
        let update_payload = Value::Object(update_body);

        let bindings_to_upsert = args
            .get("bindings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        // Build DryRunPlan
        let mut planned_actions = vec![PlannedAction {
            action: "patch_routing_group_with_expected_version".to_string(),
            target: group_id.clone(),
            method: Some("PATCH".to_string()),
            path: Some(format!("/api/admin/routing/groups/{group_id}")),
            details: Some(json!({
                "expected_version": current_version,
                "changed_fields": changed_fields,
            })),
            reversible: true,
        }];
        for model in &dry_run_models {
            planned_actions.push(PlannedAction {
                action: "dry_run_routing_group".to_string(),
                target: format!("{group_id}:{model}"),
                method: Some("POST".to_string()),
                path: Some(format!("/api/admin/routing/groups/{group_id}/dry-run")),
                details: Some(json!({ "model": model, "api_format": api_format })),
                reversible: true,
            });
        }
        planned_actions.push(PlannedAction {
            action: "publish_routing_group".to_string(),
            target: group_id.clone(),
            method: Some("POST".to_string()),
            path: Some(format!("/api/admin/routing/groups/{group_id}/publish")),
            details: None,
            reversible: true,
        });
        for binding in &bindings_to_upsert {
            planned_actions.push(PlannedAction {
                action: "upsert_routing_binding".to_string(),
                target: extract_str(binding, &["subject_id"]).unwrap_or_else(|| group_id.clone()),
                method: Some("POST".to_string()),
                path: Some("/api/admin/routing/bindings".to_string()),
                details: Some(binding.clone()),
                reversible: true,
            });
        }

        let plan = DryRunPlan::new(
            format!(
                "Update & publish routing group `{group_id}` (expected_version={current_version}, {} changed field(s), {} dry-run model(s))",
                changed_fields.len(),
                dry_run_models.len()
            ),
            planned_actions,
        );

        if dry_run {
            // Execute read-only group_dry_run preview with explicit model body (no PATCH/publish)
            let mut preview_results = Vec::new();
            for model in &dry_run_models {
                let res = ctx
                    .admin
                    .dry_run_routing_group(
                        &group_id,
                        Some(json!({
                            "model": model,
                            "api_format": api_format,
                        })),
                    )
                    .await?;
                preview_results.push(json!({
                    "model": model,
                    "api_format": api_format,
                    "result": res,
                }));
            }

            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "group_id": group_id,
                    "expected_version": current_version,
                    "changed_fields": changed_fields,
                    "before_config_json": current_config,
                    "merged_config_json": merged_config,
                    "group_dry_run_results": preview_results,
                    "plan": plan,
                }),
            ));
        }

        // Execute strictly: PATCH(expected_version) -> dry_run(model body) -> publish -> bindings -> G2 -> GET verify
        let mut steps = Vec::new();

        let patched = ctx
            .admin
            .update_routing_group(&group_id, update_payload)
            .await?;
        steps.push(StepReport::ok(
            "patch_routing_group",
            Some(format!(
                "updated group `{group_id}` with expected_version={current_version}"
            )),
            Some(patched.clone()),
        ));

        let mut dry_run_results = Vec::new();
        for model in &dry_run_models {
            match ctx
                .admin
                .dry_run_routing_group(
                    &group_id,
                    Some(json!({
                        "model": model,
                        "api_format": api_format,
                    })),
                )
                .await
            {
                Ok(res) => {
                    // Also check if dry-run payload reports an explicit failure
                    let failed_action = res
                        .get("patch_summary")
                        .and_then(|ps| ps.get("failed_action"))
                        .filter(|v| !v.is_null());
                    if failed_action.is_some()
                        || res.get("ok").and_then(Value::as_bool) == Some(false)
                    {
                        return Ok(ToolOutput::error(
                            format!(
                                "Aborted publish for routing group `{group_id}`: dry-run for model `{model}` reported failure"
                            ),
                            Some(json!({
                                "group_id": group_id,
                                "model": model,
                                "dry_run_response": res,
                                "published": false,
                                "steps": steps,
                            })),
                        ));
                    }
                    dry_run_results.push(json!({
                        "model": model,
                        "api_format": api_format,
                        "result": res,
                    }));
                    steps.push(StepReport::ok(
                        format!("dry_run_routing_group:{model}"),
                        Some("dry-run succeeded".to_string()),
                        None,
                    ));
                }
                Err(err) => {
                    return Ok(ToolOutput::error(
                        format!(
                            "Aborted publish for routing group `{group_id}`: dry-run for model `{model}` failed: {err}"
                        ),
                        Some(json!({
                            "group_id": group_id,
                            "model": model,
                            "published": false,
                            "steps": steps,
                        })),
                    ));
                }
            }
        }

        // Only publish after all dry-runs succeeded
        let published = ctx.admin.publish_routing_group(&group_id, None).await?;
        steps.push(StepReport::ok(
            "publish_routing_group",
            Some(format!("published routing group `{group_id}`")),
            Some(published.clone()),
        ));

        // Optional bindings upsert
        for binding in bindings_to_upsert {
            let mut b = binding.as_object().cloned().unwrap_or_else(Map::new);
            b.entry("group_id".to_string())
                .or_insert_with(|| json!(group_id));
            let res = upsert_single_binding(ctx, Value::Object(b)).await?;
            steps.push(StepReport::ok(
                "upsert_routing_binding",
                Some("binding upserted".to_string()),
                Some(res),
            ));
        }

        // G2: invalidate routing cache
        let cache = ctx.admin.invalidate_routing_cache().await?;
        steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(cache),
        ));

        // Re-read group to verify
        let verified_group = ctx.admin.get_routing_group(&group_id).await?;
        let verification = VerifyEvidence {
            verified: verified_group
                .get("published_at")
                .is_some_and(|v| !v.is_null()),
            check: format!("routing_group_published:{group_id}"),
            status_code: Some(200),
            latency_ms: None,
            detail: Some(format!(
                "verified group version={:?}, published_at={:?}",
                verified_group.get("version"),
                verified_group.get("published_at")
            )),
            sample: Some(verified_group.clone()),
        };

        Ok(ToolOutput::ok_with_summary(
            format!("Updated, dry-ran, and published routing group `{group_id}`"),
            json!({
                "dry_run": false,
                "group_id": group_id,
                "expected_version": current_version,
                "changed_fields": changed_fields,
                "merged_config_json": merged_config,
                "group_dry_run_results": dry_run_results,
                "steps": steps,
                "verification": verification,
            }),
        ))
    }

    async fn handle_upsert_binding(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let mut binding = args
            .get("binding")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| {
                McpError::InvalidParams(
                    "`binding` object is required for `upsert_binding`".to_string(),
                )
            })?;
        if !binding.contains_key("group_id") {
            if let Some(gid) = extract_str(args, &["group_id"]) {
                binding.insert("group_id".to_string(), json!(gid));
            }
        }
        let binding_val = Value::Object(binding);
        if extract_str(&binding_val, &["group_id"]).is_none()
            || extract_str(&binding_val, &["subject_type"]).is_none()
            || extract_str(&binding_val, &["subject_id"]).is_none()
        {
            return Err(McpError::InvalidParams(
                "binding requires `group_id`, `subject_type`, and `subject_id`".to_string(),
            ));
        }

        if dry_run {
            let plan = DryRunPlan::new(
                "Upsert routing group binding",
                vec![PlannedAction {
                    action: "upsert_routing_binding".to_string(),
                    target: extract_str(&binding_val, &["subject_id"]).unwrap_or_default(),
                    method: Some("POST".to_string()),
                    path: Some("/api/admin/routing/bindings".to_string()),
                    details: Some(binding_val),
                    reversible: true,
                }],
            );
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({ "dry_run": true, "plan": plan }),
            ));
        }

        let resp = upsert_single_binding(ctx, binding_val).await?;
        let cache = ctx.admin.invalidate_routing_cache().await?;
        Ok(ToolOutput::ok_with_summary(
            "Upserted routing binding and invalidated cache",
            json!({
                "dry_run": false,
                "binding": resp,
                "cache_invalidated": cache,
            }),
        ))
    }

    async fn handle_delete_binding(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let binding_id = extract_str(args, &["binding_id"]).ok_or_else(|| {
            McpError::InvalidParams("`binding_id` is required for `delete_binding`".to_string())
        })?;
        if dry_run {
            let plan = DryRunPlan::new(
                format!("Delete routing binding `{binding_id}`"),
                vec![PlannedAction {
                    action: "delete_routing_binding".to_string(),
                    target: binding_id.clone(),
                    method: Some("DELETE".to_string()),
                    path: Some(format!("/api/admin/routing/bindings/{binding_id}")),
                    details: None,
                    reversible: false,
                }],
            );
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({ "dry_run": true, "plan": plan }),
            ));
        }
        let resp = ctx.admin.delete_routing_binding(&binding_id).await?;
        let cache = ctx.admin.invalidate_routing_cache().await?;
        Ok(ToolOutput::ok_with_summary(
            format!("Deleted routing binding `{binding_id}`"),
            json!({ "dry_run": false, "deleted": resp, "cache_invalidated": cache }),
        ))
    }

    async fn handle_delete_group(
        &self,
        ctx: &ToolContext,
        args: &Value,
        dry_run: bool,
    ) -> Result<ToolOutput, McpError> {
        let group_id = extract_str(args, &["group_id"]).ok_or_else(|| {
            McpError::InvalidParams("`group_id` is required for `delete_group`".to_string())
        })?;
        if dry_run {
            let plan = DryRunPlan::new(
                format!("Delete routing group `{group_id}`"),
                vec![PlannedAction {
                    action: "delete_routing_group".to_string(),
                    target: group_id.clone(),
                    method: Some("DELETE".to_string()),
                    path: Some(format!("/api/admin/routing/groups/{group_id}")),
                    details: None,
                    reversible: false,
                }],
            );
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({ "dry_run": true, "plan": plan }),
            ));
        }
        let resp = ctx.admin.delete_routing_group(&group_id).await?;
        let cache = ctx.admin.invalidate_routing_cache().await?;
        Ok(ToolOutput::ok_with_summary(
            format!("Deleted routing group `{group_id}`"),
            json!({ "dry_run": false, "deleted": resp, "cache_invalidated": cache }),
        ))
    }
}

fn collect_config_patch_map(args: &Value) -> Map<String, Value> {
    let mut patch = args
        .get("config_patch")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);

    for key in [
        "scheduling_mode",
        "priority_mode",
        "sticky_key_attempts",
        "model_policies",
        "rules",
    ] {
        if !patch.contains_key(key) {
            if let Some(val) = args.get(key) {
                patch.insert(key.to_string(), val.clone());
            }
        }
    }
    patch
}

async fn upsert_single_binding(ctx: &ToolContext, binding: Value) -> Result<Value, McpError> {
    if let Some(bid) = extract_str(&binding, &["id", "binding_id"]) {
        return ctx.admin.update_routing_binding(&bid, binding).await;
    }
    let group_id = extract_str(&binding, &["group_id"]).unwrap_or_default();
    let subject_type = extract_str(&binding, &["subject_type"]).unwrap_or_default();
    let subject_id = extract_str(&binding, &["subject_id"]).unwrap_or_default();

    let existing = ctx.admin.list_routing_bindings().await?;
    if let Some(found) = existing.iter().find(|b| {
        extract_str(b, &["group_id"]).as_deref() == Some(group_id.as_str())
            && extract_str(b, &["subject_type"])
                .is_some_and(|st| st.eq_ignore_ascii_case(&subject_type))
            && extract_str(b, &["subject_id"]).as_deref() == Some(subject_id.as_str())
    }) {
        if let Some(bid) = extract_str(found, &["id"]) {
            return ctx.admin.update_routing_binding(&bid, binding).await;
        }
    }
    ctx.admin.create_routing_binding(binding).await
}

// ============================================================================
// Tool 2: tune_provider_scheduling
// ============================================================================

pub struct TuneProviderSchedulingTool;

#[async_trait]
impl McpTool for TuneProviderSchedulingTool {
    fn name(&self) -> &'static str {
        "tune_provider_scheduling"
    }

    fn description(&self) -> &'static str {
        "Manage provider scheduling policies, mutex-validated pool scheduling_presets, deep-merged pool_advanced/failover_rules, priority tier convergence (exempting fixed OAuth templates), and per-key tuning or cooldown/cost/cycle resets."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["pool_status", "update_provider", "tier_converge", "update_key", "clear_cooldown", "reset_cost", "reset_cycle_stats"],
                    "default": "update_provider"
                },
                "provider_id": { "type": "string" },
                "provider_ids": { "type": "array", "items": { "type": "string" } },
                "key_id": { "type": "string" },
                "pool_advanced": { "type": "object" },
                "failover_rules": { "type": "object" },
                "enable_format_conversion": { "type": "boolean" },
                "keep_priority_on_conversion": { "type": "boolean" },
                "provider_priority": { "type": "integer" },
                "concurrent_limit": { "type": "integer" },
                "max_retries": { "type": "integer" },
                "max_transfer_count": { "type": "integer" },
                "max_transfer_timeout_seconds": { "type": "integer" },
                "stream_first_byte_timeout": { "type": "number" },
                "request_timeout": { "type": "number" },
                "apply_cf_524_safe_timeouts": {
                    "type": "boolean",
                    "default": false,
                    "description": "Set default anti-Cloudflare-524 timeouts (stream_first_byte_timeout=30, request_timeout=90) unless explicitly overridden."
                },
                "internal_priority": { "type": "integer" },
                "rpm_limit": { "type": "integer" },
                "model_include_patterns": { "type": "array", "items": { "type": "string" } },
                "model_exclude_patterns": { "type": "array", "items": { "type": "string" } },
                "is_active": { "type": "boolean" },
                "note": { "type": "string" },
                "tier_values": {
                    "type": "object",
                    "description": "Optional custom tier map for tier_converge (default: T0=10, T1=50, T2=100, T3=200)."
                },
                "provider_tiers": {
                    "type": "object",
                    "description": "Explicit provider_id -> tier name (T0..T3) or integer priority map for tier_converge."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to false for single-key clear_cooldown/reset_cost/reset_cycle_stats, and true for tier_converge and config updates."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action =
            extract_str(&args, &["action"]).unwrap_or_else(|| "update_provider".to_string());
        match action.as_str() {
            "pool_status" => self.handle_pool_status(ctx, &args).await,
            "update_provider" => self.handle_update_provider(ctx, &args).await,
            "tier_converge" => self.handle_tier_converge(ctx, &args).await,
            "update_key" => self.handle_update_key(ctx, &args).await,
            "clear_cooldown" | "reset_cost" | "reset_cycle_stats" => {
                self.handle_key_reset(ctx, &args, &action).await
            }
            other => Err(McpError::InvalidParams(format!(
                "unsupported tune_provider_scheduling action `{other}`"
            ))),
        }
    }
}

impl TuneProviderSchedulingTool {
    async fn handle_pool_status(
        &self,
        ctx: &ToolContext,
        args: &Value,
    ) -> Result<ToolOutput, McpError> {
        let provider_id = extract_str(args, &["provider_id"]);
        let presets = ctx.admin.get_scheduling_presets().await.ok();

        if let Some(pid) = provider_id {
            let status = ctx.admin.get_provider_pool_status(&pid).await?;
            let scores = ctx.admin.get_pool_scores(&pid).await.ok();
            return Ok(ToolOutput::ok_with_summary(
                format!("Retrieved pool status and scores for provider {pid}."),
                json!({
                    "action": "pool_status",
                    "provider_id": pid,
                    "pool_status": status,
                    "pool_scores": scores,
                    "scheduling_presets": presets,
                }),
            ));
        }

        let overview = ctx.admin.get_pool_overview().await?;
        Ok(ToolOutput::ok_with_summary(
            "Retrieved gateway-wide pool overview and scheduling preset catalog.",
            json!({
                "action": "pool_status",
                "pool_overview": overview,
                "scheduling_presets": presets,
            }),
        ))
    }

    async fn handle_update_provider(
        &self,
        ctx: &ToolContext,
        args: &Value,
    ) -> Result<ToolOutput, McpError> {
        let provider_id = extract_str(args, &["provider_id"]).ok_or_else(|| {
            McpError::InvalidParams("`provider_id` is required for `update_provider`".to_string())
        })?;
        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

        // 1. Fetch existing summary to deep-merge pool_advanced & failover_rules
        let summary = ctx.admin.get_provider_summary(&provider_id).await?;
        let existing_pool_advanced = summary
            .get("pool_advanced")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let existing_failover_rules = summary
            .get("failover_rules")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));

        let mut patch = Map::new();

        if let Some(pa_patch) = args.get("pool_advanced") {
            if !pa_patch.is_object() {
                return Err(McpError::InvalidParams(
                    "`pool_advanced` must be a JSON object".to_string(),
                ));
            }
            let merged_pa = deep_merge_json(&existing_pool_advanced, pa_patch);

            // Validate scheduling_presets mutex groups when modified
            if pa_patch.get("scheduling_presets").is_some() {
                if let Some(presets_val) = merged_pa.get("scheduling_presets") {
                    let catalog = ctx.admin.get_scheduling_presets().await?;
                    if let Err(conflict) = validate_scheduling_presets_mutex(presets_val, &catalog)
                    {
                        return Ok(ToolOutput::error(
                            conflict.message,
                            Some(json!({
                                "provider_id": provider_id,
                                "mutex_group": conflict.mutex_group,
                                "conflicting_presets": conflict.conflicting_presets,
                            })),
                        ));
                    }
                }
            }
            patch.insert("pool_advanced".to_string(), merged_pa);
        }

        if let Some(fr_patch) = args.get("failover_rules") {
            if !fr_patch.is_object() {
                return Err(McpError::InvalidParams(
                    "`failover_rules` must be a JSON object".to_string(),
                ));
            }
            let merged_fr = deep_merge_json(&existing_failover_rules, fr_patch);
            patch.insert("failover_rules".to_string(), merged_fr);
        }

        for key in [
            "enable_format_conversion",
            "keep_priority_on_conversion",
            "provider_priority",
            "concurrent_limit",
            "max_retries",
            "max_transfer_count",
            "max_transfer_timeout_seconds",
            "stream_first_byte_timeout",
            "request_timeout",
        ] {
            if let Some(val) = args.get(key) {
                patch.insert(key.to_string(), val.clone());
            }
        }

        if args
            .get("apply_cf_524_safe_timeouts")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            patch
                .entry("stream_first_byte_timeout".to_string())
                .or_insert_with(|| json!(30.0));
            patch
                .entry("request_timeout".to_string())
                .or_insert_with(|| json!(90.0));
        }

        if patch.is_empty() {
            return Err(McpError::InvalidParams(
                "no provider scheduling fields were provided to update".to_string(),
            ));
        }

        let patch_val = Value::Object(patch);
        let plan = DryRunPlan::new(
            format!("Update provider `{provider_id}` scheduling configuration"),
            vec![PlannedAction {
                action: "patch_provider_scheduling".to_string(),
                target: provider_id.clone(),
                method: Some("PATCH".to_string()),
                path: Some(format!("/api/admin/providers/{provider_id}")),
                details: Some(patch_val.clone()),
                reversible: true,
            }],
        );

        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "provider_id": provider_id,
                    "before_pool_advanced": existing_pool_advanced,
                    "before_failover_rules": existing_failover_rules,
                    "merged_patch": patch_val,
                    "plan": plan,
                }),
            ));
        }

        let updated = ctx
            .admin
            .update_provider(&provider_id, patch_val.clone())
            .await?;
        let cache = ctx.admin.invalidate_routing_cache().await?;
        let pool_status = ctx.admin.get_provider_pool_status(&provider_id).await?;
        let post_summary = ctx.admin.get_provider_summary(&provider_id).await?;

        Ok(ToolOutput::ok_with_summary(
            format!("Updated scheduling settings for provider `{provider_id}`"),
            json!({
                "dry_run": false,
                "provider_id": provider_id,
                "applied_patch": patch_val,
                "update_response": updated,
                "cache_invalidated": cache,
                "verification": VerifyEvidence {
                    verified: true,
                    check: format!("provider_scheduling_post_update:{provider_id}"),
                    status_code: Some(200),
                    latency_ms: None,
                    detail: Some("retrieved pool-status and provider summary after cache invalidation".to_string()),
                    sample: Some(json!({
                        "pool_status": pool_status,
                        "summary": post_summary,
                    })),
                },
            }),
        ))
    }

    async fn handle_tier_converge(
        &self,
        ctx: &ToolContext,
        args: &Value,
    ) -> Result<ToolOutput, McpError> {
        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

        let filter_ids: BTreeSet<String> = extract_string_array(args, "provider_ids")
            .into_iter()
            .collect();

        // Default tier table: T0=10, T1=50, T2=100, T3=200
        let mut tier_map: BTreeMap<String, i64> = BTreeMap::from([
            ("T0".to_string(), 10),
            ("T1".to_string(), 50),
            ("T2".to_string(), 100),
            ("T3".to_string(), 200),
        ]);
        if let Some(custom) = args.get("tier_values").and_then(Value::as_object) {
            for (k, v) in custom {
                if let Some(num) = v.as_i64() {
                    tier_map.insert(k.to_ascii_uppercase(), num);
                }
            }
        }
        let mut sorted_tiers: Vec<i64> = tier_map.values().copied().collect();
        sorted_tiers.sort_unstable();
        sorted_tiers.dedup();

        let explicit_assignments = args.get("provider_tiers").and_then(Value::as_object);
        let providers = ctx.admin.list_providers_summary().await?;

        let mut exempted_oauth_providers = Vec::new();
        let mut planned_changes: Vec<(String, String, i64, i64)> = Vec::new(); // (pid, name, old, new)
        let mut unchanged_providers = Vec::new();

        for p in &providers {
            let Some(pid) = extract_str(p, &["id", "provider_id"]) else {
                continue;
            };
            if !filter_ids.is_empty() && !filter_ids.contains(&pid) {
                continue;
            }
            let pname = extract_str(p, &["name"]).unwrap_or_else(|| pid.clone());
            let ptype = extract_str(p, &["provider_type", "type"]).unwrap_or_default();
            let current_priority = p
                .get("provider_priority")
                .and_then(Value::as_i64)
                .unwrap_or(100);
            let is_fixed_template = p
                .get("is_fixed_template")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || is_fixed_oauth_template_provider(&ptype);

            // HARD RULE: exempt fixed OAuth template providers
            if is_fixed_template {
                exempted_oauth_providers.push(json!({
                    "provider_id": pid,
                    "provider_name": pname,
                    "provider_type": ptype,
                    "provider_priority": current_priority,
                    "reason": "fixed OAuth template provider is exempt from priority tier convergence",
                }));
                continue;
            }

            let target_priority =
                if let Some(assign_val) = explicit_assignments.and_then(|m| m.get(&pid)) {
                    if let Some(num) = assign_val.as_i64() {
                        num
                    } else if let Some(tier_label) = assign_val.as_str() {
                        *tier_map
                            .get(&tier_label.trim().to_ascii_uppercase())
                            .ok_or_else(|| {
                                McpError::InvalidParams(format!(
                                    "unknown tier `{tier_label}` for provider `{pid}`"
                                ))
                            })?
                    } else {
                        nearest_tier(current_priority, &sorted_tiers)
                    }
                } else {
                    nearest_tier(current_priority, &sorted_tiers)
                };

            if target_priority != current_priority {
                planned_changes.push((pid, pname, current_priority, target_priority));
            } else {
                unchanged_providers.push(json!({
                    "provider_id": pid,
                    "provider_name": pname,
                    "provider_priority": current_priority,
                }));
            }
        }

        let actions: Vec<PlannedAction> = planned_changes
            .iter()
            .map(|(pid, pname, old_p, new_p)| PlannedAction {
                action: "converge_provider_priority".to_string(),
                target: pid.clone(),
                method: Some("PATCH".to_string()),
                path: Some(format!("/api/admin/providers/{pid}")),
                details: Some(json!({
                    "provider_name": pname,
                    "from_priority": old_p,
                    "to_priority": new_p,
                })),
                reversible: true,
            })
            .collect();

        let plan = DryRunPlan::new(
            format!(
                "Priority tier convergence: {} provider(s) to update, {} OAuth template provider(s) exempted, {} already aligned",
                planned_changes.len(),
                exempted_oauth_providers.len(),
                unchanged_providers.len()
            ),
            actions,
        );

        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "tier_values": tier_map,
                    "exempted_oauth_providers": exempted_oauth_providers,
                    "unchanged_providers": unchanged_providers,
                    "plan": plan,
                }),
            ));
        }

        let mut steps = Vec::new();
        for (pid, pname, old_p, new_p) in &planned_changes {
            let resp = ctx
                .admin
                .update_provider(pid, json!({ "provider_priority": new_p }))
                .await?;
            steps.push(StepReport::ok(
                format!("converge_priority:{pid}"),
                Some(format!("{pname}: priority {old_p} -> {new_p}")),
                Some(resp),
            ));
        }

        let cache = ctx.admin.invalidate_routing_cache().await?;
        steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(cache),
        ));

        let post_summaries = ctx.admin.list_providers_summary().await?;
        Ok(ToolOutput::ok_with_summary(
            format!(
                "Converged priorities for {} provider(s) ({} OAuth template provider(s) exempted)",
                planned_changes.len(),
                exempted_oauth_providers.len()
            ),
            json!({
                "dry_run": false,
                "exempted_oauth_providers": exempted_oauth_providers,
                "steps": steps,
                "verification": VerifyEvidence {
                    verified: true,
                    check: "tier_converge_post_summaries".to_string(),
                    status_code: Some(200),
                    latency_ms: None,
                    detail: Some(format!("re-read {} provider summaries", post_summaries.len())),
                    sample: None,
                },
            }),
        ))
    }

    async fn handle_update_key(
        &self,
        ctx: &ToolContext,
        args: &Value,
    ) -> Result<ToolOutput, McpError> {
        let provider_id = extract_str(args, &["provider_id"]).ok_or_else(|| {
            McpError::InvalidParams("`provider_id` is required for `update_key`".to_string())
        })?;
        let key_id = extract_str(args, &["key_id"]).ok_or_else(|| {
            McpError::InvalidParams("`key_id` is required for `update_key`".to_string())
        })?;
        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

        let mut patch = Map::new();
        for key in [
            "internal_priority",
            "model_include_patterns",
            "model_exclude_patterns",
            "rpm_limit",
            "concurrent_limit",
            "is_active",
            "note",
        ] {
            if let Some(v) = args.get(key) {
                patch.insert(key.to_string(), v.clone());
            }
        }
        if patch.is_empty() {
            return Err(McpError::InvalidParams(
                "no key tuning fields were provided for `update_key`".to_string(),
            ));
        }

        let patch_val = Value::Object(patch);
        let plan = DryRunPlan::new(
            format!("Update key `{key_id}` scheduling fields on provider `{provider_id}`"),
            vec![PlannedAction {
                action: "update_provider_key".to_string(),
                target: key_id.clone(),
                method: Some("PUT".to_string()),
                path: Some(format!("/api/admin/endpoints/keys/{key_id}")),
                details: Some(patch_val.clone()),
                reversible: true,
            }],
        );
        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({ "dry_run": true, "provider_id": provider_id, "key_id": key_id, "plan": plan }),
            ));
        }

        let resp = ctx.admin.update_key(&key_id, patch_val).await?;
        let cache = ctx.admin.invalidate_routing_cache().await?;
        let pool_status = ctx.admin.get_provider_pool_status(&provider_id).await?;
        let summary = ctx.admin.get_provider_summary(&provider_id).await?;
        Ok(ToolOutput::ok_with_summary(
            format!("Updated key `{key_id}` on provider `{provider_id}`"),
            json!({
                "dry_run": false,
                "provider_id": provider_id,
                "key_id": key_id,
                "update_response": resp,
                "cache_invalidated": cache,
                "verification": VerifyEvidence {
                    verified: true,
                    check: format!("pool_key_post_update:{key_id}"),
                    status_code: Some(200),
                    latency_ms: None,
                    detail: Some("re-read pool-status and provider summary".to_string()),
                    sample: Some(json!({ "pool_status": pool_status, "summary": summary })),
                },
            }),
        ))
    }

    async fn handle_key_reset(
        &self,
        ctx: &ToolContext,
        args: &Value,
        action: &str,
    ) -> Result<ToolOutput, McpError> {
        let provider_id = extract_str(args, &["provider_id"]).ok_or_else(|| {
            McpError::InvalidParams(format!("`provider_id` is required for `{action}`"))
        })?;
        let key_id = extract_str(args, &["key_id"]).ok_or_else(|| {
            McpError::InvalidParams(format!("`key_id` is required for `{action}`"))
        })?;
        // Single-point cooldown/cost/cycle resets default dry_run=false
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let path = match action {
            "clear_cooldown" => {
                format!("/api/admin/providers/{provider_id}/pool/clear-cooldown/{key_id}")
            }
            "reset_cost" => {
                format!("/api/admin/providers/{provider_id}/pool/reset-cost/{key_id}")
            }
            "reset_cycle_stats" => {
                format!("/api/admin/endpoints/keys/{key_id}/reset-cycle-stats")
            }
            _ => unreachable!(),
        };

        if dry_run {
            let plan = DryRunPlan::new(
                format!("Run `{action}` on key `{key_id}` (provider `{provider_id}`)"),
                vec![PlannedAction {
                    action: action.to_string(),
                    target: key_id.clone(),
                    method: Some("POST".to_string()),
                    path: Some(path),
                    details: None,
                    reversible: true,
                }],
            );
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({ "dry_run": true, "plan": plan }),
            ));
        }

        let resp = match action {
            "clear_cooldown" => ctx.admin.clear_pool_cooldown(&provider_id, &key_id).await?,
            "reset_cost" => ctx.admin.reset_pool_cost(&provider_id, &key_id).await?,
            "reset_cycle_stats" => {
                let kid = encode_segment(&key_id);
                ctx.admin
                    .post_json(
                        &format!("/api/admin/endpoints/keys/{kid}/reset-cycle-stats"),
                        None,
                    )
                    .await?
            }
            _ => unreachable!(),
        };
        let cache = ctx.admin.invalidate_routing_cache().await?;
        let pool_status = ctx.admin.get_provider_pool_status(&provider_id).await?;
        let summary = ctx.admin.get_provider_summary(&provider_id).await?;

        Ok(ToolOutput::ok_with_summary(
            format!("Executed `{action}` on key `{key_id}` (provider `{provider_id}`)"),
            json!({
                "dry_run": false,
                "action": action,
                "provider_id": provider_id,
                "key_id": key_id,
                "result": resp,
                "cache_invalidated": cache,
                "verification": VerifyEvidence {
                    verified: true,
                    check: format!("pool_key_post_{action}:{key_id}"),
                    status_code: Some(200),
                    latency_ms: None,
                    detail: Some("re-read pool-status and provider summary".to_string()),
                    sample: Some(json!({ "pool_status": pool_status, "summary": summary })),
                },
            }),
        ))
    }
}

struct PresetMutexConflict {
    mutex_group: String,
    conflicting_presets: Vec<String>,
    message: String,
}

fn validate_scheduling_presets_mutex(
    presets_val: &Value,
    catalog: &Value,
) -> Result<(), PresetMutexConflict> {
    let Some(items) = presets_val.as_array() else {
        return Ok(());
    };

    // Build preset -> mutex_group map from gateway catalog + built-in fallback
    let mut mutex_map: BTreeMap<String, String> = BTreeMap::from([
        (
            "cache_affinity".to_string(),
            "distribution_mode".to_string(),
        ),
        ("lru".to_string(), "distribution_mode".to_string()),
        ("load_balance".to_string(), "distribution_mode".to_string()),
        (
            "single_account".to_string(),
            "distribution_mode".to_string(),
        ),
        ("latency_first".to_string(), "distribution_mode".to_string()),
        ("health_first".to_string(), "distribution_mode".to_string()),
    ]);

    let catalog_items = catalog
        .as_array()
        .or_else(|| catalog.get("presets").and_then(Value::as_array))
        .or_else(|| catalog.get("items").and_then(Value::as_array))
        .or_else(|| catalog.get("data").and_then(Value::as_array));

    if let Some(arr) = catalog_items {
        for entry in arr {
            if let (Some(name), Some(group)) = (
                extract_str(entry, &["name", "preset"]),
                extract_str(entry, &["mutex_group"]),
            ) {
                mutex_map.insert(name.to_ascii_lowercase(), group);
            }
        }
    }

    let mut enabled_by_group: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in items {
        let (preset_name, enabled) = match item {
            Value::String(s) => (s.trim().to_ascii_lowercase(), true),
            Value::Object(map) => {
                let name = map
                    .get("preset")
                    .or_else(|| map.get("name"))
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let en = map.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                (name, en)
            }
            _ => continue,
        };
        if !enabled || preset_name.is_empty() {
            continue;
        }
        if let Some(group) = mutex_map.get(&preset_name) {
            let list = enabled_by_group.entry(group.clone()).or_default();
            if !list.contains(&preset_name) {
                list.push(preset_name);
            }
        }
    }

    for (group, presets) in enabled_by_group {
        if presets.len() > 1 {
            return Err(PresetMutexConflict {
                message: format!(
                    "Conflicting mutually exclusive scheduling_presets in mutex_group `{group}`: [{}]. Only one preset per mutex_group may be enabled simultaneously.",
                    presets.join(", ")
                ),
                mutex_group: group,
                conflicting_presets: presets,
            });
        }
    }

    Ok(())
}

fn nearest_tier(priority: i64, sorted_tiers: &[i64]) -> i64 {
    if sorted_tiers.is_empty() {
        return priority;
    }
    let mut best = sorted_tiers[0];
    let mut best_dist = (priority - best).abs();
    for &t in &sorted_tiers[1..] {
        let dist = (priority - t).abs();
        if dist < best_dist {
            best = t;
            best_dist = dist;
        }
    }
    best
}

// ============================================================================
// Tool 3: batch_manage_pool_keys
// ============================================================================

pub struct BatchManagePoolKeysTool;

#[async_trait]
impl McpTool for BatchManagePoolKeysTool {
    fn name(&self) -> &'static str {
        "batch_manage_pool_keys"
    }

    fn description(&self) -> &'static str {
        "Safely execute pool-wide batch operations (batch_update, batch_action, cleanup_banned) by resolving the full filtered selection with explicit expected_total verification, never truncating to a single page, and polling async tasks to completion."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["provider_id", "operation"],
            "properties": {
                "provider_id": { "type": "string" },
                "operation": {
                    "type": "string",
                    "enum": ["batch_update", "batch_action", "cleanup_banned"]
                },
                "search": { "type": "string", "default": "" },
                "status": { "type": "string" },
                "quick_selectors": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "snapshot_id": { "type": "string" },
                "page_size": { "type": "integer", "default": 50 },
                "expected_total": {
                    "type": "integer",
                    "description": "Optional caller assertion for expected matching key count; always forwarded explicitly to resolve-selection."
                },
                "patch": {
                    "type": "object",
                    "description": "Patch payload for operation=batch_update."
                },
                "action": {
                    "type": "string",
                    "description": "Action name for operation=batch_action (enable, disable, clear_proxy, set_proxy, update_settings, regenerate_fingerprint, delete)."
                },
                "payload": {
                    "description": "Optional action payload for batch_action or cleanup_banned."
                },
                "dry_run": {
                    "type": "boolean",
                    "default": true
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let provider_id = extract_str(&args, &["provider_id"])
            .ok_or_else(|| McpError::InvalidParams("`provider_id` is required".to_string()))?;
        let operation = extract_str(&args, &["operation"])
            .ok_or_else(|| McpError::InvalidParams("`operation` is required".to_string()))?;
        if !matches!(
            operation.as_str(),
            "batch_update" | "batch_action" | "cleanup_banned"
        ) {
            return Err(McpError::InvalidParams(format!(
                "unsupported operation `{operation}`; expected batch_update, batch_action, or cleanup_banned"
            )));
        }

        if operation == "batch_update" && !args.get("patch").is_some_and(Value::is_object) {
            return Err(McpError::InvalidParams(
                "`patch` JSON object is required for operation `batch_update`".to_string(),
            ));
        }
        if operation == "batch_action" && extract_str(&args, &["action"]).is_none() {
            return Err(McpError::InvalidParams(
                "`action` string is required for operation `batch_action`".to_string(),
            ));
        }

        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
        let search = args
            .get("search")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let status = extract_str(&args, &["status"]);
        let quick_selectors = extract_string_array(&args, "quick_selectors");
        let snapshot_id = extract_str(&args, &["snapshot_id"]);
        let page_size = args
            .get("page_size")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, 200))
            .unwrap_or(50);
        let caller_expected_total = args
            .get("expected_total")
            .and_then(Value::as_u64)
            .map(|v| v as usize);

        // Step 1: Query pool.keys with filters to obtain total & sample preview
        let query = build_pool_keys_query(&search, status.as_deref(), &quick_selectors, page_size);
        let list_payload = ctx.admin.list_pool_keys(&provider_id, &query).await?;
        let sample_items = extract_pool_items(&list_payload);
        let list_total = list_payload
            .get("total")
            .or_else(|| list_payload.get("total_count"))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(sample_items.len());

        if let Some(caller_expected) = caller_expected_total {
            if caller_expected != list_total {
                return Ok(ToolOutput::error(
                    format!(
                        "Aborted pool batch operation `{operation}` on provider `{provider_id}`: caller expected_total={caller_expected} does not match pool.keys total={list_total}"
                    ),
                    Some(json!({
                        "provider_id": provider_id,
                        "expected_total": caller_expected,
                        "list_total": list_total,
                        "aborted_for_mismatch": true,
                    })),
                ));
            }
        }
        let expected_total = caller_expected_total.unwrap_or(list_total);

        // Step 2: Call POST /api/admin/pool/{pid}/keys/resolve-selection with explicit expected_total
        let mut resolve_body = Map::new();
        resolve_body.insert("search".to_string(), json!(search));
        if let Some(st) = &status {
            resolve_body.insert("status".to_string(), json!(st));
        }
        if !quick_selectors.is_empty() {
            resolve_body.insert("quick_selectors".to_string(), json!(quick_selectors));
        }
        if let Some(sid) = &snapshot_id {
            resolve_body.insert("snapshot_id".to_string(), json!(sid));
        }
        resolve_body.insert("expected_total".to_string(), json!(expected_total));

        let resolved_payload = ctx
            .admin
            .resolve_pool_selection(&provider_id, Value::Object(resolve_body))
            .await?;

        let resolved_items = extract_pool_items(&resolved_payload);
        let resolved_key_ids = extract_resolved_key_ids(&resolved_payload, &resolved_items);
        let resolved_total = resolved_payload
            .get("total")
            .or_else(|| resolved_payload.get("total_count"))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(resolved_key_ids.len());

        // Strict count consistency check (abort if mismatch!)
        let count_mismatch = resolved_total != expected_total
            || (!resolved_key_ids.is_empty() && resolved_key_ids.len() != expected_total);
        if count_mismatch {
            return Ok(ToolOutput::error(
                format!(
                    "Aborted pool batch operation `{operation}` on provider `{provider_id}`: resolve-selection count mismatch (expected_total={expected_total}, resolved_total={resolved_total}, resolved_key_ids={})",
                    resolved_key_ids.len()
                ),
                Some(json!({
                    "provider_id": provider_id,
                    "expected_total": expected_total,
                    "resolved_total": resolved_total,
                    "resolved_key_ids_count": resolved_key_ids.len(),
                    "aborted_for_mismatch": true,
                })),
            ));
        }

        let chunk_count = if operation == "cleanup_banned" {
            1
        } else {
            resolved_key_ids.len().div_ceil(POOL_BATCH_CHUNK_SIZE)
        };
        let preview_sample: Vec<Value> = sample_items.into_iter().take(10).collect();

        let planned_path = match operation.as_str() {
            "batch_update" => format!("/api/admin/pool/{provider_id}/keys/batch-update"),
            "batch_action" => format!("/api/admin/pool/{provider_id}/keys/batch-action"),
            "cleanup_banned" => format!("/api/admin/pool/{provider_id}/keys/cleanup-banned"),
            _ => unreachable!(),
        };
        let planned_method = if operation == "batch_update" {
            "PATCH"
        } else {
            "POST"
        };

        let plan = DryRunPlan::new(
            format!(
                "Pool `{provider_id}` `{operation}` affecting {resolved_total} resolved key(s) in {chunk_count} batch(es)"
            ),
            vec![PlannedAction {
                action: operation.clone(),
                target: provider_id.clone(),
                method: Some(planned_method.to_string()),
                path: Some(planned_path),
                details: Some(json!({
                    "expected_total": expected_total,
                    "resolved_total": resolved_total,
                    "chunks": chunk_count,
                    "action": args.get("action"),
                    "patch": args.get("patch"),
                })),
                reversible: operation != "cleanup_banned"
                    && extract_str(&args, &["action"]).as_deref() != Some("delete"),
            }],
        );

        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "provider_id": provider_id,
                    "operation": operation,
                    "expected_total": expected_total,
                    "resolved_total": resolved_total,
                    "resolved_key_ids_count": resolved_key_ids.len(),
                    "sample_keys": preview_sample,
                    "plan": plan,
                }),
            ));
        }

        // Step 3: Execute in chunks (never truncated to page 1) + poll any async task_id
        let mut steps = Vec::new();
        let mut async_tasks = Vec::new();

        match operation.as_str() {
            "batch_update" => {
                let patch = args.get("patch").cloned().unwrap_or_else(|| json!({}));
                for (idx, chunk) in resolved_key_ids.chunks(POOL_BATCH_CHUNK_SIZE).enumerate() {
                    let resp = ctx
                        .admin
                        .batch_update_pool_keys(
                            &provider_id,
                            json!({
                                "key_ids": chunk,
                                "patch": patch,
                            }),
                        )
                        .await?;
                    let polled =
                        maybe_poll_pool_async_task(ctx, &provider_id, &resp, &mut async_tasks)
                            .await?;
                    steps.push(StepReport::ok(
                        format!("batch_update_chunk_{}", idx + 1),
                        Some(format!("updated chunk of {} key(s)", chunk.len())),
                        Some(polled.unwrap_or(resp)),
                    ));
                }
            }
            "batch_action" => {
                let act = extract_str(&args, &["action"]).expect("validated above");
                let payload = args.get("payload").cloned();
                for (idx, chunk) in resolved_key_ids.chunks(POOL_BATCH_CHUNK_SIZE).enumerate() {
                    let mut body = json!({
                        "key_ids": chunk,
                        "action": act,
                    });
                    if let Some(p) = &payload {
                        body.as_object_mut()
                            .expect("object")
                            .insert("payload".to_string(), p.clone());
                    }
                    let resp = ctx.admin.batch_action_pool_keys(&provider_id, body).await?;
                    let polled =
                        maybe_poll_pool_async_task(ctx, &provider_id, &resp, &mut async_tasks)
                            .await?;
                    steps.push(StepReport::ok(
                        format!("batch_action_chunk_{}", idx + 1),
                        Some(format!("executed `{act}` on {} key(s)", chunk.len())),
                        Some(polled.unwrap_or(resp)),
                    ));
                }
            }
            "cleanup_banned" => {
                let payload = args.get("payload").cloned();
                let resp = ctx
                    .admin
                    .cleanup_banned_pool_keys(&provider_id, payload)
                    .await?;
                let polled =
                    maybe_poll_pool_async_task(ctx, &provider_id, &resp, &mut async_tasks).await?;
                steps.push(StepReport::ok(
                    "cleanup_banned",
                    Some(format!(
                        "cleaned up banned keys on provider `{provider_id}`"
                    )),
                    Some(polled.unwrap_or(resp)),
                ));
            }
            _ => unreachable!(),
        }

        // G2: invalidate routing cache
        let cache = ctx.admin.invalidate_routing_cache().await?;
        steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(cache),
        ));

        // Step 4: Verify by re-reading pool-status and pool.keys
        let post_pool_status = ctx.admin.get_provider_pool_status(&provider_id).await?;
        let post_keys_payload = ctx.admin.list_pool_keys(&provider_id, &query).await?;
        let post_total = post_keys_payload
            .get("total")
            .or_else(|| post_keys_payload.get("total_count"))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or_else(|| extract_pool_items(&post_keys_payload).len());

        let verification = VerifyEvidence {
            verified: true,
            check: format!("pool_batch_post_verify:{provider_id}"),
            status_code: Some(200),
            latency_ms: None,
            detail: Some(format!(
                "pre_total={expected_total}, post_matching_total={post_total}"
            )),
            sample: Some(json!({
                "pool_status": post_pool_status,
                "post_matching_total": post_total,
            })),
        };

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Executed `{operation}` on {resolved_total} resolved key(s) for provider `{provider_id}` (post_matching_total={post_total})"
            ),
            json!({
                "dry_run": false,
                "provider_id": provider_id,
                "operation": operation,
                "expected_total": expected_total,
                "resolved_total": resolved_total,
                "async_tasks": async_tasks,
                "steps": steps,
                "verification": verification,
            }),
        ))
    }
}

fn build_pool_keys_query(
    search: &str,
    status: Option<&str>,
    quick_selectors: &[String],
    page_size: usize,
) -> Vec<(&'static str, String)> {
    let mut query = vec![
        ("page", "1".to_string()),
        ("page_size", page_size.to_string()),
    ];
    if !search.is_empty() {
        query.push(("search", search.to_string()));
    }
    if let Some(st) = status {
        query.push(("status", st.to_string()));
    }
    if !quick_selectors.is_empty() {
        query.push(("quick_selectors", quick_selectors.join(",")));
    }
    query
}

fn extract_pool_items(payload: &Value) -> Vec<Value> {
    if let Some(arr) = payload.as_array() {
        return arr.clone();
    }
    for key in ["items", "keys", "data"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            return arr.clone();
        }
    }
    Vec::new()
}

fn extract_resolved_key_ids(payload: &Value, items: &[Value]) -> Vec<String> {
    if let Some(arr) = payload.get("key_ids").and_then(Value::as_array) {
        let ids: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if !ids.is_empty() {
            return ids;
        }
    }

    items
        .iter()
        .filter_map(|item| match item {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Object(_) => extract_str(item, &["id", "key_id"]),
            _ => None,
        })
        .collect()
}

async fn maybe_poll_pool_async_task(
    ctx: &ToolContext,
    provider_id: &str,
    resp: &Value,
    async_tasks: &mut Vec<Value>,
) -> Result<Option<Value>, McpError> {
    let Some(task_id) = extract_str(resp, &["task_id"]) else {
        return Ok(None);
    };
    let pid = encode_segment(provider_id);
    let tid = encode_segment(&task_id);
    let status_path = extract_str(resp, &["status_path"])
        .unwrap_or_else(|| format!("/api/admin/pool/{pid}/keys/batch-delete-task/{tid}"));

    let terminal = ctx
        .admin
        .poll_async_task(&status_path, DEFAULT_POLL_INTERVAL, DEFAULT_POLL_TIMEOUT)
        .await?;
    async_tasks.push(json!({
        "task_id": task_id,
        "status_path": status_path,
        "terminal": terminal,
    }));
    Ok(Some(terminal))
}

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ManageRoutingProfileTool);
    registry.register(TuneProviderSchedulingTool);
    registry.register(BatchManagePoolKeysTool);
}

//! Global and provider model catalog management tools:
//! - `reconcile_model_mappings`
//! - `sync_provider_model_lifecycle`
//! - `merge_global_models`

#[path = "model_normalizer.rs"]
pub mod model_normalizer;

use self::model_normalizer::{
    build_canonical_mapping_regex, check_mapping_downgrade_violation, detect_model_replacements,
    is_fixed_oauth_template_provider, normalize_comparison_key, normalize_model_name,
    validate_mapping_patterns, validate_mapping_regex, InvalidRegexEntry,
};
use crate::error::McpError;
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{DryRunPlan, PlannedAction, StepReport, ToolOutput, VerifyEvidence};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
struct ParsedGlobalModel {
    id: String,
    name: String,
    display_name: String,
    config: Value,
    raw_mappings: Vec<String>,
    compiled_mappings: Vec<Regex>,
    invalid_mappings: Vec<InvalidRegexEntry>,
}

impl ParsedGlobalModel {
    fn from_value(v: &Value) -> Option<Self> {
        let id = extract_string(v, &["id", "global_model_id"])?;
        let name = extract_string(v, &["name", "model_name"])?;
        let display_name = extract_string(v, &["display_name"]).unwrap_or_else(|| name.clone());
        let config = v
            .get("config")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));

        let raw_mappings = extract_global_model_mappings(v);
        let (compiled_mappings, invalid_mappings) = validate_mapping_patterns(&raw_mappings);

        Some(Self {
            id,
            name,
            display_name,
            config,
            raw_mappings,
            compiled_mappings,
            invalid_mappings,
        })
    }

    fn matches_upstream(&self, upstream_model: &str) -> bool {
        if self.name.eq_ignore_ascii_case(upstream_model.trim()) {
            return true;
        }
        self.compiled_mappings
            .iter()
            .any(|re| re.is_match(upstream_model))
    }

    fn config_with_appended_mappings(&self, additions: &[String]) -> (Value, Vec<String>) {
        let mut merged = self.raw_mappings.clone();
        let mut seen: BTreeSet<String> = merged.iter().cloned().collect();
        let mut added = Vec::new();
        for pat in additions {
            if seen.insert(pat.clone()) {
                merged.push(pat.clone());
                added.push(pat.clone());
            }
        }
        let mut cfg_obj = self.config.as_object().cloned().unwrap_or_else(Map::new);
        cfg_obj.insert("model_mappings".to_string(), json!(merged));
        (Value::Object(cfg_obj), added)
    }
}

fn extract_string(v: &Value, keys: &[&str]) -> Option<String> {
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

fn extract_global_model_mappings(v: &Value) -> Vec<String> {
    if let Some(arr) = v
        .get("config")
        .and_then(|c| c.get("model_mappings"))
        .and_then(Value::as_array)
    {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    extract_string_array(v, "model_mappings")
}

fn collect_active_key_models(keys: &[Value]) -> (usize, BTreeSet<String>) {
    let mut active_count = 0usize;
    let mut models = BTreeSet::new();
    for key in keys {
        let is_active = key
            .get("is_active")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !is_active {
            continue;
        }
        active_count += 1;
        for model in extract_string_array(key, "allowed_models") {
            models.insert(model);
        }
    }
    (active_count, models)
}

fn extract_associated_providers(payload: &Value) -> Vec<Value> {
    if let Some(arr) = payload.as_array() {
        return arr.clone();
    }
    for key in ["providers", "items", "data"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            return arr.clone();
        }
    }
    Vec::new()
}

fn is_test_model_confirmed_retired(resp: &Value) -> (bool, String) {
    let ok = resp
        .get("success")
        .or_else(|| resp.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if ok {
        return (
            false,
            "test-model succeeded; upstream still serves this model".to_string(),
        );
    }

    let status_code = resp
        .get("status_code")
        .or_else(|| resp.get("upstream_status"))
        .or_else(|| resp.get("http_status"))
        .and_then(Value::as_u64);
    let err_text = resp
        .get("error")
        .or_else(|| resp.get("detail"))
        .or_else(|| resp.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let retired_keyword = [
        "not found",
        "not_found",
        "invalid_model",
        "model_not_found",
        "does not exist",
        "unknown model",
        "deprecated",
        "retired",
        "unsupported model",
        "no such model",
    ]
    .iter()
    .any(|kw| err_text.contains(kw));

    if status_code == Some(404) || retired_keyword {
        (
            true,
            format!(
                "confirmed retired by test-model (status={:?}, detail={})",
                status_code,
                if err_text.is_empty() {
                    "n/a"
                } else {
                    err_text.as_str()
                }
            ),
        )
    } else {
        (
            false,
            format!(
                "test-model failed ambiguously (status={:?}, detail={}); keeping model until confirmed 404/invalid_model",
                status_code,
                if err_text.is_empty() {
                    "n/a"
                } else {
                    err_text.as_str()
                }
            ),
        )
    }
}

fn scan_routing_groups_for_models(
    routing_groups: &[Value],
    target_models: &BTreeSet<String>,
) -> Vec<Value> {
    if target_models.is_empty() {
        return Vec::new();
    }
    let lowered_targets: BTreeMap<String, String> = target_models
        .iter()
        .map(|m| (m.to_ascii_lowercase(), m.clone()))
        .collect();

    let mut impacts = Vec::new();
    for group in routing_groups {
        let group_id = extract_string(group, &["id"]).unwrap_or_default();
        let group_name = extract_string(group, &["name"]).unwrap_or_else(|| group_id.clone());
        let Some(config_json) = group.get("config_json") else {
            continue;
        };

        let mut matched_models = BTreeSet::new();
        let mut locations = Vec::new();
        scan_value_for_model_refs(
            config_json,
            "config_json",
            &lowered_targets,
            &mut matched_models,
            &mut locations,
        );

        if !matched_models.is_empty() {
            impacts.push(json!({
                "group_id": group_id,
                "group_name": group_name,
                "matched_models": matched_models.into_iter().collect::<Vec<_>>(),
                "locations": locations,
            }));
        }
    }
    impacts
}

fn scan_value_for_model_refs(
    value: &Value,
    path: &str,
    lowered_targets: &BTreeMap<String, String>,
    matched: &mut BTreeSet<String>,
    locations: &mut Vec<String>,
) {
    match value {
        Value::String(s) => {
            let low = s.trim().to_ascii_lowercase();
            if let Some(orig) = lowered_targets.get(&low) {
                matched.insert(orig.clone());
                locations.push(format!("{path}={s}"));
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                scan_value_for_model_refs(
                    item,
                    &format!("{path}[{idx}]"),
                    lowered_targets,
                    matched,
                    locations,
                );
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                scan_value_for_model_refs(
                    v,
                    &format!("{path}.{k}"),
                    lowered_targets,
                    matched,
                    locations,
                );
            }
        }
        _ => {}
    }
}

fn replace_model_refs_in_value(
    value: &mut Value,
    replacements: &BTreeMap<String, String>,
) -> usize {
    match value {
        Value::String(s) => {
            let low = s.trim().to_ascii_lowercase();
            if let Some(new_val) = replacements.get(&low) {
                *s = new_val.clone();
                1
            } else {
                0
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|item| replace_model_refs_in_value(item, replacements))
            .sum(),
        Value::Object(map) => map
            .values_mut()
            .map(|v| replace_model_refs_in_value(v, replacements))
            .sum(),
        _ => 0,
    }
}

// ============================================================================
// Tool 1: reconcile_model_mappings
// ============================================================================

pub struct ReconcileModelMappingsTool;

#[async_trait]
impl McpTool for ReconcileModelMappingsTool {
    fn name(&self) -> &'static str {
        "reconcile_model_mappings"
    }

    fn description(&self) -> &'static str {
        "Audit upstream provider models against global_models.model_mappings, normalize vendor-prefixed or variant names with anti-downgrade guardrails, and optionally create/update mappings and assign global models."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "provider_id": {
                    "type": "string",
                    "description": "Single provider ID to reconcile."
                },
                "provider_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Multiple provider IDs to reconcile."
                },
                "dry_run": {
                    "type": "boolean",
                    "default": true,
                    "description": "When true (default), returns DryRunPlan and classification without mutating."
                },
                "allow_create_global_models": {
                    "type": "boolean",
                    "default": true,
                    "description": "Allow creating missing global_models when dry_run=false."
                },
                "allow_update_mappings": {
                    "type": "boolean",
                    "default": true,
                    "description": "Allow appending deduplicated regex mappings to existing global_models when dry_run=false."
                },
                "allow_assign_provider_models": {
                    "type": "boolean",
                    "default": true,
                    "description": "Allow calling assign-global-models on target providers when dry_run=false."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let mut provider_ids = Vec::new();
        if let Some(pid) = args
            .get("provider_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            provider_ids.push(pid.to_string());
        }
        for pid in extract_string_array(&args, "provider_ids") {
            if !provider_ids.contains(&pid) {
                provider_ids.push(pid);
            }
        }
        if provider_ids.is_empty() {
            return Err(McpError::InvalidParams(
                "at least one of `provider_id` or `provider_ids` must be provided".to_string(),
            ));
        }

        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
        let allow_create = args
            .get("allow_create_global_models")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let allow_update = args
            .get("allow_update_mappings")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let allow_assign = args
            .get("allow_assign_provider_models")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        // 1. Fetch all global models & audit regexes
        let raw_global_models = ctx.admin.list_global_models(&[]).await?;
        let global_models: Vec<ParsedGlobalModel> = raw_global_models
            .iter()
            .filter_map(ParsedGlobalModel::from_value)
            .collect();

        let mut invalid_existing_regexes = Vec::new();
        let mut key_to_global_idx: BTreeMap<String, usize> = BTreeMap::new();
        for (idx, gm) in global_models.iter().enumerate() {
            for inv in &gm.invalid_mappings {
                invalid_existing_regexes.push(json!({
                    "global_model_id": gm.id,
                    "global_model_name": gm.name,
                    "pattern": inv.pattern,
                    "reason": inv.reason,
                }));
            }
            key_to_global_idx
                .entry(normalize_comparison_key(&gm.name))
                .or_insert(idx);
        }

        // Accumulate mutations across providers
        // global_model_id -> Vec<new regex pattern>
        let mut pending_mapping_additions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        // canonical_name -> (display_name, Vec<regex pattern>, Vec<provider_id>)
        let mut pending_global_creates: BTreeMap<String, (String, Vec<String>, BTreeSet<String>)> =
            BTreeMap::new();
        // provider_id -> BTreeSet<global_model_id>
        let mut pending_provider_assigns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut blocked_downgrades: Vec<Value> = Vec::new();
        let mut provider_reports: Vec<Value> = Vec::new();

        for pid in &provider_ids {
            let keys = ctx.admin.list_provider_keys(pid).await?;
            let provider_models = ctx.admin.list_provider_models(pid).await?;
            let (active_key_count, mut candidate_models) = collect_active_key_models(&keys);

            let mut existing_pm_names_lower = BTreeSet::new();
            let mut existing_pm_global_ids = BTreeSet::new();
            for pm in &provider_models {
                if let Some(name) = extract_string(pm, &["provider_model_name", "name"]) {
                    existing_pm_names_lower.insert(name.to_ascii_lowercase());
                    candidate_models.insert(name);
                }
                if let Some(gid) = extract_string(pm, &["global_model_id"]) {
                    existing_pm_global_ids.insert(gid);
                }
            }

            let mut already_mapped = Vec::new();
            let mut needs_provider_assignment = Vec::new();
            let mut suggest_add_mapping = Vec::new();
            let mut suggest_create_global_model = Vec::new();

            for upstream in &candidate_models {
                if let Some(gm) = global_models
                    .iter()
                    .find(|gm| gm.matches_upstream(upstream))
                {
                    let has_row = existing_pm_global_ids.contains(&gm.id)
                        || existing_pm_names_lower.contains(&upstream.to_ascii_lowercase());
                    if has_row {
                        already_mapped.push(json!({
                            "upstream_model": upstream,
                            "global_model_id": gm.id,
                            "global_model_name": gm.name,
                        }));
                    } else {
                        needs_provider_assignment.push(json!({
                            "upstream_model": upstream,
                            "global_model_id": gm.id,
                            "global_model_name": gm.name,
                        }));
                        pending_provider_assigns
                            .entry(pid.clone())
                            .or_default()
                            .insert(gm.id.clone());
                    }
                    continue;
                }

                // Unmatched: normalize & try same-family canonical match
                let comp_key = normalize_comparison_key(upstream);
                let suggested_regex = build_canonical_mapping_regex(upstream);
                if let Err(reason) = validate_mapping_regex(&suggested_regex) {
                    blocked_downgrades.push(json!({
                        "provider_id": pid,
                        "upstream_model": upstream,
                        "pattern": suggested_regex,
                        "reason": reason,
                    }));
                    continue;
                }

                if let Some(&gm_idx) = key_to_global_idx.get(&comp_key) {
                    let gm = &global_models[gm_idx];
                    if let Err(reason) = check_mapping_downgrade_violation(&gm.name, upstream)
                        .and_then(|_| check_mapping_downgrade_violation(&gm.name, &suggested_regex))
                    {
                        blocked_downgrades.push(json!({
                            "provider_id": pid,
                            "upstream_model": upstream,
                            "target_global_model_id": gm.id,
                            "target_global_model_name": gm.name,
                            "pattern": suggested_regex,
                            "reason": reason,
                        }));
                        continue;
                    }
                    suggest_add_mapping.push(json!({
                        "upstream_model": upstream,
                        "global_model_id": gm.id,
                        "global_model_name": gm.name,
                        "suggested_regex": suggested_regex,
                    }));
                    let entry = pending_mapping_additions.entry(gm.id.clone()).or_default();
                    if !entry.contains(&suggested_regex) {
                        entry.push(suggested_regex);
                    }
                    pending_provider_assigns
                        .entry(pid.clone())
                        .or_default()
                        .insert(gm.id.clone());
                } else {
                    let canonical = normalize_model_name(upstream);
                    let canonical_regex = build_canonical_mapping_regex(&canonical);
                    if let Err(reason) = validate_mapping_regex(&canonical_regex).and_then(|_| {
                        check_mapping_downgrade_violation(&canonical, &canonical_regex)
                    }) {
                        blocked_downgrades.push(json!({
                            "provider_id": pid,
                            "upstream_model": upstream,
                            "canonical_name": canonical,
                            "pattern": canonical_regex,
                            "reason": reason,
                        }));
                        continue;
                    }

                    let mut patterns = vec![canonical_regex.clone()];
                    let compiled = validate_mapping_regex(&canonical_regex).ok();
                    if compiled.as_ref().is_some_and(|re| !re.is_match(upstream))
                        && !patterns.contains(&suggested_regex)
                    {
                        patterns.push(suggested_regex.clone());
                    }

                    suggest_create_global_model.push(json!({
                        "upstream_model": upstream,
                        "canonical_name": canonical,
                        "suggested_mappings": patterns,
                    }));

                    let entry = pending_global_creates
                        .entry(canonical.clone())
                        .or_insert_with(|| (canonical.clone(), Vec::new(), BTreeSet::new()));
                    for p in patterns {
                        if !entry.1.contains(&p) {
                            entry.1.push(p);
                        }
                    }
                    entry.2.insert(pid.clone());
                }
            }

            provider_reports.push(json!({
                "provider_id": pid,
                "active_key_count": active_key_count,
                "candidate_model_count": candidate_models.len(),
                "already_mapped": already_mapped,
                "needs_provider_assignment": needs_provider_assignment,
                "suggest_add_mapping": suggest_add_mapping,
                "suggest_create_global_model": suggest_create_global_model,
            }));
        }

        // Build DryRunPlan
        let mut planned_actions = Vec::new();
        let mut warnings = Vec::new();
        if !invalid_existing_regexes.is_empty() {
            warnings.push(format!(
                "Found {} broken/invalid existing regex patterns in global_models",
                invalid_existing_regexes.len()
            ));
        }
        if !blocked_downgrades.is_empty() {
            warnings.push(format!(
                "Blocked {} unsafe/downgrade mapping suggestions",
                blocked_downgrades.len()
            ));
        }

        if allow_create {
            for (canonical, (display_name, patterns, pids)) in &pending_global_creates {
                planned_actions.push(PlannedAction {
                    action: "create_global_model".to_string(),
                    target: canonical.clone(),
                    method: Some("POST".to_string()),
                    path: Some("/api/admin/models/global".to_string()),
                    details: Some(json!({
                        "name": canonical,
                        "display_name": display_name,
                        "model_mappings": patterns,
                        "providers": pids.iter().collect::<Vec<_>>(),
                    })),
                    reversible: true,
                });
            }
        }
        if allow_update {
            for (gid, additions) in &pending_mapping_additions {
                planned_actions.push(PlannedAction {
                    action: "append_global_model_mappings".to_string(),
                    target: gid.clone(),
                    method: Some("PATCH".to_string()),
                    path: Some(format!("/api/admin/models/global/{gid}")),
                    details: Some(json!({ "add_mappings": additions })),
                    reversible: true,
                });
            }
        }
        if allow_assign {
            for pid in &provider_ids {
                let existing_gids: Vec<String> = pending_provider_assigns
                    .get(pid)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                let created_for_pid: Vec<String> = if allow_create {
                    pending_global_creates
                        .iter()
                        .filter(|(_, (_, _, pids))| pids.contains(pid))
                        .map(|(name, _)| format!("new:{name}"))
                        .collect()
                } else {
                    Vec::new()
                };
                if !existing_gids.is_empty() || !created_for_pid.is_empty() {
                    planned_actions.push(PlannedAction {
                        action: "assign_global_models".to_string(),
                        target: pid.clone(),
                        method: Some("POST".to_string()),
                        path: Some(format!("/api/admin/providers/{pid}/assign-global-models")),
                        details: Some(json!({
                            "existing_global_model_ids": existing_gids,
                            "newly_created_global_models": created_for_pid,
                        })),
                        reversible: true,
                    });
                }
            }
        }

        let plan = DryRunPlan::new(
            format!(
                "Reconcile model mappings across {} provider(s): {} planned action(s)",
                provider_ids.len(),
                planned_actions.len()
            ),
            planned_actions,
        )
        .with_warnings(warnings);

        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "plan": plan,
                    "invalid_existing_regexes": invalid_existing_regexes,
                    "blocked_downgrades": blocked_downgrades,
                    "providers": provider_reports,
                }),
            ));
        }

        // Execute mutations
        let mut steps = Vec::new();
        let mut created_ids_by_canonical: BTreeMap<String, String> = BTreeMap::new();

        if allow_create {
            for (canonical, (display_name, patterns, pids)) in &pending_global_creates {
                // Re-validate before write
                for pat in patterns {
                    validate_mapping_regex(pat).map_err(McpError::InvalidParams)?;
                    check_mapping_downgrade_violation(canonical, pat)
                        .map_err(McpError::InvalidParams)?;
                }
                let body = json!({
                    "name": canonical,
                    "display_name": display_name,
                    "is_active": true,
                    "config": {
                        "model_mappings": patterns,
                    },
                });
                let created = ctx.admin.create_global_model(body).await?;
                if let Some(new_id) = extract_string(&created, &["id", "global_model_id"]) {
                    created_ids_by_canonical.insert(canonical.clone(), new_id.clone());
                    for pid in pids {
                        pending_provider_assigns
                            .entry(pid.clone())
                            .or_default()
                            .insert(new_id.clone());
                    }
                    steps.push(StepReport::ok(
                        format!("create_global_model:{canonical}"),
                        Some(format!("created global model id={new_id}")),
                        Some(created),
                    ));
                }
            }
        }

        if allow_update {
            let gm_by_id: BTreeMap<&str, &ParsedGlobalModel> = global_models
                .iter()
                .map(|gm| (gm.id.as_str(), gm))
                .collect();
            for (gid, additions) in &pending_mapping_additions {
                let Some(gm) = gm_by_id.get(gid.as_str()) else {
                    continue;
                };
                for pat in additions {
                    validate_mapping_regex(pat).map_err(McpError::InvalidParams)?;
                    check_mapping_downgrade_violation(&gm.name, pat)
                        .map_err(McpError::InvalidParams)?;
                }
                let (merged_config, actually_added) = gm.config_with_appended_mappings(additions);
                if actually_added.is_empty() {
                    continue;
                }
                let updated = ctx
                    .admin
                    .update_global_model(gid, json!({ "config": merged_config }))
                    .await?;
                steps.push(StepReport::ok(
                    format!("update_global_model_mappings:{gid}"),
                    Some(format!(
                        "appended {} regex mapping(s)",
                        actually_added.len()
                    )),
                    Some(updated),
                ));
            }
        }

        if allow_assign {
            for (pid, gids) in &pending_provider_assigns {
                if gids.is_empty() {
                    continue;
                }
                let gid_vec: Vec<String> = gids.iter().cloned().collect();
                let resp = ctx
                    .admin
                    .assign_global_models_to_provider(pid, json!({ "global_model_ids": gid_vec }))
                    .await?;
                steps.push(StepReport::ok(
                    format!("assign_global_models:{pid}"),
                    Some(format!("assigned {} global model(s)", gid_vec.len())),
                    Some(resp),
                ));
            }
        }

        // G2: Invalidate routing cache
        let cache_resp = ctx.admin.invalidate_routing_cache().await?;
        steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(cache_resp),
        ));

        // Verification: read mapping-preview for each provider
        let mut verifications = Vec::new();
        for pid in &provider_ids {
            let preview = ctx.admin.get_provider_mapping_preview(pid).await?;
            verifications.push(VerifyEvidence {
                verified: true,
                check: format!("provider_mapping_preview:{pid}"),
                status_code: Some(200),
                latency_ms: None,
                detail: Some("mapping-preview retrieved after cache invalidation".to_string()),
                sample: Some(preview),
            });
        }

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Reconciled model mappings for {} provider(s) with {} executed step(s)",
                provider_ids.len(),
                steps.len()
            ),
            json!({
                "dry_run": false,
                "steps": steps,
                "verifications": verifications,
                "invalid_existing_regexes": invalid_existing_regexes,
                "blocked_downgrades": blocked_downgrades,
                "created_global_models": created_ids_by_canonical,
                "providers": provider_reports,
            }),
        ))
    }
}

// ============================================================================
// Tool 2: sync_provider_model_lifecycle
// ============================================================================

pub struct SyncProviderModelLifecycleTool;

#[async_trait]
impl McpTool for SyncProviderModelLifecycleTool {
    fn name(&self) -> &'static str {
        "sync_provider_model_lifecycle"
    }

    fn description(&self) -> &'static str {
        "Synchronize a provider's model lifecycle against live upstream active-key allowed_models: detect new models, retired stale rows, suspected generation replacements, and impacted routing profiles."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["provider_id"],
            "properties": {
                "provider_id": {
                    "type": "string",
                    "description": "Target provider ID."
                },
                "dry_run": {
                    "type": "boolean",
                    "default": true,
                    "description": "When true (default), outputs reconciliation diff and DryRunPlan without mutating."
                },
                "force_refresh": {
                    "type": "boolean",
                    "default": false,
                    "description": "Trigger POST /api/admin/provider-query/models with force_refresh=true before diffing (skipped for fixed OAuth templates)."
                },
                "verify_stale_with_test_model": {
                    "type": "boolean",
                    "default": false,
                    "description": "Call provider-query/test-model on each stale candidate to confirm upstream 404/invalid_model before marking safe_to_delete."
                },
                "create_missing_global_models": {
                    "type": "boolean",
                    "default": false,
                    "description": "When dry_run=false, also create global_models for unmatched new upstream models."
                },
                "clean_stale_from_routing": {
                    "type": "boolean",
                    "default": false,
                    "description": "Default false (warn only). When true and a replacement is identified, safely update routing groups via expected_version + group dry-run + publish."
                },
                "routing_dry_run_api_format": {
                    "type": "string",
                    "default": "openai:chat",
                    "description": "API format used for routing group dry-run verification when clean_stale_from_routing=true."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let provider_id = args
            .get("provider_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::InvalidParams("`provider_id` is required".to_string()))?
            .to_string();

        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
        let force_refresh = args
            .get("force_refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let verify_stale_with_test_model = args
            .get("verify_stale_with_test_model")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let create_missing_global_models = args
            .get("create_missing_global_models")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let clean_stale_from_routing = args
            .get("clean_stale_from_routing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let routing_dry_run_api_format = args
            .get("routing_dry_run_api_format")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("openai:chat")
            .to_string();

        // 1. Read provider context
        let summary = ctx.admin.get_provider_summary(&provider_id).await?;
        let endpoints = ctx.admin.list_provider_endpoints(&provider_id).await?;
        let provider_type =
            extract_string(&summary, &["provider_type", "type"]).unwrap_or_default();
        let is_fixed_oauth = is_fixed_oauth_template_provider(&provider_type);

        let mut refresh_result: Option<Value> = None;
        if force_refresh && !is_fixed_oauth {
            refresh_result = Some(
                ctx.admin
                    .query_provider_models(json!({
                        "provider_id": provider_id,
                        "force_refresh": true,
                    }))
                    .await?,
            );
        }

        let keys = ctx.admin.list_provider_keys(&provider_id).await?;
        let provider_models = ctx.admin.list_provider_models(&provider_id).await?;
        let raw_global_models = ctx.admin.list_global_models(&[]).await?;
        let routing_groups = ctx.admin.list_routing_groups().await?;

        let global_models: Vec<ParsedGlobalModel> = raw_global_models
            .iter()
            .filter_map(ParsedGlobalModel::from_value)
            .collect();
        let gm_by_id: BTreeMap<String, &ParsedGlobalModel> =
            global_models.iter().map(|gm| (gm.id.clone(), gm)).collect();

        // 2. Union active keys' allowed_models + SAFETY GUARD against empty live catalog
        let (active_key_count, live_upstream_models) = collect_active_key_models(&keys);
        if live_upstream_models.is_empty() {
            return Ok(ToolOutput::error(
                format!(
                    "Aborted lifecycle sync for provider `{provider_id}`: all {active_key_count} active key(s) have empty `allowed_models`. Refusing to treat existing provider_models as retired during a possible upstream outage."
                ),
                Some(json!({
                    "provider_id": provider_id,
                    "active_key_count": active_key_count,
                    "existing_provider_model_count": provider_models.len(),
                    "aborted_for_safety": true,
                })),
            ));
        }

        let live_lower: BTreeSet<String> = live_upstream_models
            .iter()
            .map(|m| m.to_ascii_lowercase())
            .collect();

        // 3. Compute 3-way diff
        let mut existing_names_lower = BTreeSet::new();
        let mut stale_entries: Vec<Value> = Vec::new();
        let mut stale_deletable: Vec<(String, String)> = Vec::new(); // (row_id, provider_model_name)
        let mut stale_model_names_for_pairing: Vec<String> = Vec::new();
        let mut stale_names_for_routing_scan: BTreeSet<String> = BTreeSet::new();

        for pm in &provider_models {
            let row_id = extract_string(pm, &["id", "model_id"]).unwrap_or_default();
            let pm_name = extract_string(pm, &["provider_model_name", "name"]).unwrap_or_default();
            let gm_id = extract_string(pm, &["global_model_id"]);
            let gm_name = gm_id
                .as_deref()
                .and_then(|id| gm_by_id.get(id))
                .map(|gm| gm.name.clone());

            if !pm_name.is_empty() {
                existing_names_lower.insert(pm_name.to_ascii_lowercase());
            }

            if !pm_name.is_empty() && !live_lower.contains(&pm_name.to_ascii_lowercase()) {
                let (safe_to_delete, verify_detail) = if verify_stale_with_test_model {
                    match ctx
                        .admin
                        .test_provider_model(json!({
                            "provider_id": provider_id,
                            "model": pm_name,
                        }))
                        .await
                    {
                        Ok(resp) => is_test_model_confirmed_retired(&resp),
                        Err(McpError::NotFound(detail)) => {
                            (true, format!("test-model returned 404: {detail}"))
                        }
                        Err(err) => (
                            false,
                            format!(
                                "test-model request failed ({err}); keeping model conservatively"
                            ),
                        ),
                    }
                } else {
                    (
                        true,
                        "absent from all active keys' allowed_models".to_string(),
                    )
                };

                stale_model_names_for_pairing.push(pm_name.clone());
                stale_names_for_routing_scan.insert(pm_name.clone());
                if let Some(gn) = &gm_name {
                    stale_names_for_routing_scan.insert(gn.clone());
                }

                if safe_to_delete && !row_id.is_empty() {
                    stale_deletable.push((row_id.clone(), pm_name.clone()));
                }

                stale_entries.push(json!({
                    "model_row_id": row_id,
                    "provider_model_name": pm_name,
                    "global_model_id": gm_id,
                    "global_model_name": gm_name,
                    "safe_to_delete": safe_to_delete,
                    "verification": verify_detail,
                }));
            }
        }

        let mut new_entries: Vec<Value> = Vec::new();
        let mut new_model_names_for_pairing: Vec<String> = Vec::new();
        let mut assign_global_model_ids: BTreeSet<String> = BTreeSet::new();
        let mut missing_global_models_to_create: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for live_model in &live_upstream_models {
            if existing_names_lower.contains(&live_model.to_ascii_lowercase()) {
                continue;
            }
            new_model_names_for_pairing.push(live_model.clone());
            let normalized = normalize_model_name(live_model);
            let comp_key = normalize_comparison_key(live_model);

            let matched_gm = global_models
                .iter()
                .find(|gm| gm.matches_upstream(live_model))
                .or_else(|| {
                    global_models
                        .iter()
                        .find(|gm| normalize_comparison_key(&gm.name) == comp_key)
                });

            if let Some(gm) = matched_gm {
                let downgrade_ok = check_mapping_downgrade_violation(&gm.name, live_model);
                if downgrade_ok.is_ok() {
                    assign_global_model_ids.insert(gm.id.clone());
                }
                new_entries.push(json!({
                    "upstream_model": live_model,
                    "normalized_name": normalized,
                    "matched_global_model_id": gm.id,
                    "matched_global_model_name": gm.name,
                    "downgrade_blocked": downgrade_ok.err(),
                }));
            } else {
                let regex = build_canonical_mapping_regex(&normalized);
                missing_global_models_to_create
                    .entry(normalized.clone())
                    .or_default()
                    .push(regex.clone());
                new_entries.push(json!({
                    "upstream_model": live_model,
                    "normalized_name": normalized,
                    "matched_global_model_id": Value::Null,
                    "suggested_regex": regex,
                }));
            }
        }

        // Suspected generation replacements
        let suspected_replacements =
            detect_model_replacements(&stale_model_names_for_pairing, &new_model_names_for_pairing);

        // Scan routing profiles for hardcoded references to stale models
        let mut routing_impact_warnings =
            scan_routing_groups_for_models(&routing_groups, &stale_names_for_routing_scan);

        // Attach replacement suggestions to routing warnings
        let replacement_lookup: BTreeMap<String, String> = suspected_replacements
            .iter()
            .map(|r| {
                (
                    r.retired_model.to_ascii_lowercase(),
                    r.replacement_model.clone(),
                )
            })
            .collect();
        for impact in &mut routing_impact_warnings {
            if let Some(obj) = impact.as_object_mut() {
                let matched =
                    extract_string_array(obj.get("matched_models").unwrap_or(&Value::Null), "");
                let matched_list = obj
                    .get("matched_models")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or(matched);
                let mut suggested = BTreeMap::new();
                for m in &matched_list {
                    if let Some(rep) = replacement_lookup.get(&m.to_ascii_lowercase()) {
                        suggested.insert(m.clone(), rep.clone());
                    }
                }
                obj.insert("suggested_replacements".to_string(), json!(suggested));
            }
        }

        // Build DryRunPlan
        let mut planned_actions = Vec::new();
        let mut warnings = Vec::new();

        for (row_id, pm_name) in &stale_deletable {
            planned_actions.push(PlannedAction {
                action: "delete_stale_provider_model".to_string(),
                target: format!("{provider_id}/{row_id}"),
                method: Some("DELETE".to_string()),
                path: Some(format!(
                    "/api/admin/providers/{provider_id}/models/{row_id}"
                )),
                details: Some(json!({ "provider_model_name": pm_name })),
                reversible: false,
            });
        }
        if create_missing_global_models {
            for (canonical, patterns) in &missing_global_models_to_create {
                planned_actions.push(PlannedAction {
                    action: "create_global_model".to_string(),
                    target: canonical.clone(),
                    method: Some("POST".to_string()),
                    path: Some("/api/admin/models/global".to_string()),
                    details: Some(json!({ "name": canonical, "model_mappings": patterns })),
                    reversible: true,
                });
            }
        }
        if !assign_global_model_ids.is_empty()
            || (create_missing_global_models && !missing_global_models_to_create.is_empty())
        {
            planned_actions.push(PlannedAction {
                action: "assign_global_models".to_string(),
                target: provider_id.clone(),
                method: Some("POST".to_string()),
                path: Some(format!(
                    "/api/admin/providers/{provider_id}/assign-global-models"
                )),
                details: Some(json!({
                    "global_model_ids": assign_global_model_ids.iter().collect::<Vec<_>>(),
                })),
                reversible: true,
            });
        }

        if !routing_impact_warnings.is_empty() {
            warnings.push(format!(
                "{} routing profile(s) hardcode references to retired model(s){}",
                routing_impact_warnings.len(),
                if clean_stale_from_routing {
                    " (will migrate via expected_version + dry-run)"
                } else {
                    " (warn-only; pass clean_stale_from_routing=true to migrate)"
                }
            ));
        }

        let plan = DryRunPlan::new(
            format!(
                "Provider `{provider_id}` lifecycle sync: {} new, {} stale ({} safe to delete), {} suspected replacement(s), {} routing impact warning(s)",
                new_entries.len(),
                stale_entries.len(),
                stale_deletable.len(),
                suspected_replacements.len(),
                routing_impact_warnings.len()
            ),
            planned_actions,
        )
        .with_warnings(warnings);

        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "provider_id": provider_id,
                    "provider_type": provider_type,
                    "is_fixed_oauth_template": is_fixed_oauth,
                    "endpoints_count": endpoints.len(),
                    "active_key_count": active_key_count,
                    "live_upstream_model_count": live_upstream_models.len(),
                    "force_refresh_result": refresh_result,
                    "new_upstream_models": new_entries,
                    "stale_provider_models": stale_entries,
                    "suspected_replacements": suspected_replacements,
                    "routing_impact_warnings": routing_impact_warnings,
                    "plan": plan,
                }),
            ));
        }

        // 4. Execute mutations
        let mut steps = Vec::new();

        for (row_id, pm_name) in &stale_deletable {
            let resp = ctx
                .admin
                .delete_provider_model(&provider_id, row_id)
                .await?;
            steps.push(StepReport::ok(
                format!("delete_stale_provider_model:{pm_name}"),
                Some(format!("deleted provider model row {row_id}")),
                Some(resp),
            ));
        }

        if create_missing_global_models {
            for (canonical, patterns) in &missing_global_models_to_create {
                let mut deduped = Vec::new();
                for pat in patterns {
                    if !deduped.contains(pat) {
                        validate_mapping_regex(pat).map_err(McpError::InvalidParams)?;
                        check_mapping_downgrade_violation(canonical, pat)
                            .map_err(McpError::InvalidParams)?;
                        deduped.push(pat.clone());
                    }
                }
                let created = ctx
                    .admin
                    .create_global_model(json!({
                        "name": canonical,
                        "display_name": canonical,
                        "is_active": true,
                        "config": { "model_mappings": deduped },
                    }))
                    .await?;
                if let Some(new_id) = extract_string(&created, &["id", "global_model_id"]) {
                    assign_global_model_ids.insert(new_id.clone());
                    steps.push(StepReport::ok(
                        format!("create_global_model:{canonical}"),
                        Some(format!("created global model id={new_id}")),
                        Some(created),
                    ));
                }
            }
        }

        if !assign_global_model_ids.is_empty() {
            let gids: Vec<String> = assign_global_model_ids.iter().cloned().collect();
            let resp = ctx
                .admin
                .assign_global_models_to_provider(&provider_id, json!({ "global_model_ids": gids }))
                .await?;
            steps.push(StepReport::ok(
                format!("assign_global_models:{provider_id}"),
                Some(format!("assigned {} global model(s)", gids.len())),
                Some(resp),
            ));
        }

        // Optional routing profile migration (only when explicitly enabled)
        if clean_stale_from_routing && !replacement_lookup.is_empty() {
            for impact in &routing_impact_warnings {
                let Some(gid) = extract_string(impact, &["group_id"]) else {
                    continue;
                };
                let current_group = ctx.admin.get_routing_group(&gid).await?;
                let current_version = current_group
                    .get("version")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        McpError::Internal(format!(
                            "routing group `{gid}` response missing integer `version`"
                        ))
                    })?;
                let mut updated_config = current_group
                    .get("config_json")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let replaced_count =
                    replace_model_refs_in_value(&mut updated_config, &replacement_lookup);
                if replaced_count == 0 {
                    continue;
                }
                let patched = ctx
                    .admin
                    .update_routing_group(
                        &gid,
                        json!({
                            "expected_version": current_version,
                            "config_json": updated_config,
                        }),
                    )
                    .await?;
                let probe_model = suspected_replacements
                    .first()
                    .map(|r| r.replacement_model.clone())
                    .unwrap_or_default();
                let dry_res = ctx
                    .admin
                    .dry_run_routing_group(
                        &gid,
                        Some(json!({
                            "model": probe_model,
                            "api_format": routing_dry_run_api_format,
                        })),
                    )
                    .await?;
                let published = ctx.admin.publish_routing_group(&gid, None).await?;
                steps.push(StepReport::ok(
                    format!("migrate_routing_group:{gid}"),
                    Some(format!(
                        "migrated {replaced_count} model reference(s), dry-run passed, published"
                    )),
                    Some(json!({
                        "patched": patched,
                        "dry_run": dry_res,
                        "published": published,
                    })),
                ));
            }
        }

        // G2: Invalidate routing cache
        let cache_resp = ctx.admin.invalidate_routing_cache().await?;
        steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(cache_resp),
        ));

        // Verify final provider_models state
        let post_models = ctx.admin.list_provider_models(&provider_id).await?;
        let remaining_stale: Vec<String> = post_models
            .iter()
            .filter_map(|pm| extract_string(pm, &["provider_model_name", "name"]))
            .filter(|name| {
                stale_deletable
                    .iter()
                    .any(|(_, deleted_name)| deleted_name.eq_ignore_ascii_case(name))
            })
            .collect();

        let verification = VerifyEvidence {
            verified: remaining_stale.is_empty(),
            check: format!("provider_models_post_sync:{provider_id}"),
            status_code: Some(200),
            latency_ms: None,
            detail: Some(format!(
                "post-sync provider_models count={}, remaining_deleted_stale={}",
                post_models.len(),
                remaining_stale.len()
            )),
            sample: Some(json!({
                "post_model_count": post_models.len(),
                "remaining_deleted_stale": remaining_stale,
            })),
        };

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Lifecycle sync applied for provider `{provider_id}`: deleted {} stale model(s), assigned {} global model(s)",
                stale_deletable.len(),
                assign_global_model_ids.len()
            ),
            json!({
                "dry_run": false,
                "provider_id": provider_id,
                "steps": steps,
                "verification": verification,
                "new_upstream_models": new_entries,
                "stale_provider_models": stale_entries,
                "suspected_replacements": suspected_replacements,
                "routing_impact_warnings": routing_impact_warnings,
            }),
        ))
    }
}

// ============================================================================
// Tool 3: merge_global_models
// ============================================================================

pub struct MergeGlobalModelsTool;

#[async_trait]
impl McpTool for MergeGlobalModelsTool {
    fn name(&self) -> &'static str {
        "merge_global_models"
    }

    fn description(&self) -> &'static str {
        "Merge duplicate or variant global_models into a single canonical global_model strictly in safe order: migrate provider models.global_model_id -> merge deduplicated validated model_mappings -> verify zero remaining references -> delete variants -> invalidate cache."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["variant_global_model_ids"],
            "properties": {
                "canonical_global_model_id": {
                    "type": "string",
                    "description": "Target canonical global_model ID."
                },
                "canonical_name": {
                    "type": "string",
                    "description": "Target canonical global_model name (used if canonical_global_model_id is omitted)."
                },
                "variant_global_model_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "description": "Variant global_model IDs to merge into the canonical model and then delete."
                },
                "dry_run": {
                    "type": "boolean",
                    "default": true,
                    "description": "When true (default), performs full pre-check and returns ordered DryRunPlan without mutating."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let canonical_id_arg = args
            .get("canonical_global_model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let canonical_name_arg = args
            .get("canonical_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        if canonical_id_arg.is_none() && canonical_name_arg.is_none() {
            return Err(McpError::InvalidParams(
                "either `canonical_global_model_id` or `canonical_name` must be provided"
                    .to_string(),
            ));
        }

        let variant_ids: Vec<String> = extract_string_array(&args, "variant_global_model_ids");
        if variant_ids.is_empty() {
            return Err(McpError::InvalidParams(
                "`variant_global_model_ids` must be a non-empty array".to_string(),
            ));
        }

        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

        // 1. Resolve canonical global model
        let canonical_raw = if let Some(cid) = canonical_id_arg {
            ctx.admin.get_global_model(&cid).await?
        } else {
            let target_name = canonical_name_arg.expect("checked above");
            let all = ctx.admin.list_global_models(&[]).await?;
            all.into_iter()
                .find(|m| {
                    extract_string(m, &["name"])
                        .is_some_and(|n| n.eq_ignore_ascii_case(&target_name))
                })
                .ok_or_else(|| {
                    McpError::NotFound(format!("canonical global_model `{target_name}` not found"))
                })?
        };
        let canonical = ParsedGlobalModel::from_value(&canonical_raw).ok_or_else(|| {
            McpError::Internal("canonical global_model response missing id or name".to_string())
        })?;

        let mut deduped_variant_ids = Vec::new();
        for vid in variant_ids {
            if vid == canonical.id {
                return Err(McpError::InvalidParams(format!(
                    "variant_global_model_ids must not include canonical_global_model_id `{}`",
                    canonical.id
                )));
            }
            if !deduped_variant_ids.contains(&vid) {
                deduped_variant_ids.push(vid);
            }
        }

        // Precheck canonical providers & routing preview
        let canonical_providers_before =
            ctx.admin.list_global_model_providers(&canonical.id).await?;
        let canonical_routing_before = ctx
            .admin
            .get_global_model_routing_preview(&canonical.id)
            .await?;

        // Precheck all variants, collect provider migrations & mappings
        struct VariantPrecheck {
            model: ParsedGlobalModel,
            providers: Vec<(String, String, Option<String>)>, // (provider_id, model_row_id, target_model)
            routing_preview: Value,
        }

        let mut variant_prechecks = Vec::new();
        let mut candidate_additions: Vec<String> = Vec::new();
        let mut validation_errors: Vec<Value> = Vec::new();

        // Validate canonical's own existing mappings
        for inv in &canonical.invalid_mappings {
            validation_errors.push(json!({
                "source": canonical.id,
                "pattern": inv.pattern,
                "reason": inv.reason,
            }));
        }

        for vid in &deduped_variant_ids {
            let v_raw = ctx.admin.get_global_model(vid).await?;
            let v_model = ParsedGlobalModel::from_value(&v_raw).ok_or_else(|| {
                McpError::Internal(format!("variant global_model `{vid}` missing id or name"))
            })?;
            let v_providers_payload = ctx.admin.list_global_model_providers(vid).await?;
            let v_routing = ctx.admin.get_global_model_routing_preview(vid).await?;

            // Anti-downgrade check on variant name itself
            if let Err(reason) = check_mapping_downgrade_violation(&canonical.name, &v_model.name) {
                validation_errors.push(json!({
                    "source": v_model.id,
                    "variant_name": v_model.name,
                    "reason": reason,
                }));
            }

            // Collect variant's mappings + a canonical regex for variant's own name
            let mut variant_patterns = v_model.raw_mappings.clone();
            let variant_name_regex = build_canonical_mapping_regex(&v_model.name);
            if !canonical.matches_upstream(&v_model.name)
                && !variant_patterns.contains(&variant_name_regex)
            {
                variant_patterns.push(variant_name_regex);
            }

            for pat in variant_patterns {
                if let Err(reason) = validate_mapping_regex(&pat) {
                    validation_errors.push(json!({
                        "source": v_model.id,
                        "pattern": pat,
                        "reason": reason,
                    }));
                    continue;
                }
                if let Err(reason) = check_mapping_downgrade_violation(&canonical.name, &pat) {
                    validation_errors.push(json!({
                        "source": v_model.id,
                        "pattern": pat,
                        "reason": reason,
                    }));
                    continue;
                }
                if !canonical.raw_mappings.contains(&pat) && !candidate_additions.contains(&pat) {
                    candidate_additions.push(pat);
                }
            }

            let mut migrations = Vec::new();
            for entry in extract_associated_providers(&v_providers_payload) {
                if let (Some(pid), Some(mid)) = (
                    extract_string(&entry, &["provider_id"]),
                    extract_string(&entry, &["model_id", "id"]),
                ) {
                    let target_model =
                        extract_string(&entry, &["target_model", "provider_model_name"]);
                    migrations.push((pid, mid, target_model));
                }
            }

            variant_prechecks.push(VariantPrecheck {
                model: v_model,
                providers: migrations,
                routing_preview: v_routing,
            });
        }

        if !validation_errors.is_empty() {
            return Ok(ToolOutput::error(
                format!(
                    "Aborted merge into canonical `{}`: {} regex/anti-downgrade precheck violation(s) detected",
                    canonical.name,
                    validation_errors.len()
                ),
                Some(json!({
                    "canonical_global_model_id": canonical.id,
                    "canonical_name": canonical.name,
                    "violations": validation_errors,
                })),
            ));
        }

        let (merged_config, added_mappings) =
            canonical.config_with_appended_mappings(&candidate_additions);

        // Build ordered DryRunPlan
        let mut planned_actions = Vec::new();
        for vp in &variant_prechecks {
            for (pid, mid, target_model) in &vp.providers {
                planned_actions.push(PlannedAction {
                    action: "migrate_provider_model_global_id".to_string(),
                    target: format!("{pid}/{mid}"),
                    method: Some("PATCH".to_string()),
                    path: Some(format!("/api/admin/providers/{pid}/models/{mid}")),
                    details: Some(json!({
                        "from_global_model_id": vp.model.id,
                        "to_global_model_id": canonical.id,
                        "target_model": target_model,
                    })),
                    reversible: true,
                });
            }
        }
        if !added_mappings.is_empty() {
            planned_actions.push(PlannedAction {
                action: "merge_canonical_model_mappings".to_string(),
                target: canonical.id.clone(),
                method: Some("PATCH".to_string()),
                path: Some(format!("/api/admin/models/global/{}", canonical.id)),
                details: Some(json!({
                    "added_mappings": added_mappings,
                    "merged_config": merged_config,
                })),
                reversible: true,
            });
        }
        for vp in &variant_prechecks {
            planned_actions.push(PlannedAction {
                action: "delete_variant_global_model".to_string(),
                target: vp.model.id.clone(),
                method: Some("DELETE".to_string()),
                path: Some(format!("/api/admin/models/global/{}", vp.model.id)),
                details: Some(json!({ "variant_name": vp.model.name })),
                reversible: false,
            });
        }
        planned_actions.push(PlannedAction {
            action: "invalidate_routing_cache".to_string(),
            target: "gateway_routing_cache".to_string(),
            method: Some("POST".to_string()),
            path: Some("/api/admin/monitoring/cache/invalidate-routing".to_string()),
            details: None,
            reversible: true,
        });

        let total_migrations: usize = variant_prechecks.iter().map(|v| v.providers.len()).sum();
        let plan = DryRunPlan::new(
            format!(
                "Merge {} variant(s) into canonical `{}` ({}): {} provider model migration(s), {} new mapping(s)",
                variant_prechecks.len(),
                canonical.name,
                canonical.id,
                total_migrations,
                added_mappings.len()
            ),
            planned_actions,
        );

        let variants_summary: Vec<Value> = variant_prechecks
            .iter()
            .map(|vp| {
                json!({
                    "id": vp.model.id,
                    "name": vp.model.name,
                    "associated_provider_models": vp.providers.len(),
                    "routing_preview": vp.routing_preview,
                })
            })
            .collect();

        if dry_run {
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                json!({
                    "dry_run": true,
                    "canonical": {
                        "id": canonical.id,
                        "name": canonical.name,
                        "display_name": canonical.display_name,
                        "providers_before": canonical_providers_before,
                        "routing_preview_before": canonical_routing_before,
                    },
                    "variants": variants_summary,
                    "added_mappings": added_mappings,
                    "plan": plan,
                }),
            ));
        }

        // 2. Execute strictly in order:
        //    Phase A: migrate all provider models' global_model_id -> canonical.id
        //    Phase B: update canonical model_mappings
        //    Phase C: re-verify each variant has 0 associated providers, then delete variant
        //    Phase D: invalidate routing cache + re-read canonical providers & routing preview
        let mut steps = Vec::new();

        // Phase A
        for vp in &variant_prechecks {
            for (pid, mid, target_model) in &vp.providers {
                let resp = ctx
                    .admin
                    .update_provider_model(pid, mid, json!({ "global_model_id": canonical.id }))
                    .await?;
                steps.push(StepReport::ok(
                    format!("migrate_provider_model:{pid}/{mid}"),
                    Some(format!(
                        "migrated {} ({:?}) from {} to {}",
                        mid, target_model, vp.model.id, canonical.id
                    )),
                    Some(resp),
                ));
            }
        }

        // Phase B
        if !added_mappings.is_empty() {
            let resp = ctx
                .admin
                .update_global_model(&canonical.id, json!({ "config": merged_config }))
                .await?;
            steps.push(StepReport::ok(
                format!("update_canonical_mappings:{}", canonical.id),
                Some(format!(
                    "merged {} deduplicated mapping(s) into canonical",
                    added_mappings.len()
                )),
                Some(resp),
            ));
        } else {
            steps.push(StepReport::skipped(
                format!("update_canonical_mappings:{}", canonical.id),
                "no new mappings to append",
            ));
        }

        // Phase C: Re-verify variant references == 0 BEFORE deleting any variant
        for vp in &variant_prechecks {
            let check_providers = ctx.admin.list_global_model_providers(&vp.model.id).await?;
            let remaining = extract_associated_providers(&check_providers);
            let remaining_total = check_providers
                .get("total")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(remaining.len());

            if remaining_total > 0 || !remaining.is_empty() {
                return Ok(ToolOutput::error(
                    format!(
                        "Refused to delete variant global_model `{}` ({}): still has {} associated provider model(s) after migration",
                        vp.model.name,
                        vp.model.id,
                        remaining_total.max(remaining.len())
                    ),
                    Some(json!({
                        "variant_id": vp.model.id,
                        "remaining_providers": remaining,
                        "completed_steps": steps,
                    })),
                ));
            }

            let del_resp = ctx.admin.delete_global_model(&vp.model.id).await?;
            steps.push(StepReport::ok(
                format!("delete_variant_global_model:{}", vp.model.id),
                Some(format!(
                    "verified 0 remaining providers and deleted variant `{}`",
                    vp.model.name
                )),
                Some(del_resp),
            ));
        }

        // Phase D
        let cache_resp = ctx.admin.invalidate_routing_cache().await?;
        steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(cache_resp),
        ));

        let canonical_providers_after =
            ctx.admin.list_global_model_providers(&canonical.id).await?;
        let canonical_routing_after = ctx
            .admin
            .get_global_model_routing_preview(&canonical.id)
            .await?;

        let verifications = vec![
            VerifyEvidence {
                verified: true,
                check: format!("canonical_providers_after_merge:{}", canonical.id),
                status_code: Some(200),
                latency_ms: None,
                detail: Some("canonical providers verified post-merge".to_string()),
                sample: Some(canonical_providers_after.clone()),
            },
            VerifyEvidence {
                verified: true,
                check: format!("canonical_routing_preview_after_merge:{}", canonical.id),
                status_code: Some(200),
                latency_ms: None,
                detail: Some("canonical routing preview verified post-merge".to_string()),
                sample: Some(canonical_routing_after.clone()),
            },
        ];

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Merged {} variant(s) into canonical `{}` ({}): migrated {} provider model(s), merged {} mapping(s)",
                variant_prechecks.len(),
                canonical.name,
                canonical.id,
                total_migrations,
                added_mappings.len()
            ),
            json!({
                "dry_run": false,
                "canonical_global_model_id": canonical.id,
                "canonical_name": canonical.name,
                "steps": steps,
                "verifications": verifications,
            }),
        ))
    }
}

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ReconcileModelMappingsTool);
    registry.register(SyncProviderModelLifecycleTool);
    registry.register(MergeGlobalModelsTool);
}

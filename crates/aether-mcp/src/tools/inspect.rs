use crate::domain::triage::{classify_probe_outcome, KeyHealthVerdict};
use crate::error::McpError;
use crate::protocol::{SERVER_NAME, SERVER_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
use crate::redact::{mask_secret, redact_json_secrets};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{ToolOutput, VerifyEvidence};
use async_trait::async_trait;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use uuid::Uuid;

const PATH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub struct ServerInfoTool;

#[async_trait]
impl McpTool for ServerInfoTool {
    fn name(&self) -> &'static str {
        "server_info"
    }

    fn description(&self) -> &'static str {
        "Return Aether gateway version, MCP server capabilities, and operational runtime info."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, McpError> {
        let aether_version = ctx.admin.get_system_version().await?;
        let payload = json!({
            "mcp_server": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION,
                "protocol_versions": SUPPORTED_PROTOCOL_VERSIONS,
                "registered_tools_count": ctx.registered_tools_count,
            },
            "runtime": {
                "backup_dir": ctx.backup_dir.as_ref().map(|p| p.display().to_string()),
                "upstream_proxy_configured": ctx.default_upstream_proxy.is_some(),
            },
            "aether": aether_version,
        });
        Ok(ToolOutput::ok(payload))
    }
}

pub struct InspectProviderTool;

#[async_trait]
impl McpTool for InspectProviderTool {
    fn name(&self) -> &'static str {
        "inspect_provider"
    }

    fn description(&self) -> &'static str {
        "Inspect a single provider in full (summary, endpoints, paginated keys, models, pool status) or list/filter providers across the gateway."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "provider_id": {
                    "type": "string",
                    "description": "Exact provider ID for deep panoramic inspection."
                },
                "search": {
                    "type": "string",
                    "description": "Case-insensitive substring filter on provider name, ID, base_url, or description."
                },
                "status": {
                    "type": "string",
                    "enum": ["all", "active", "disabled"],
                    "description": "Filter providers by active status in list mode (default: all)."
                },
                "api_format": {
                    "type": "string",
                    "description": "Filter providers supporting this api_format (e.g. openai:chat, anthropic:messages)."
                },
                "model_id": {
                    "type": "string",
                    "description": "Filter providers serving this model_id or global_model_id."
                },
                "max_keys": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2000,
                    "description": "Maximum number of redacted key records returned in single-provider view (default: 200; stats always cover all paginated keys)."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let provider_id = opt_str(&args, "provider_id");
        if let Some(pid) = provider_id {
            let max_keys = args
                .get("max_keys")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 2000))
                .unwrap_or(200);
            return inspect_single_provider(ctx, &pid, max_keys).await;
        }

        let search = opt_str(&args, "search").map(|s| s.to_ascii_lowercase());
        let status = opt_str(&args, "status")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "all".to_string());
        if !matches!(status.as_str(), "all" | "active" | "disabled") {
            return Err(McpError::InvalidParams(format!(
                "invalid status `{status}`; expected one of all, active, disabled"
            )));
        }
        let api_format = opt_str(&args, "api_format").map(|s| s.to_ascii_lowercase());
        let model_id = opt_str(&args, "model_id").map(|s| s.to_ascii_lowercase());

        let providers = ctx.admin.list_providers_summary().await?;
        let total_providers = providers.len();
        let active_total = providers.iter().filter(|p| is_truthy_active(p)).count();

        let mut matched = Vec::new();
        for provider in providers {
            let is_active = is_truthy_active(&provider);
            if status == "active" && !is_active {
                continue;
            }
            if status == "disabled" && is_active {
                continue;
            }
            if let Some(q) = &search {
                if !provider_matches_search(&provider, q) {
                    continue;
                }
            }
            if let Some(fmt) = &api_format {
                if !provider_supports_format(&provider, fmt) {
                    continue;
                }
            }
            if let Some(mid) = &model_id {
                let mut has_model = provider_summary_has_model(&provider, mid);
                if !has_model {
                    if let Some(pid) = extract_id(&provider) {
                        if let Ok(models) = ctx.admin.list_provider_models(&pid).await {
                            has_model = models.iter().any(|m| model_entry_matches(m, mid));
                        }
                    }
                }
                if !has_model {
                    continue;
                }
            }
            matched.push(redact_json_secrets(&provider));
        }

        let payload = json!({
            "mode": "list",
            "filters": {
                "search": search,
                "status": status,
                "api_format": api_format,
                "model_id": model_id,
            },
            "counts": {
                "total_providers": total_providers,
                "active_providers": active_total,
                "disabled_providers": total_providers.saturating_sub(active_total),
                "matched_providers": matched.len(),
            },
            "providers": matched,
        });
        Ok(ToolOutput::ok_with_summary(
            format!(
                "Listed {}/{} providers (status={})",
                payload["counts"]["matched_providers"], total_providers, status
            ),
            payload,
        ))
    }
}

async fn inspect_single_provider(
    ctx: &ToolContext,
    provider_id: &str,
    max_keys: usize,
) -> Result<ToolOutput, McpError> {
    let summary = ctx.admin.get_provider_summary(provider_id).await?;
    let endpoints = ctx.admin.list_provider_endpoints(provider_id).await?;
    let keys = ctx.admin.list_provider_keys(provider_id).await?;
    let models = ctx.admin.list_provider_models(provider_id).await?;

    let mut warnings = Vec::new();
    let pool_status = match ctx.admin.get_provider_pool_status(provider_id).await {
        Ok(val) => Some(redact_json_secrets(&val)),
        Err(err) => {
            warnings.push(format!("pool-status unavailable: {err}"));
            None
        }
    };

    // Aggregate key health / state stats across ALL paginated keys.
    let mut active_keys = 0usize;
    let mut disabled_keys = 0usize;
    let mut cooldown_keys = 0usize;
    let mut circuit_breaker_open_keys = 0usize;
    let mut error_keys = 0usize;
    let mut by_auth_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut error_code_counts: BTreeMap<String, usize> = BTreeMap::new();

    for key in &keys {
        if is_truthy_active(key) {
            active_keys += 1;
        } else {
            disabled_keys += 1;
        }
        if is_key_in_cooldown(key) {
            cooldown_keys += 1;
        }
        if key
            .get("circuit_breaker_open")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            circuit_breaker_open_keys += 1;
        }
        let failures = key
            .get("consecutive_failures")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let has_last_err = key
            .get("last_error")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if failures > 0 || has_last_err {
            error_keys += 1;
        }
        if let Some(code) = key.get("last_status_code").and_then(Value::as_u64) {
            *error_code_counts.entry(code.to_string()).or_insert(0) += 1;
        }
        let auth = key
            .get("auth_type")
            .and_then(Value::as_str)
            .unwrap_or("api_key")
            .to_string();
        *by_auth_type.entry(auth).or_insert(0) += 1;
    }

    // Model coverage stats
    let total_models = models.len();
    let mut active_models = 0usize;
    let mut with_global_model = 0usize;
    let mut with_endpoint_bindings = 0usize;
    let mut unmapped_models_sample = Vec::new();

    for m in &models {
        if m.get("is_active").and_then(Value::as_bool).unwrap_or(true) {
            active_models += 1;
        }
        let has_global = m
            .get("global_model_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_global {
            with_global_model += 1;
        } else if unmapped_models_sample.len() < 20 {
            if let Some(mid) = m
                .get("model_id")
                .or_else(|| m.get("name"))
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
            {
                unmapped_models_sample.push(mid.to_string());
            }
        }
        let has_bindings = m
            .get("endpoint_bindings")
            .or_else(|| m.get("model_endpoint_bindings"))
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        if has_bindings {
            with_endpoint_bindings += 1;
        }
    }

    let global_model_coverage_pct = ratio_pct(with_global_model, total_models);
    let endpoint_binding_coverage_pct = ratio_pct(with_endpoint_bindings, total_models);

    let keys_truncated = keys.len() > max_keys;
    let redacted_keys: Vec<Value> = keys
        .iter()
        .take(max_keys)
        .map(redact_json_secrets)
        .collect();
    let redacted_endpoints: Vec<Value> = endpoints.iter().map(redact_json_secrets).collect();
    let redacted_models: Vec<Value> = models.iter().map(redact_json_secrets).collect();

    let payload = redact_json_secrets(&json!({
        "mode": "single",
        "provider_id": provider_id,
        "provider": summary,
        "endpoints": redacted_endpoints,
        "key_stats": {
            "total": keys.len(),
            "active": active_keys,
            "disabled": disabled_keys,
            "cooldown": cooldown_keys,
            "circuit_breaker_open": circuit_breaker_open_keys,
            "with_errors": error_keys,
            "by_auth_type": by_auth_type,
            "last_status_code_distribution": error_code_counts,
        },
        "keys": redacted_keys,
        "keys_truncated": keys_truncated,
        "model_stats": {
            "total": total_models,
            "active": active_models,
            "with_global_model_id": with_global_model,
            "global_model_coverage_pct": global_model_coverage_pct,
            "with_endpoint_bindings": with_endpoint_bindings,
            "endpoint_binding_coverage_pct": endpoint_binding_coverage_pct,
            "unmapped_models_sample": unmapped_models_sample,
        },
        "models": redacted_models,
        "pool_status": pool_status,
        "warnings": warnings,
    }));

    Ok(ToolOutput::ok_with_summary(
        format!(
            "Provider {provider_id}: {} endpoints, {}/{} active keys, {}/{} models mapped to global_model_id",
            endpoints.len(),
            active_keys,
            keys.len(),
            with_global_model,
            total_models
        ),
        payload,
    ))
}

pub struct DiagnoseSchedulingTool;

#[async_trait]
impl McpTool for DiagnoseSchedulingTool {
    fn name(&self) -> &'static str {
        "diagnose_scheduling"
    }

    fn description(&self) -> &'static str {
        "Run G1 scheduling audit and synthesize structured root-cause findings with optional model/global_model routing preview and recent usage correlation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "model": {
                    "type": "string",
                    "description": "Optional model name filter."
                },
                "global_model_id": {
                    "type": "string",
                    "description": "Optional global model ID for routing preview correlation."
                },
                "api_format": {
                    "type": "string",
                    "description": "Optional API format filter (e.g. openai:responses, anthropic:messages)."
                },
                "hours": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 168,
                    "description": "Lookback window in hours (default: 24)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 5000,
                    "description": "Maximum candidate records sampled by G1 audit (default: 500)."
                },
                "usage_limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Recent usage records to fetch when model/global_model_id is specified (default: 50)."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let model = opt_str(&args, "model");
        let global_model_id = opt_str(&args, "global_model_id");
        let api_format = opt_str(&args, "api_format");
        let hours = args.get("hours").and_then(Value::as_u64);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let usage_limit = args
            .get("usage_limit")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, 200))
            .unwrap_or(50);

        let audit_model_filter = model.as_deref().or(global_model_id.as_deref());
        let audit = ctx
            .admin
            .get_scheduling_audit(audit_model_filter, api_format.as_deref(), hours, limit)
            .await?;

        let mut warnings = Vec::new();
        let mut routing_groups: Option<Value> = None;
        let mut routing_preview: Option<Value> = None;
        let mut recent_usage: Option<Value> = None;

        if model.is_some() || global_model_id.is_some() {
            match ctx.admin.list_routing_groups().await {
                Ok(groups) => routing_groups = Some(Value::Array(groups)),
                Err(err) => warnings.push(format!("routing_groups unavailable: {err}")),
            }

            if let Some(target_gid) = global_model_id.as_deref().or(model.as_deref()) {
                match ctx.admin.get_global_model_routing_preview(target_gid).await {
                    Ok(preview) => routing_preview = Some(preview),
                    Err(err) => warnings.push(format!(
                        "global_model.routing_preview({target_gid}) unavailable: {err}"
                    )),
                }
            }

            let mut usage_query = vec![("limit", usage_limit.to_string())];
            if let Some(m) = audit_model_filter {
                usage_query.push(("model", m.to_string()));
            }
            match ctx.admin.list_usage_records(&usage_query).await {
                Ok(records) => recent_usage = Some(records),
                Err(err) => warnings.push(format!("usage/records unavailable: {err}")),
            }
        }

        let findings = analyze_scheduling_audit(&audit, routing_preview.as_ref());

        let payload = redact_json_secrets(&json!({
            "filters": {
                "model": model,
                "global_model_id": global_model_id,
                "api_format": api_format,
                "hours": hours.unwrap_or(24),
                "limit": limit.unwrap_or(500),
            },
            "audit": audit,
            "findings_count": findings.len(),
            "findings": findings,
            "routing_groups": routing_groups,
            "routing_preview": routing_preview,
            "recent_usage": recent_usage,
            "warnings": warnings,
        }));

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Scheduling audit sampled {} candidates across {} requests; produced {} finding(s)",
                payload["audit"]["sampled_candidates"],
                payload["audit"]["sampled_requests"],
                payload["findings_count"]
            ),
            payload,
        ))
    }
}

fn analyze_scheduling_audit(audit: &Value, routing_preview: Option<&Value>) -> Vec<Value> {
    let mut findings = Vec::new();
    let sampled_candidates = audit
        .get("sampled_candidates")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let sampled_requests = audit
        .get("sampled_requests")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let by_status_reason = audit
        .get("by_status_reason")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut format_conv_disabled_count = 0usize;
    let mut empty_candidate_count = 0usize;
    let mut pool_group_exhausted_count = 0usize;

    for row in &by_status_reason {
        let reason = row
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let count = row.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
        if reason.contains("format_conversion_disabled") {
            format_conv_disabled_count += count;
        }
        if reason.contains("candidate_list_empty")
            || reason.contains("no_eligible_candidates")
            || reason.contains("active_keys == 0")
            || reason.contains("no_active_keys")
        {
            empty_candidate_count += count;
        }
        if reason.contains("pool_group_exhausted") {
            pool_group_exhausted_count += count;
        }
    }

    if format_conv_disabled_count > 0 {
        let share_pct = ratio_pct(format_conv_disabled_count, sampled_candidates.max(1));
        if share_pct >= 15.0 || format_conv_disabled_count >= 5 {
            findings.push(json!({
                "severity": "high",
                "code": "format_conversion_disabled_spike",
                "title": "High share of candidates skipped due to format_conversion_disabled",
                "evidence": {
                    "count": format_conv_disabled_count,
                    "sampled_candidates": sampled_candidates,
                    "share_pct": share_pct,
                },
                "recommendation": "Candidate providers are missing endpoints matching the client api_format (or model_endpoint_bindings for that format). Add native endpoints for the required api_format and bind models.",
                "suggested_tool": "inspect_provider"
            }));
        }
    }

    let preview_zero_candidates = routing_preview.is_some_and(|preview| {
        let candidates_empty = preview
            .get("candidates")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let active_keys_zero = preview
            .get("active_keys")
            .and_then(Value::as_u64)
            .is_some_and(|v| v == 0);
        candidates_empty || active_keys_zero
    });

    if empty_candidate_count > 0 || preview_zero_candidates {
        findings.push(json!({
            "severity": "critical",
            "code": "empty_candidate_pool",
            "title": "No eligible routing candidates or zero active keys available",
            "evidence": {
                "candidate_list_empty_count": empty_candidate_count,
                "routing_preview_zero_candidates": preview_zero_candidates,
            },
            "recommendation": "Check missing model_endpoint_bindings, missing global_model mappings, or all keys disabled/in cooldown for the target model.",
            "suggested_tool": "inspect_provider"
        }));
    }

    // Per-provider 4xx / auth / 5xx anomalies
    if let Some(by_provider) = audit.get("by_provider").and_then(Value::as_array) {
        let mut model_mismatch_providers = Vec::new();
        let mut auth_quota_providers = Vec::new();
        for p in by_provider {
            let pid = p
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let pname = p
                .get("provider_name")
                .and_then(Value::as_str)
                .unwrap_or(pid);
            let attempts = p.get("attempts").and_then(Value::as_u64).unwrap_or(0) as usize;
            let s400 = p.get("status_400").and_then(Value::as_u64).unwrap_or(0) as usize;
            let s401 = p.get("status_401").and_then(Value::as_u64).unwrap_or(0) as usize;
            let s403 = p.get("status_403").and_then(Value::as_u64).unwrap_or(0) as usize;
            let s429 = p.get("status_429").and_then(Value::as_u64).unwrap_or(0) as usize;

            let client_4xx = s400 + s403;
            if client_4xx >= 3 && (attempts == 0 || ratio_pct(client_4xx, attempts) >= 25.0) {
                model_mismatch_providers.push(json!({
                    "provider_id": pid,
                    "provider_name": pname,
                    "attempts": attempts,
                    "status_400": s400,
                    "status_403": s403,
                }));
            }
            if (s401 + s429) >= 3 && (attempts == 0 || ratio_pct(s401 + s429, attempts) >= 25.0) {
                auth_quota_providers.push(json!({
                    "provider_id": pid,
                    "provider_name": pname,
                    "attempts": attempts,
                    "status_401": s401,
                    "status_429": s429,
                }));
            }
        }

        if !model_mismatch_providers.is_empty() {
            findings.push(json!({
                "severity": "high",
                "code": "provider_4xx_model_advertisement_mismatch",
                "title": "Widespread 400/403 responses on provider(s) indicate unsupported advertised models",
                "evidence": {
                    "providers": model_mismatch_providers,
                },
                "recommendation": "Narrow key allowed_models or remove unsupported models from provider model mappings; verify exact upstream model IDs.",
                "suggested_tool": "triage_quota_and_health"
            }));
        }

        if !auth_quota_providers.is_empty() {
            findings.push(json!({
                "severity": "high",
                "code": "provider_auth_or_quota_failures",
                "title": "Elevated 401/429 responses on provider(s) indicate dead keys or exhausted quotas",
                "evidence": {
                    "providers": auth_quota_providers,
                },
                "recommendation": "Run triage_quota_and_health on the affected providers to separate balance exhaustion, subscription window limits, and revoked keys.",
                "suggested_tool": "triage_quota_and_health"
            }));
        }
    }

    // Priority tier fragmentation check
    if let Some(pts) = audit
        .get("priority_tier_summary")
        .and_then(Value::as_object)
    {
        let distinct = pts
            .get("distinct_priority_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let active_count = pts
            .get("active_providers_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if distinct > 20 {
            findings.push(json!({
                "severity": "medium",
                "code": "priority_tier_fragmentation",
                "title": "Excessive distinct provider priorities degrade cache_affinity health sorting",
                "evidence": {
                    "distinct_priority_count": distinct,
                    "active_providers_count": active_count,
                    "threshold": 20,
                },
                "recommendation": "Consolidate provider_priority values into clean tiers (e.g. 10/50/100/200) via tune_provider_scheduling so cache_affinity and health scoring can balance traffic effectively.",
                "suggested_tool": "tune_provider_scheduling"
            }));
        }
    }

    // Candidate chain inflation / pool_group_exhausted check
    let mut long_chain_requests = 0usize;
    let mut max_chain_len = 0usize;
    if let Some(hist) = audit
        .get("chain_length_histogram")
        .and_then(Value::as_object)
    {
        for (k, v) in hist {
            if let Ok(len) = k.parse::<usize>() {
                let reqs = v.as_u64().unwrap_or(0) as usize;
                if reqs > 0 {
                    max_chain_len = max_chain_len.max(len);
                    if len >= 5 {
                        long_chain_requests += reqs;
                    }
                }
            }
        }
    }

    let long_chain_pct = ratio_pct(long_chain_requests, sampled_requests.max(1));
    if pool_group_exhausted_count > 0 || max_chain_len >= 8 || long_chain_pct >= 20.0 {
        findings.push(json!({
            "severity": "medium",
            "code": "candidate_chain_inflation",
            "title": "Pool group exhaustion or inflated failover candidate chains detected",
            "evidence": {
                "pool_group_exhausted_count": pool_group_exhausted_count,
                "max_chain_length": max_chain_len,
                "requests_with_chain_ge_5": long_chain_requests,
                "long_chain_share_pct": long_chain_pct,
            },
            "recommendation": "Prune dead/exhausted keys and low-health fallback providers, and align routing tiers to avoid excessive sequential failover hops.",
            "suggested_tool": "triage_quota_and_health"
        }));
    }

    findings
}

pub struct VerifyServingTool;

#[async_trait]
impl McpTool for VerifyServingTool {
    fn name(&self) -> &'static str {
        "verify_serving"
    }

    fn description(&self) -> &'static str {
        "Authoritatively verify serving health via provider_test (admin test-model) or gateway_e2e (real loopback inference with guaranteed temporary Client API Key cleanup)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["provider_test", "gateway_e2e"],
                    "description": "Verification mode (default: provider_test)."
                },
                "provider_id": {
                    "type": "string",
                    "description": "Target provider ID (required for provider_test; optional scope for gateway_e2e)."
                },
                "model": {
                    "type": "string",
                    "description": "Model ID to test (required)."
                },
                "api_format": {
                    "type": "string",
                    "description": "API format: openai:chat, openai:responses, anthropic:messages, or google:gemini."
                },
                "api_key_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional specific provider key IDs for provider_test."
                },
                "test_mode": {
                    "type": "string",
                    "description": "test_mode forwarded to provider-query/test-model (default: direct)."
                },
                "prompt": {
                    "type": "string",
                    "description": "Minimal prompt for gateway_e2e (default: 'Reply with OK.')."
                },
                "max_tokens": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 256,
                    "description": "Token cap for gateway_e2e probe (default: 16)."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 120,
                    "description": "HTTP timeout in seconds for gateway_e2e (default: 30)."
                },
                "gateway_base_url": {
                    "type": "string",
                    "description": "Override gateway base URL for gateway_e2e (defaults to admin base URL)."
                }
            },
            "required": ["model"],
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let mode = opt_str(&args, "mode").unwrap_or_else(|| "provider_test".to_string());
        let model = opt_str(&args, "model")
            .ok_or_else(|| McpError::InvalidParams("missing required field `model`".to_string()))?;

        match mode.as_str() {
            "provider_test" => run_provider_test(ctx, &args, &model).await,
            "gateway_e2e" => run_gateway_e2e(ctx, &args, &model).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported mode `{other}`; expected provider_test or gateway_e2e"
            ))),
        }
    }
}

async fn run_provider_test(
    ctx: &ToolContext,
    args: &Value,
    model: &str,
) -> Result<ToolOutput, McpError> {
    let provider_id = opt_str(args, "provider_id").ok_or_else(|| {
        McpError::InvalidParams("provider_id is required when mode is `provider_test`".to_string())
    })?;
    let api_format = opt_str(args, "api_format");
    let test_mode = opt_str(args, "test_mode").unwrap_or_else(|| "direct".to_string());
    let api_key_ids = opt_string_list(args, "api_key_ids");

    let mut body = json!({
        "provider_id": provider_id,
        "model": model,
        "test_mode": test_mode,
    });
    if let Some(fmt) = &api_format {
        body["api_format"] = json!(fmt);
    }
    if !api_key_ids.is_empty() {
        body["api_key_ids"] = json!(api_key_ids);
    }

    let started = Instant::now();
    let result = ctx.admin.test_provider_model(body).await?;
    let latency_ms = started.elapsed().as_millis() as u64;

    let success = result
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let request_urls = collect_request_urls(&result);
    let detected_protocols: Vec<String> = request_urls
        .iter()
        .map(|u| detect_protocol_from_url(u))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let error_text = result
        .get("error")
        .map(|v| v.to_string())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_non_claude_model = !model.to_ascii_lowercase().contains("claude");
    let non_claude_messages_url = request_urls
        .iter()
        .any(|u| u.to_ascii_lowercase().contains("/messages"));
    let false_negative_hint = !success
        && is_non_claude_model
        && (non_claude_messages_url
            || error_text.contains("unsupported")
            || error_text.contains("not found")
            || error_text.contains("format")
            || api_format
                .as_deref()
                .is_some_and(|f| !f.eq_ignore_ascii_case("anthropic:messages")));

    let recommended_followup = if false_negative_hint {
        Some(
            "provider_test failed with possible format/endpoint mismatch on non-Claude model; rerun verify_serving with mode=\"gateway_e2e\" for authoritative end-to-end verification.",
        )
    } else {
        None
    };

    let evidence = VerifyEvidence {
        verified: success,
        check: format!("provider_test:{provider_id}:{model}"),
        status_code: extract_first_attempt_status_code(&result),
        latency_ms: Some(latency_ms),
        detail: if success {
            Some("admin test-model succeeded".to_string())
        } else {
            result.get("error").map(|e| e.to_string())
        },
        sample: None,
    };

    let payload = redact_json_secrets(&json!({
        "mode": "provider_test",
        "success": success,
        "provider_id": provider_id,
        "model": model,
        "requested_api_format": api_format,
        "test_mode": test_mode,
        "request_urls": request_urls,
        "detected_protocols": detected_protocols,
        "false_negative_hint": false_negative_hint,
        "recommended_followup": recommended_followup,
        "evidence": evidence,
        "result": result,
    }));

    Ok(ToolOutput::ok_with_summary(
        format!(
            "provider_test for {provider_id}/{model}: success={success}, protocols={detected_protocols:?}"
        ),
        payload,
    ))
}

async fn run_gateway_e2e(
    ctx: &ToolContext,
    args: &Value,
    model: &str,
) -> Result<ToolOutput, McpError> {
    let provider_id = opt_str(args, "provider_id");
    let api_format = opt_str(args, "api_format").unwrap_or_else(|| "openai:chat".to_string());
    let prompt = opt_str(args, "prompt").unwrap_or_else(|| "Reply with OK.".to_string());
    let max_tokens = args.get("max_tokens").and_then(Value::as_u64).unwrap_or(16);
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 120);
    let gateway_base_url = opt_str(args, "gateway_base_url")
        .unwrap_or_else(|| ctx.admin.base_url().to_string())
        .trim_end_matches('/')
        .to_string();

    let temp_key_name = format!("mcp-e2e-probe-{}", Uuid::new_v4().simple());
    let mut create_body = json!({
        "name": temp_key_name,
        "unlimited_balance": true,
    });
    if let Some(pid) = &provider_id {
        create_body["allowed_providers"] = json!([pid]);
    }
    create_body["allowed_models"] = json!([model]);

    let created = ctx.admin.create_client_api_key(create_body).await?;
    let temp_key_id = created
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            McpError::Internal(
                "create_client_api_key response missing `id`; cannot track temporary key"
                    .to_string(),
            )
        })?;
    let temp_key_secret = created
        .get("key")
        .or_else(|| created.get("api_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Execute the probe in an inner block with ZERO early `?` returns so cleanup ALWAYS runs.
    let started = Instant::now();
    let probe_outcome: Result<(String, u16, String), String> = async {
        let secret = temp_key_secret.as_deref().ok_or_else(|| {
            "created temporary client key response did not include plaintext `key`".to_string()
        })?;

        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|e| format!("failed to build loopback HTTP client: {e}"))?;

        let fmt_lower = api_format.trim().to_ascii_lowercase();
        let (path, req_builder) = match fmt_lower.as_str() {
            "openai:responses" | "responses" => {
                let path = "/v1/responses".to_string();
                let url = format!("{gateway_base_url}{path}");
                let rb = http.post(&url).bearer_auth(secret).json(&json!({
                    "model": model,
                    "input": prompt,
                    "max_output_tokens": max_tokens,
                    "stream": false
                }));
                (path, rb)
            }
            "anthropic:messages" | "anthropic" | "messages" => {
                let path = "/v1/messages".to_string();
                let url = format!("{gateway_base_url}{path}");
                let rb = http
                    .post(&url)
                    .header("x-api-key", secret)
                    .header("anthropic-version", "2023-06-01")
                    .json(&json!({
                        "model": model,
                        "max_tokens": max_tokens,
                        "messages": [{"role": "user", "content": prompt}],
                        "stream": false
                    }));
                (path, rb)
            }
            "google:gemini" | "gemini" => {
                let encoded_model = utf8_percent_encode(model, PATH_ENCODE_SET).to_string();
                let path = format!("/v1beta/models/{encoded_model}:generateContent");
                let url = format!("{gateway_base_url}{path}");
                let rb = http
                    .post(&url)
                    .header("x-goog-api-key", secret)
                    .json(&json!({
                        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
                        "generationConfig": { "maxOutputTokens": max_tokens }
                    }));
                (path, rb)
            }
            _ => {
                let path = "/v1/chat/completions".to_string();
                let url = format!("{gateway_base_url}{path}");
                let rb = http.post(&url).bearer_auth(secret).json(&json!({
                    "model": model,
                    "messages": [{"role": "user", "content": prompt}],
                    "max_tokens": max_tokens,
                    "stream": false
                }));
                (path, rb)
            }
        };

        let resp = req_builder
            .send()
            .await
            .map_err(|e| format!("gateway e2e request to {path} failed: {e}"))?;
        let status = resp.status().as_u16();
        let body_text = resp.text().await.unwrap_or_default();
        Ok((path, status, body_text))
    }
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;

    // Guaranteed cleanup regardless of probe outcome!
    let (temp_key_cleaned, temp_key_cleanup_error) =
        match ctx.admin.delete_client_api_key(&temp_key_id).await {
            Ok(_) => (true, None),
            Err(err) => (false, Some(err.to_string())),
        };

    let masked_temp = temp_key_secret
        .as_deref()
        .map(mask_secret)
        .unwrap_or_default();

    let (success, request_path, status_code, classification, error_detail, response_preview) =
        match probe_outcome {
            Ok((path, status, body_text)) => {
                let cls = classify_probe_outcome(Some(status), &body_text, None);
                let ok = cls.verdict == KeyHealthVerdict::Alive;
                let preview = serde_json::from_str::<Value>(&body_text)
                    .map(|v| redact_json_secrets(&v))
                    .unwrap_or_else(|_| Value::String(cls.evidence.clone()));
                (
                    ok,
                    Some(path),
                    Some(status),
                    Some(cls),
                    if ok {
                        None
                    } else {
                        Some(format!("HTTP {status}: non-alive gateway response"))
                    },
                    Some(preview),
                )
            }
            Err(err_msg) => (false, None, None, None, Some(err_msg), None),
        };

    let evidence = VerifyEvidence {
        verified: success && temp_key_cleaned,
        check: format!("gateway_e2e:{api_format}:{model}"),
        status_code,
        latency_ms: Some(latency_ms),
        detail: error_detail.clone().or_else(|| {
            classification
                .as_ref()
                .map(|c| format!("{:?}: {}", c.verdict, c.reason))
        }),
        sample: None,
    };

    let payload = redact_json_secrets(&json!({
        "mode": "gateway_e2e",
        "success": success,
        "model": model,
        "provider_id": provider_id,
        "api_format": api_format,
        "request_path": request_path,
        "status_code": status_code,
        "latency_ms": latency_ms,
        "classification": classification,
        "error": error_detail,
        "response_preview": response_preview,
        "temp_key_id": temp_key_id,
        "temp_key_name": temp_key_name,
        "temp_key_masked": masked_temp,
        "temp_key_cleaned": temp_key_cleaned,
        "temp_key_cleanup_error": temp_key_cleanup_error,
        "evidence": evidence,
    }));

    Ok(ToolOutput::ok_with_summary(
        format!(
            "gateway_e2e ({api_format}/{model}): success={success}, status={status_code:?}, temp_key_cleaned={temp_key_cleaned}"
        ),
        payload,
    ))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn opt_string_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn extract_id(value: &Value) -> Option<String> {
    value
        .get("id")
        .or_else(|| value.get("provider_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_truthy_active(value: &Value) -> bool {
    value
        .get("is_active")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn is_key_in_cooldown(key: &Value) -> bool {
    if key
        .get("in_cooldown")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    if key
        .get("cooldown_until")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if key
        .get("cooldown_remaining_secs")
        .and_then(Value::as_u64)
        .is_some_and(|v| v > 0)
    {
        return true;
    }
    false
}

fn provider_matches_search(provider: &Value, search_lower: &str) -> bool {
    ["id", "provider_id", "name", "base_url", "description"]
        .iter()
        .filter_map(|k| provider.get(*k).and_then(Value::as_str))
        .any(|v| v.to_ascii_lowercase().contains(search_lower))
}

fn provider_supports_format(provider: &Value, format_lower: &str) -> bool {
    if let Some(formats) = provider.get("api_formats").and_then(Value::as_array) {
        if formats.iter().any(|f| {
            f.as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case(format_lower))
        }) {
            return true;
        }
    }
    if let Some(endpoints) = provider.get("endpoints").and_then(Value::as_array) {
        if endpoints.iter().any(|ep| {
            ep.get("api_format")
                .and_then(Value::as_str)
                .is_some_and(|s| s.trim().eq_ignore_ascii_case(format_lower))
        }) {
            return true;
        }
    }
    false
}

fn provider_summary_has_model(provider: &Value, model_lower: &str) -> bool {
    for field in ["models", "model_ids"] {
        if let Some(arr) = provider.get(field).and_then(Value::as_array) {
            if arr.iter().any(|item| match item {
                Value::String(s) => s.to_ascii_lowercase().contains(model_lower),
                Value::Object(_) => model_entry_matches(item, model_lower),
                _ => false,
            }) {
                return true;
            }
        }
    }
    false
}

fn model_entry_matches(model: &Value, model_lower: &str) -> bool {
    ["model_id", "id", "name", "global_model_id", "alias"]
        .iter()
        .filter_map(|k| model.get(*k).and_then(Value::as_str))
        .any(|v| v.to_ascii_lowercase().contains(model_lower))
}

fn ratio_pct(part: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    ((part as f64 / total as f64) * 10_000.0).round() / 100.0
}

fn collect_request_urls(result: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(u) = result.get("request_url").and_then(Value::as_str) {
        if !u.trim().is_empty() {
            urls.push(u.trim().to_string());
        }
    }
    if let Some(u) = result
        .get("data")
        .and_then(|d| d.get("request_url"))
        .and_then(Value::as_str)
    {
        if !u.trim().is_empty() && !urls.iter().any(|x| x == u.trim()) {
            urls.push(u.trim().to_string());
        }
    }
    if let Some(attempts) = result.get("attempts").and_then(Value::as_array) {
        for att in attempts {
            if let Some(u) = att.get("request_url").and_then(Value::as_str) {
                let trimmed = u.trim();
                if !trimmed.is_empty() && !urls.iter().any(|x| x == trimmed) {
                    urls.push(trimmed.to_string());
                }
            }
        }
    }
    urls
}

fn detect_protocol_from_url(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    if lower.contains("/chat/completions") {
        "openai:chat".to_string()
    } else if lower.contains("/responses") {
        "openai:responses".to_string()
    } else if lower.contains("/messages") {
        "anthropic:messages".to_string()
    } else if lower.contains(":generatecontent") || lower.contains(":streamgeneratecontent") {
        "google:gemini".to_string()
    } else if lower.contains("/models") {
        "models_list".to_string()
    } else {
        "unknown".to_string()
    }
}

fn extract_first_attempt_status_code(result: &Value) -> Option<u16> {
    result
        .get("status_code")
        .and_then(Value::as_u64)
        .and_then(|c| u16::try_from(c).ok())
        .or_else(|| {
            result
                .get("attempts")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().rev().find_map(|a| {
                        a.get("status_code")
                            .and_then(Value::as_u64)
                            .and_then(|c| u16::try_from(c).ok())
                    })
                })
        })
}

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ServerInfoTool);
    registry.register(InspectProviderTool);
    registry.register(DiagnoseSchedulingTool);
    registry.register(VerifyServingTool);
}

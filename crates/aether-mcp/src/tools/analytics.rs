//! Usage records, error distribution, slow-request, decision-trace, and admin audit log analysis:
//! - `analyze_usage_logs`

use crate::error::McpError;
use crate::redact::redact_json_secrets;
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::ToolOutput;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(AnalyzeUsageLogsTool);
}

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

fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn opt_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn extract_records(payload: &Value) -> Vec<Value> {
    if let Some(arr) = payload.as_array() {
        return arr.clone();
    }
    for key in ["records", "items", "requests", "data"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            return arr.clone();
        }
    }
    Vec::new()
}

fn build_usage_query(args: &Value, default_limit: usize) -> Vec<(&'static str, String)> {
    let mut query: Vec<(&'static str, String)> = Vec::new();
    let str_keys: &[(&'static str, &[&str])] = &[
        ("provider_id", &["provider_id"]),
        ("provider", &["provider"]),
        ("model", &["model"]),
        ("api_format", &["api_format"]),
        ("status", &["status"]),
        ("search", &["search"]),
        ("request_id", &["request_id"]),
        ("user_id", &["user_id"]),
        ("username", &["username"]),
        ("api_key_id", &["api_key_id"]),
        ("client_family", &["client_family"]),
        ("from", &["from"]),
        ("to", &["to"]),
        ("start_date", &["start_date"]),
        ("end_date", &["end_date"]),
        ("preset", &["preset"]),
        ("granularity", &["granularity"]),
    ];
    for (param, aliases) in str_keys {
        if let Some(v) = opt_str(args, aliases) {
            query.push((param, v));
        }
    }
    if let Some(ms) = opt_u64(args, "slow_threshold_ms") {
        query.push(("slow_threshold_ms", ms.to_string()));
    }
    let limit = opt_u64(args, "limit")
        .map(|v| (v as usize).clamp(1, 500))
        .unwrap_or(default_limit);
    query.push(("limit", limit.to_string()));
    if let Some(offset) = opt_u64(args, "offset") {
        query.push(("offset", offset.to_string()));
    }
    if let Some(tz) = args.get("tz_offset_minutes").and_then(Value::as_i64) {
        query.push(("tz_offset_minutes", tz.to_string()));
    }
    query
}

fn build_stats_time_query(args: &Value) -> Vec<(&'static str, String)> {
    let mut query: Vec<(&'static str, String)> = Vec::new();
    for key in [
        "from",
        "to",
        "start_date",
        "end_date",
        "preset",
        "provider_id",
        "model",
        "granularity",
    ] {
        if let Some(v) = opt_str(args, &[key]) {
            query.push((key, v));
        }
    }
    if let Some(tz) = args.get("tz_offset_minutes").and_then(Value::as_i64) {
        query.push(("tz_offset_minutes", tz.to_string()));
    }
    query
}

fn normalize_error_bucket(status_code: Option<u64>, error_message: Option<&str>) -> String {
    let msg = error_message.unwrap_or("").trim();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("insufficient_g1_credits_balance") {
        return "insufficient_g1_credits_balance".into();
    }
    if lower.contains("quota")
        || lower.contains("balance")
        || lower.contains("insufficient")
        || lower.contains("额度")
        || lower.contains("余额")
    {
        return "quota_or_balance_exhausted".into();
    }
    if lower.contains("rate limit")
        || lower.contains("too many requests")
        || status_code == Some(429)
    {
        return "rate_limited_429".into();
    }
    if lower.contains("no_local_stream_plans")
        || lower.contains("candidate_list_empty")
        || lower.contains("execution_route_unavailable")
        || lower.contains("没有可用提供商")
    {
        return "no_available_candidate_503".into();
    }
    if lower.contains("timeout") || lower.contains("timed out") || status_code == Some(524) {
        return "upstream_timeout".into();
    }
    if lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("authentication")
        || status_code == Some(401)
    {
        return "auth_failed_401".into();
    }
    if status_code == Some(403) || lower.contains("forbidden") || lower.contains("banned") {
        return "forbidden_or_banned_403".into();
    }
    if status_code == Some(404) || lower.contains("model_not_found") || lower.contains("not found")
    {
        return "model_or_endpoint_not_found_404".into();
    }
    if status_code.is_some_and(|c| c >= 500) {
        return format!("upstream_5xx_{}", status_code.unwrap_or(500));
    }
    if let Some(code) = status_code {
        if code >= 400 {
            return format!("http_{code}");
        }
    }
    if msg.is_empty() {
        "unknown_error".into()
    } else {
        msg.chars().take(60).collect()
    }
}

fn compact_usage_record(r: &Value) -> Value {
    let err_snippet = opt_str(r, &["error_message"]).map(|s| {
        if s.chars().count() > 240 {
            format!("{}...", s.chars().take(240).collect::<String>())
        } else {
            s
        }
    });
    json!({
        "id": r.get("id"),
        "request_id": r.get("request_id"),
        "created_at": r.get("created_at"),
        "status": r.get("status"),
        "status_code": r.get("status_code"),
        "model": r.get("model"),
        "target_model": r.get("target_model"),
        "response_model": r.get("response_model"),
        "provider": r.get("provider"),
        "provider_key_name": r.get("provider_key_name"),
        "api_format": r.get("api_format"),
        "endpoint_api_format": r.get("endpoint_api_format"),
        "has_format_conversion": r.get("has_format_conversion"),
        "has_fallback": r.get("has_fallback"),
        "has_retry": r.get("has_retry"),
        "has_skipped_candidate": r.get("has_skipped_candidate"),
        "skipped_candidate_reasons": r.get("skipped_candidate_reasons"),
        "first_byte_time_ms": r.get("first_byte_time_ms"),
        "response_time_ms": r.get("response_time_ms"),
        "end_to_end_time_ms": r.get("end_to_end_time_ms"),
        "input_tokens": r.get("input_tokens"),
        "output_tokens": r.get("output_tokens"),
        "total_tokens": r.get("total_tokens"),
        "cost": r.get("cost"),
        "actual_cost": r.get("actual_cost"),
        "client_family": r.get("client_family"),
        "error_message": err_snippet,
    })
}

fn synthesize_records_analysis(records: &[Value], top_n: usize) -> Value {
    let total = records.len();
    let mut status_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut failed_count = 0usize;
    let mut fallback_count = 0usize;
    let mut retry_count = 0usize;
    let mut skipped_candidate_count = 0usize;
    let mut format_conversion_count = 0usize;
    let mut total_tokens = 0u64;
    let mut total_cost = 0.0f64;

    #[derive(Default)]
    struct FailureBucket {
        count: usize,
        sample_record_id: Option<String>,
        sample_request_id: Option<String>,
        sample_error: Option<String>,
    }

    let mut failure_groups: BTreeMap<(String, String, u64, String), FailureBucket> =
        BTreeMap::new();
    let mut skip_reason_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut latencies: Vec<(u64, Value)> = Vec::new();

    for r in records {
        let status = opt_str(r, &["status"]).unwrap_or_else(|| "unknown".into());
        *status_counts.entry(status.clone()).or_default() += 1;

        let status_code = r.get("status_code").and_then(Value::as_u64);
        let is_failed =
            status == "failed" || status == "error" || status_code.is_some_and(|code| code >= 400);
        if is_failed {
            failed_count += 1;
            let model = opt_str(r, &["model"]).unwrap_or_else(|| "<unknown>".into());
            let provider =
                opt_str(r, &["provider", "provider_name"]).unwrap_or_else(|| "<unassigned>".into());
            let err_msg = opt_str(r, &["error_message"]);
            let bucket = normalize_error_bucket(status_code, err_msg.as_deref());
            let entry = failure_groups
                .entry((model, provider, status_code.unwrap_or(0), bucket))
                .or_default();
            entry.count += 1;
            if entry.sample_record_id.is_none() {
                entry.sample_record_id = opt_str(r, &["id"]);
                entry.sample_request_id = opt_str(r, &["request_id"]);
                entry.sample_error = err_msg.map(|s| s.chars().take(180).collect());
            }
        }

        if r.get("has_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            fallback_count += 1;
        }
        if r.get("has_retry").and_then(Value::as_bool).unwrap_or(false) {
            retry_count += 1;
        }
        if r.get("has_skipped_candidate")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            skipped_candidate_count += 1;
        }
        if r.get("has_format_conversion")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            format_conversion_count += 1;
        }
        if let Some(reasons) = r.get("skipped_candidate_reasons").and_then(Value::as_array) {
            for reason in reasons {
                if let Some(s) = reason.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    *skip_reason_counts.entry(s.to_string()).or_default() += 1;
                }
            }
        }

        total_tokens += r.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
        total_cost += r
            .get("actual_cost")
            .or_else(|| r.get("cost"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        if let Some(lat) = r
            .get("end_to_end_time_ms")
            .or_else(|| r.get("response_time_ms"))
            .and_then(Value::as_u64)
        {
            latencies.push((
                lat,
                json!({
                    "id": r.get("id"),
                    "request_id": r.get("request_id"),
                    "model": r.get("model"),
                    "provider": r.get("provider"),
                    "status": r.get("status"),
                    "status_code": r.get("status_code"),
                    "first_byte_time_ms": r.get("first_byte_time_ms"),
                    "response_time_ms": r.get("response_time_ms"),
                    "end_to_end_time_ms": r.get("end_to_end_time_ms"),
                }),
            ));
        }
    }

    let mut top_failures: Vec<Value> = failure_groups
        .into_iter()
        .map(|((model, provider, status_code, error_bucket), b)| {
            json!({
                "model": model,
                "provider": provider,
                "status_code": status_code,
                "error_bucket": error_bucket,
                "count": b.count,
                "sample_record_id": b.sample_record_id,
                "sample_request_id": b.sample_request_id,
                "sample_error": b.sample_error,
            })
        })
        .collect();
    top_failures.sort_by(|a, b| {
        let ca = a.get("count").and_then(Value::as_u64).unwrap_or(0);
        let cb = b.get("count").and_then(Value::as_u64).unwrap_or(0);
        cb.cmp(&ca)
    });
    top_failures.truncate(top_n);

    latencies.sort_by_key(|b| std::cmp::Reverse(b.0));
    let slowest_requests: Vec<Value> = latencies.into_iter().take(top_n).map(|(_, v)| v).collect();

    let mut top_skip_reasons: Vec<Value> = skip_reason_counts
        .into_iter()
        .map(|(reason, count)| json!({ "reason": reason, "count": count }))
        .collect();
    top_skip_reasons.sort_by(|a, b| {
        let ca = a.get("count").and_then(Value::as_u64).unwrap_or(0);
        let cb = b.get("count").and_then(Value::as_u64).unwrap_or(0);
        cb.cmp(&ca)
    });
    top_skip_reasons.truncate(top_n);

    let failure_rate_pct = if total == 0 {
        0.0
    } else {
        (failed_count as f64 * 10000.0 / total as f64).round() / 100.0
    };

    json!({
        "sampled_records": total,
        "failed_count": failed_count,
        "failure_rate_pct": failure_rate_pct,
        "fallback_count": fallback_count,
        "retry_count": retry_count,
        "skipped_candidate_count": skipped_candidate_count,
        "format_conversion_count": format_conversion_count,
        "sampled_total_tokens": total_tokens,
        "sampled_total_cost": (total_cost * 1_000_000.0).round() / 1_000_000.0,
        "status_counts": status_counts,
        "top_failures": top_failures,
        "top_skip_reasons": top_skip_reasons,
        "slowest_requests": slowest_requests,
    })
}

pub struct AnalyzeUsageLogsTool;

#[async_trait]
impl McpTool for AnalyzeUsageLogsTool {
    fn name(&self) -> &'static str {
        "analyze_usage_logs"
    }

    fn description(&self) -> &'static str {
        "Analyze Aether usage records and operational logs: aggregated failure/latency/provider/model summary, filtered usage record search, deep single-request detail + candidate scheduling trace drill-down, live active requests, provider trace stats, and admin audit logs."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["summary", "records", "detail", "active", "provider_trace_stats", "audit_logs"],
                    "default": "summary"
                },
                "record_id": { "type": "string", "description": "Usage record ID for action=detail." },
                "request_id": { "type": "string", "description": "Request/trace ID for action=detail or filtering records." },
                "provider_id": { "type": "string" },
                "provider": { "type": "string", "description": "Provider name filter." },
                "model": { "type": "string" },
                "api_format": { "type": "string" },
                "status": {
                    "type": "string",
                    "description": "Filter by status or attempt flag (completed, failed, streaming, pending, cancelled, has_fallback, has_retry, has_skipped_candidate, stream, websocket)."
                },
                "search": { "type": "string", "description": "Free-text search over error_message, request_id, model, etc." },
                "user_id": { "type": "string" },
                "username": { "type": "string" },
                "api_key_id": { "type": "string" },
                "client_family": { "type": "string" },
                "from": { "type": "string", "description": "ISO-8601 start timestamp." },
                "to": { "type": "string", "description": "ISO-8601 end timestamp." },
                "start_date": { "type": "string", "description": "Start date YYYY-MM-DD." },
                "end_date": { "type": "string", "description": "End date YYYY-MM-DD." },
                "preset": { "type": "string", "description": "Time preset such as 24h, 7d, 30d." },
                "tz_offset_minutes": { "type": "integer" },
                "slow_threshold_ms": { "type": "integer", "minimum": 1 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 },
                "offset": { "type": "integer", "minimum": 0, "default": 0 },
                "top_n": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 },
                "attempted_only": { "type": "boolean", "default": false, "description": "For action=detail trace query, include only attempted candidates." }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = opt_str(&args, &["action"]).unwrap_or_else(|| "summary".into());
        let top_n = opt_u64(&args, "top_n")
            .map(|v| (v as usize).clamp(1, 50))
            .unwrap_or(10);

        match action.as_str() {
            "summary" => self.handle_summary(ctx, &args, top_n).await,
            "records" => self.handle_records(ctx, &args, top_n).await,
            "detail" => self.handle_detail(ctx, &args).await,
            "active" => self.handle_active(ctx, &args).await,
            "provider_trace_stats" => self.handle_provider_trace_stats(ctx, &args).await,
            "audit_logs" => self.handle_audit_logs(ctx, &args).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported analyze_usage_logs action `{other}`"
            ))),
        }
    }
}

impl AnalyzeUsageLogsTool {
    async fn handle_summary(
        &self,
        ctx: &ToolContext,
        args: &Value,
        top_n: usize,
    ) -> Result<ToolOutput, McpError> {
        let records_query = build_usage_query(args, 200);
        let stats_query = build_stats_time_query(args);

        let records_resp = ctx.admin.list_usage_records(&records_query).await?;
        let records = extract_records(&records_resp);
        let total_matching = records_resp
            .get("total")
            .or_else(|| records_resp.pointer("/pagination/total"))
            .and_then(Value::as_u64);

        let synthesis = synthesize_records_analysis(&records, top_n);

        // Best-effort supplementary analytics endpoints (gracefully omitted if restricted/unavailable).
        let usage_stats = ctx.admin.get_usage_stats(&stats_query).await.ok();
        let error_distribution = ctx
            .admin
            .get_stats_error_distribution(&stats_query)
            .await
            .ok();
        let provider_performance = ctx
            .admin
            .get_stats_provider_performance(&stats_query)
            .await
            .ok();
        let mut lb_query = stats_query.clone();
        lb_query.push(("limit", top_n.to_string()));
        let model_leaderboard = ctx.admin.get_stats_model_leaderboard(&lb_query).await.ok();

        let failed = synthesis
            .get("failed_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let failure_rate = synthesis
            .get("failure_rate_pct")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Analyzed {} sampled usage record(s) (total_matching={}): {failed} failed ({failure_rate}%).",
                records.len(),
                total_matching
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
            json!({
                "action": "summary",
                "total_matching": total_matching,
                "sampled_analysis": synthesis,
                "usage_stats": usage_stats.as_ref().map(redact_json_secrets),
                "error_distribution": error_distribution.as_ref().map(redact_json_secrets),
                "provider_performance": provider_performance.as_ref().map(redact_json_secrets),
                "model_leaderboard": model_leaderboard.as_ref().map(redact_json_secrets),
            }),
        ))
    }

    async fn handle_records(
        &self,
        ctx: &ToolContext,
        args: &Value,
        top_n: usize,
    ) -> Result<ToolOutput, McpError> {
        let query = build_usage_query(args, 50);
        let resp = ctx.admin.list_usage_records(&query).await?;
        let records = extract_records(&resp);
        let total = resp
            .get("total")
            .or_else(|| resp.pointer("/pagination/total"))
            .and_then(Value::as_u64);
        let synthesis = synthesize_records_analysis(&records, top_n);
        let compact: Vec<Value> = records.iter().map(compact_usage_record).collect();

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Returned {} usage record(s) (total={}).",
                compact.len(),
                total
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
            json!({
                "action": "records",
                "total": total,
                "returned_count": compact.len(),
                "quick_analysis": synthesis,
                "records": redact_json_secrets(&Value::Array(compact)),
            }),
        ))
    }

    async fn handle_detail(&self, ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
        let record_id = opt_str(args, &["record_id"]);
        let mut request_id = opt_str(args, &["request_id"]);
        let attempted_only = opt_bool(args, "attempted_only", false);

        if record_id.is_none() && request_id.is_none() {
            return Err(McpError::InvalidParams(
                "either `record_id` or `request_id` is required for analyze_usage_logs(action=\"detail\")".into(),
            ));
        }

        let mut detail_payload: Option<Value> = None;
        if let Some(rid) = &record_id {
            let detail = ctx.admin.get_usage_detail(rid).await?;
            if request_id.is_none() {
                request_id = opt_str(&detail, &["request_id"]).or_else(|| {
                    detail
                        .pointer("/record/request_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            }
            detail_payload = Some(redact_json_secrets(&detail));
        } else if let Some(req_id) = &request_id {
            // Best-effort lookup of matching usage record by request_id.
            let lookup = ctx
                .admin
                .list_usage_records(&[("request_id", req_id.clone()), ("limit", "5".to_string())])
                .await
                .ok();
            if let Some(found_id) = lookup
                .as_ref()
                .and_then(|v| extract_records(v).into_iter().next())
                .and_then(|r| opt_str(&r, &["id"]))
            {
                if let Ok(detail) = ctx.admin.get_usage_detail(&found_id).await {
                    detail_payload = Some(redact_json_secrets(&detail));
                }
            }
        }

        let trace_payload = if let Some(req_id) = &request_id {
            ctx.admin
                .get_monitoring_trace(req_id, Some(attempted_only))
                .await
                .ok()
                .map(|v| redact_json_secrets(&v))
        } else {
            None
        };

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Retrieved usage detail (present={}) and decision trace (present={}).",
                detail_payload.is_some(),
                trace_payload.is_some()
            ),
            json!({
                "action": "detail",
                "record_id": record_id,
                "request_id": request_id,
                "usage_detail": detail_payload,
                "decision_trace": trace_payload,
            }),
        ))
    }

    async fn handle_active(&self, ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
        let mut query = Vec::new();
        for key in ["user_id", "provider", "model"] {
            if let Some(v) = opt_str(args, &[key]) {
                query.push((key, v));
            }
        }
        let resp = ctx.admin.get_active_usage_requests(&query).await?;
        let active = extract_records(&resp);
        Ok(ToolOutput::ok_with_summary(
            format!("Found {} active in-flight request(s).", active.len()),
            json!({
                "action": "active",
                "count": active.len(),
                "requests": redact_json_secrets(&Value::Array(active)),
            }),
        ))
    }

    async fn handle_provider_trace_stats(
        &self,
        ctx: &ToolContext,
        args: &Value,
    ) -> Result<ToolOutput, McpError> {
        let pid = opt_str(args, &["provider_id"]).ok_or_else(|| {
            McpError::InvalidParams(
                "`provider_id` is required for analyze_usage_logs(action=\"provider_trace_stats\")"
                    .into(),
            )
        })?;
        let limit = opt_u64(args, "limit").map(|v| (v as usize).clamp(1, 500));
        let stats = ctx
            .admin
            .get_monitoring_provider_trace_stats(&pid, limit)
            .await?;
        Ok(ToolOutput::ok_with_summary(
            format!("Retrieved decision trace statistics for provider `{pid}`."),
            json!({
                "action": "provider_trace_stats",
                "provider_id": pid,
                "trace_stats": redact_json_secrets(&stats),
            }),
        ))
    }

    async fn handle_audit_logs(
        &self,
        ctx: &ToolContext,
        args: &Value,
    ) -> Result<ToolOutput, McpError> {
        let mut query = Vec::new();
        for key in ["search", "user_id", "from", "to", "start_date", "end_date"] {
            if let Some(v) = opt_str(args, &[key]) {
                query.push((key, v));
            }
        }
        let limit = opt_u64(args, "limit")
            .map(|v| (v as usize).clamp(1, 200))
            .unwrap_or(50);
        query.push(("limit", limit.to_string()));
        if let Some(offset) = opt_u64(args, "offset") {
            query.push(("offset", offset.to_string()));
        }
        let resp = ctx.admin.list_admin_audit_logs(&query).await?;
        let items = extract_records(&resp);
        Ok(ToolOutput::ok_with_summary(
            format!("Retrieved {} admin audit log record(s).", items.len()),
            json!({
                "action": "audit_logs",
                "count": items.len(),
                "logs": redact_json_secrets(&resp),
            }),
        ))
    }
}

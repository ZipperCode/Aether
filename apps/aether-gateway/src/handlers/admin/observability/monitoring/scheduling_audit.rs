use crate::handlers::admin::request::{AdminAppState, AdminRequestContext};
use crate::handlers::admin::shared::query_param_value;
use crate::GatewayError;
use aether_admin::observability::monitoring::admin_monitoring_bad_request_response;
use aether_data_contracts::repository::candidates::{
    RequestCandidateStatus, StoredRequestCandidate,
};
use aether_data_contracts::repository::usage::{StoredRequestUsageAudit, UsageAuditListQuery};
use axum::{
    body::Body,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const DEFAULT_SCHEDULING_AUDIT_HOURS: u64 = 24;
const MAX_SCHEDULING_AUDIT_HOURS: u64 = 168;
const DEFAULT_SCHEDULING_AUDIT_LIMIT: usize = 500;
const MAX_SCHEDULING_AUDIT_LIMIT: usize = 5000;

struct SchedulingAuditQuery {
    model: Option<String>,
    api_format: Option<String>,
    hours: u64,
    limit: usize,
}

fn parse_scheduling_audit_query(query: Option<&str>) -> Result<SchedulingAuditQuery, String> {
    let model = query_param_value(query, "model")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let api_format = query_param_value(query, "api_format")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());

    let hours = match query_param_value(query, "hours") {
        Some(raw) => {
            let parsed = raw
                .parse::<u64>()
                .map_err(|_| "hours must be a positive integer (max 168)".to_string())?;
            if parsed == 0 {
                return Err("hours must be a positive integer (max 168)".to_string());
            }
            parsed.min(MAX_SCHEDULING_AUDIT_HOURS)
        }
        None => DEFAULT_SCHEDULING_AUDIT_HOURS,
    };

    let limit = match query_param_value(query, "limit") {
        Some(raw) => {
            let parsed = raw
                .parse::<usize>()
                .map_err(|_| "limit must be a positive integer (max 5000)".to_string())?;
            if parsed == 0 {
                return Err("limit must be a positive integer (max 5000)".to_string());
            }
            parsed.min(MAX_SCHEDULING_AUDIT_LIMIT)
        }
        None => DEFAULT_SCHEDULING_AUDIT_LIMIT,
    };

    Ok(SchedulingAuditQuery {
        model,
        api_format,
        hours,
        limit,
    })
}

fn candidate_matches_model(
    candidate: &StoredRequestCandidate,
    usage: Option<&StoredRequestUsageAudit>,
    filter_lower: &str,
) -> bool {
    if let Some(usage) = usage {
        if usage.model.to_ascii_lowercase().contains(filter_lower)
            || usage
                .target_model
                .as_deref()
                .is_some_and(|value| value.to_ascii_lowercase().contains(filter_lower))
        {
            return true;
        }
    }
    let Some(extra) = candidate.extra_data.as_ref().and_then(Value::as_object) else {
        return false;
    };
    [
        "global_model_name",
        "selected_provider_model_name",
        "model",
        "requested_model",
        "mapping_matched_model",
    ]
    .iter()
    .filter_map(|key| extra.get(*key).and_then(Value::as_str))
    .any(|value| value.to_ascii_lowercase().contains(filter_lower))
}

fn candidate_matches_api_format(
    candidate: &StoredRequestCandidate,
    usage: Option<&StoredRequestUsageAudit>,
    filter_lower: &str,
) -> bool {
    if let Some(extra) = candidate.extra_data.as_ref().and_then(Value::as_object) {
        if ["client_api_format", "provider_api_format", "api_format"]
            .iter()
            .filter_map(|key| extra.get(*key).and_then(Value::as_str))
            .any(|value| value.trim().eq_ignore_ascii_case(filter_lower))
        {
            return true;
        }
        if extra
            .get("routing_trace")
            .and_then(Value::as_object)
            .and_then(|trace| trace.get("client_api_format"))
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(filter_lower))
        {
            return true;
        }
    }
    if let Some(usage) = usage {
        if [
            usage.api_format.as_deref(),
            usage.endpoint_api_format.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.trim().eq_ignore_ascii_case(filter_lower))
        {
            return true;
        }
    }
    false
}

fn candidate_status_str(status: RequestCandidateStatus) -> &'static str {
    match status {
        RequestCandidateStatus::Pending => "pending",
        RequestCandidateStatus::Available => "available",
        RequestCandidateStatus::Unused => "unused",
        RequestCandidateStatus::Streaming => "streaming",
        RequestCandidateStatus::Success => "success",
        RequestCandidateStatus::Failed => "failed",
        RequestCandidateStatus::Skipped => "skipped",
        RequestCandidateStatus::Cancelled => "cancelled",
    }
}

fn candidate_reason(candidate: &StoredRequestCandidate) -> String {
    if let Some(skip_reason) = candidate
        .skip_reason
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return skip_reason.to_string();
    }
    if let Some(error_type) = candidate
        .error_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return error_type.to_string();
    }
    String::new()
}

fn candidate_extra_provider_name(candidate: &StoredRequestCandidate) -> Option<String> {
    candidate
        .extra_data
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|extra| extra.get("provider_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[derive(Default)]
struct ProviderAuditAccumulator {
    provider_name: String,
    attempts: usize,
    success: usize,
    failed: usize,
    skipped: usize,
    status_400: usize,
    status_401: usize,
    status_403: usize,
    status_429: usize,
    status_5xx: usize,
    latency_sum_ms: u128,
    latency_count: usize,
}

pub(super) async fn build_admin_monitoring_scheduling_audit_response(
    state: &AdminAppState<'_>,
    request_context: &AdminRequestContext<'_>,
) -> Result<Response<Body>, GatewayError> {
    let query = match parse_scheduling_audit_query(request_context.request_query_string.as_deref())
    {
        Ok(parsed) => parsed,
        Err(detail) => return Ok(admin_monitoring_bad_request_response(detail)),
    };

    let candidates = state.read_recent_request_candidates(query.limit).await?;
    let providers = state.list_provider_catalog_providers(false).await?;

    let mut provider_name_by_id = HashMap::with_capacity(providers.len());
    let mut active_providers_count = 0usize;
    let mut distinct_priorities = BTreeSet::new();
    for provider in &providers {
        provider_name_by_id.insert(provider.id.clone(), provider.name.clone());
        if provider.is_active {
            active_providers_count += 1;
            distinct_priorities.insert(provider.provider_priority);
        }
    }

    let now_unix_ms = Utc::now().timestamp_millis().max(0) as u64;
    let cutoff_unix_ms = now_unix_ms.saturating_sub(query.hours.saturating_mul(3_600_000));
    let cutoff_unix_secs = cutoff_unix_ms / 1_000;

    let usage_records = if query.model.is_some() || query.api_format.is_some() {
        state
            .list_usage_audits(&UsageAuditListQuery {
                created_from_unix_secs: Some(cutoff_unix_secs),
                limit: Some(query.limit.max(500)),
                newest_first: true,
                ..UsageAuditListQuery::default()
            })
            .await?
    } else {
        Vec::new()
    };
    let usage_by_request_id: HashMap<&str, &StoredRequestUsageAudit> = usage_records
        .iter()
        .map(|record| (record.request_id.as_str(), record))
        .collect();

    let filtered: Vec<&StoredRequestCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.created_at_unix_ms >= cutoff_unix_ms)
        .filter(|candidate| {
            let usage = usage_by_request_id
                .get(candidate.request_id.as_str())
                .copied();
            query
                .model
                .as_deref()
                .is_none_or(|model| candidate_matches_model(candidate, usage, model))
        })
        .filter(|candidate| {
            let usage = usage_by_request_id
                .get(candidate.request_id.as_str())
                .copied();
            query
                .api_format
                .as_deref()
                .is_none_or(|fmt| candidate_matches_api_format(candidate, usage, fmt))
        })
        .collect();

    let mut request_candidate_counts: HashMap<&str, usize> = HashMap::new();
    let mut status_reason_counts: HashMap<(&'static str, String), usize> = HashMap::new();
    let mut provider_stats: HashMap<String, ProviderAuditAccumulator> = HashMap::new();

    for candidate in &filtered {
        *request_candidate_counts
            .entry(candidate.request_id.as_str())
            .or_insert(0) += 1;

        let status_label = candidate_status_str(candidate.status);
        let reason = candidate_reason(candidate);
        *status_reason_counts
            .entry((status_label, reason))
            .or_insert(0) += 1;

        let provider_id = candidate
            .provider_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
            .to_string();

        let acc = provider_stats
            .entry(provider_id.clone())
            .or_insert_with(|| {
                let provider_name = provider_name_by_id
                    .get(&provider_id)
                    .cloned()
                    .or_else(|| candidate_extra_provider_name(candidate))
                    .unwrap_or_else(|| provider_id.clone());
                ProviderAuditAccumulator {
                    provider_name,
                    ..Default::default()
                }
            });

        if acc.provider_name == provider_id {
            if let Some(extra_name) = candidate_extra_provider_name(candidate) {
                acc.provider_name = extra_name;
            }
        }

        acc.attempts += 1;
        match candidate.status {
            RequestCandidateStatus::Success => acc.success += 1,
            RequestCandidateStatus::Failed => acc.failed += 1,
            RequestCandidateStatus::Skipped => acc.skipped += 1,
            _ => {}
        }

        if let Some(code) = candidate.status_code {
            match code {
                400 => acc.status_400 += 1,
                401 => acc.status_401 += 1,
                403 => acc.status_403 += 1,
                429 => acc.status_429 += 1,
                500..=599 => acc.status_5xx += 1,
                _ => {}
            }
        }

        if let Some(latency_ms) = candidate.latency_ms {
            acc.latency_sum_ms += u128::from(latency_ms);
            acc.latency_count += 1;
        }
    }

    let mut by_status_reason_entries: Vec<((&'static str, String), usize)> =
        status_reason_counts.into_iter().collect();
    by_status_reason_entries.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0 .0.cmp(b.0 .0))
            .then_with(|| a.0 .1.cmp(&b.0 .1))
    });
    let by_status_reason: Vec<Value> = by_status_reason_entries
        .into_iter()
        .map(|((status, reason), count)| {
            json!({
                "status": status,
                "reason": reason,
                "count": count,
            })
        })
        .collect();

    let mut by_provider_entries: Vec<(String, ProviderAuditAccumulator)> =
        provider_stats.into_iter().collect();
    by_provider_entries.sort_by(|a, b| b.1.attempts.cmp(&a.1.attempts).then_with(|| a.0.cmp(&b.0)));
    let by_provider: Vec<Value> = by_provider_entries
        .into_iter()
        .map(|(provider_id, acc)| {
            let avg_latency_ms = if acc.latency_count == 0 {
                0.0
            } else {
                let raw = acc.latency_sum_ms as f64 / acc.latency_count as f64;
                (raw * 100.0).round() / 100.0
            };
            json!({
                "provider_id": provider_id,
                "provider_name": acc.provider_name,
                "attempts": acc.attempts,
                "success": acc.success,
                "failed": acc.failed,
                "skipped": acc.skipped,
                "status_400": acc.status_400,
                "status_401": acc.status_401,
                "status_403": acc.status_403,
                "status_429": acc.status_429,
                "status_5xx": acc.status_5xx,
                "avg_latency_ms": avg_latency_ms,
            })
        })
        .collect();

    let mut chain_length_histogram: BTreeMap<String, usize> = BTreeMap::new();
    for count in request_candidate_counts.values() {
        *chain_length_histogram.entry(count.to_string()).or_insert(0) += 1;
    }

    Ok(Json(json!({
        "window_hours": query.hours,
        "sampled_candidates": filtered.len(),
        "sampled_requests": request_candidate_counts.len(),
        "by_status_reason": by_status_reason,
        "by_provider": by_provider,
        "chain_length_histogram": chain_length_histogram,
        "priority_tier_summary": {
            "active_providers_count": active_providers_count,
            "distinct_priority_count": distinct_priorities.len(),
        },
    }))
    .into_response())
}

use aether_contracts::ExecutionPlan;
use aether_data_contracts::repository::candidates::{
    RequestCandidateStatus, REQUEST_CANDIDATE_ERROR_TYPE_ALIASES,
};
use aether_data_contracts::repository::provider_catalog::{
    coalesce_provider_key_diagnostics, ProviderKeyDiagnostic, ProviderKeyDiagnosticKind,
    ProviderKeyDiagnosticRecord,
};
use aether_scheduler_core::SchedulerRequestCandidateStatusUpdate;
use serde_json::Value;
use tracing::warn;

use crate::ai_serving::SkippedLocalExecutionCandidate;
use crate::clock::current_unix_ms;
use crate::AppState;

/// 明确归属于单个上游 Key 的调度跳过原因白名单。
/// 不收录全池汇总、显式路由名单排除、调用方并发限制、端点/提供商级开关或冷热探测封闭状态。
pub(crate) fn is_key_attributed_scheduling_skip_reason(reason: &str) -> bool {
    matches!(
        reason.trim(),
        "oauth_invalid"
            | "key_circuit_open"
            | "key_health_score_zero"
            | "key_inactive"
            | "key_quota_exhausted"
            | "account_quota_exhausted"
            | "key_balance_below_minimum"
            | "key_rpm_exhausted"
            | "provider_key_concurrency_limit_reached"
            | "key_model_disabled"
            | "key_model_not_allowed"
            | "key_api_format_disabled"
            | "codex_model_catalog_not_ready"
            | "codex_plan_image_generation_unsupported"
            | "pool_cooldown"
            | "pool_account_blocked"
            | "pool_account_exhausted"
            | "pool_balance_below_minimum"
            | "pool_cost_limit_reached"
            | "pool_key_quota_exhausted"
            | "pool_key_lease_busy"
            | "pool_key_state_unavailable"
            | "pool_score_member_missing"
            | "auth_channel_mismatch"
            | "transport_auth_unavailable"
    )
}

fn canonicalize_error_type(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    for (alias, canonical) in REQUEST_CANDIDATE_ERROR_TYPE_ALIASES {
        if lowered == *alias {
            return Some((*canonical).to_string());
        }
    }
    Some(lowered)
}

fn is_execution_only_error_type(error_type: &str) -> bool {
    matches!(
        error_type,
        "gateway_admission_timeout"
            | "gateway_admission_failed"
            | "connect_timeout"
            | "first_byte_timeout"
            | "read_timeout"
            | "tls_error"
            | "proxy_error"
            | "protocol_error"
            | "local_stream_candidate_watchdog_timeout"
            | "image_sync_total_timeout"
            | "execution_runtime_unavailable"
            | "execution_runtime_stream_read_error"
            | "execution_runtime_stream_chunk_decode_error"
            | "execution_runtime_stream_frame_decode_error"
            | "execution_runtime_stream_rewrite_error"
            | "execution_runtime_stream_rewrite_flush_error"
            | "execution_runtime_sync_json_stream_bridge_error"
            | "stream_missing_terminal_event"
            | "stream_terminal_error"
            | "grok_execution_unavailable"
            | "chatgpt_web_image_execution_unavailable"
            | "windsurf_native_execution_unavailable"
            | "kiro_web_search_mcp_unavailable"
            | "provider_request_body_build_failed"
            | "provider_request_body_missing"
            | "upstream_url_missing"
            | "upstream_response_decode_failed"
            | "upstream_response_too_large"
            | "invalid_provider_success_response"
            | "endpoint_capability_mismatch"
            | "client_delivery_failed"
            | "downstream_disconnect"
            | "local_sync_attempt_aborted"
            | "local_sync_attempt_cancelled"
            | "local_stream_attempt_cancelled"
            | "websocket_cancelled"
            | "cancelled"
    )
}

fn is_generic_upstream_error_type(error_type: &str) -> bool {
    matches!(
        error_type,
        "internal"
            | "upstream4xx"
            | "upstream5xx"
            | "upstream_error"
            | "stream_http_error"
            | "execution_runtime_http_error"
            | "execution_runtime_stream_non_success_status"
            | "api_error"
            | "retryable_upstream_status"
            | "unclassified_error"
    )
}

fn is_safe_upstream_code_candidate(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return false;
    }
    if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    trimmed.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'/')
    })
}

/// 仅从结构化上游 JSON 错误体中提取已知安全错误码，绝不读取 message 等自由文本。
pub(crate) fn extract_structured_upstream_code(body: Option<&Value>) -> Option<String> {
    let body = body?;
    if let Some(error) = body.get("error").and_then(Value::as_object) {
        if let Some(details) = error.get("details").and_then(Value::as_array) {
            for detail in details {
                if let Some(reason) = detail
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| is_safe_upstream_code_candidate(value))
                {
                    return Some(reason.to_string());
                }
            }
        }
        for field in ["code", "type", "status"] {
            if let Some(value) = error
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| is_safe_upstream_code_candidate(value))
            {
                return Some(value.to_string());
            }
        }
    }
    for field in ["code", "type"] {
        if let Some(value) = body
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| is_safe_upstream_code_candidate(value))
        {
            return Some(value.to_string());
        }
    }
    None
}

fn upstream_reason_from_status(status_code: Option<u16>) -> &'static str {
    match status_code {
        Some(401) => "authentication_error",
        Some(402) => "upstream_payment_required",
        Some(403) => "permission_error",
        Some(404) => "not_found_error",
        Some(429) => "rate_limit_error",
        Some(500..=599) => "server_error",
        Some(400..=499) => "invalid_request_error",
        _ => "upstream_http_error",
    }
}

fn normalized_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct AttemptDiagnosticInput<'a> {
    pub key_id: &'a str,
    pub request_id: Option<&'a str>,
    pub endpoint_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub api_format: Option<&'a str>,
    pub status_update: &'a SchedulerRequestCandidateStatusUpdate,
    pub report_context: Option<&'a Value>,
    pub upstream_body: Option<&'a Value>,
    pub failover_classification: Option<&'a str>,
    pub has_quota_exhaustion: bool,
}

/// 从业务候选终态构造 Key 诊断；仅接受 `Failed` 以及执行期并发饱和 `Skipped`。
/// 成功、取消、未使用及非终态返回 `None`。
pub(crate) fn build_attempt_diagnostic_record(
    input: AttemptDiagnosticInput<'_>,
) -> Option<ProviderKeyDiagnosticRecord> {
    let key_id = input.key_id.trim();
    if key_id.is_empty() {
        return None;
    }

    let observed_at_ms = input
        .status_update
        .finished_at_unix_ms
        .unwrap_or_else(current_unix_ms);
    let normalized_error_type = canonicalize_error_type(input.status_update.error_type.as_deref());

    if input.status_update.status == RequestCandidateStatus::Skipped {
        let reason_code = normalized_error_type?;
        if reason_code != "provider_key_concurrency_limit_reached" {
            return None;
        }
        let diagnostic = ProviderKeyDiagnostic {
            observed_at_ms,
            kind: ProviderKeyDiagnosticKind::SchedulingSkip,
            reason_code,
            http_status: None,
            upstream_code: None,
            request_id: normalized_non_empty(input.request_id),
            model: normalized_non_empty(input.model),
            endpoint_id: normalized_non_empty(input.endpoint_id),
            api_format: normalized_non_empty(input.api_format),
        }
        .sanitized()?;
        return Some(ProviderKeyDiagnosticRecord {
            key_id: key_id.to_string(),
            diagnostic,
        });
    }

    if input.status_update.status != RequestCandidateStatus::Failed {
        return None;
    }

    let error_flow = input
        .report_context
        .and_then(|context| context.get("error_flow"))
        .and_then(Value::as_object);
    let error_flow_source = error_flow
        .and_then(|flow| flow.get("source"))
        .and_then(Value::as_str);
    let error_flow_classification = input.failover_classification.or_else(|| {
        error_flow
            .and_then(|flow| flow.get("classification"))
            .and_then(Value::as_str)
    });
    let error_flow_quota_exhaustion = input.has_quota_exhaustion
        || error_flow
            .and_then(|flow| flow.get("quota_exhaustion"))
            .is_some_and(|value| !value.is_null());
    let upstream_response = input
        .report_context
        .and_then(|context| context.get("upstream_response"))
        .and_then(Value::as_object);
    let upstream_response_status = upstream_response
        .and_then(|response| response.get("status_code"))
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());
    let error_flow_status = error_flow
        .and_then(|flow| flow.get("status_code"))
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());

    let is_execution_only = normalized_error_type
        .as_deref()
        .is_some_and(is_execution_only_error_type);

    let candidate_http_status = upstream_response_status
        .or(error_flow_status)
        .or(input.status_update.status_code)
        .filter(|status| (100..=599).contains(status));

    let has_upstream_response_evidence = !is_execution_only
        && (error_flow_source == Some("upstream_response")
            || upstream_response_status.is_some()
            || candidate_http_status.is_some_and(|status| status >= 400));

    let (kind, reason_code, http_status, upstream_code) = if has_upstream_response_evidence {
        let upstream_body = input
            .upstream_body
            .or_else(|| upstream_response.and_then(|response| response.get("body")));
        let upstream_code = extract_structured_upstream_code(upstream_body);
        let reason_code = if let Some(error_type) = normalized_error_type
            .as_deref()
            .filter(|value| !is_generic_upstream_error_type(value))
        {
            error_type.to_string()
        } else if error_flow_quota_exhaustion
            || error_flow_classification == Some("retry_quota_exhausted")
        {
            "retry_quota_exhausted".to_string()
        } else if matches!(
            error_flow_classification,
            Some("stop_context_overflow" | "stop_cyber_policy" | "retry_success_pattern")
        ) {
            error_flow_classification
                .unwrap_or("upstream_http_error")
                .to_string()
        } else if let Some(status) = candidate_http_status.filter(|status| *status >= 400) {
            upstream_reason_from_status(Some(status)).to_string()
        } else if let Some(classification) =
            error_flow_classification.filter(|value| !value.is_empty() && *value != "use_default")
        {
            classification.to_string()
        } else {
            upstream_reason_from_status(candidate_http_status).to_string()
        };
        (
            ProviderKeyDiagnosticKind::UpstreamError,
            reason_code,
            candidate_http_status,
            upstream_code,
        )
    } else {
        let reason_code = normalized_error_type
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "execution_error".to_string());
        (
            ProviderKeyDiagnosticKind::ExecutionError,
            reason_code,
            None,
            None,
        )
    };

    let diagnostic = ProviderKeyDiagnostic {
        observed_at_ms,
        kind,
        reason_code,
        http_status,
        upstream_code,
        request_id: normalized_non_empty(input.request_id),
        model: normalized_non_empty(input.model),
        endpoint_id: normalized_non_empty(input.endpoint_id),
        api_format: normalized_non_empty(input.api_format),
    }
    .sanitized()?;

    Some(ProviderKeyDiagnosticRecord {
        key_id: key_id.to_string(),
        diagnostic,
    })
}

pub(crate) fn build_attempt_diagnostic_for_plan(
    plan: &ExecutionPlan,
    report_context: Option<&Value>,
    status_update: &SchedulerRequestCandidateStatusUpdate,
) -> Option<ProviderKeyDiagnosticRecord> {
    build_attempt_diagnostic_record(AttemptDiagnosticInput {
        key_id: plan.key_id.as_str(),
        request_id: Some(plan.request_id.as_str()),
        endpoint_id: Some(plan.endpoint_id.as_str()),
        model: plan.model_name.as_deref(),
        api_format: Some(plan.provider_api_format.as_str()),
        status_update,
        report_context,
        upstream_body: None,
        failover_classification: None,
        has_quota_exhaustion: false,
    })
}

pub(crate) fn build_scheduling_skip_diagnostic_record(
    key_id: &str,
    reason_code: &str,
    request_id: Option<&str>,
    model: Option<&str>,
    endpoint_id: Option<&str>,
    api_format: Option<&str>,
    observed_at_ms: u64,
) -> Option<ProviderKeyDiagnosticRecord> {
    let key_id = key_id.trim();
    if key_id.is_empty() || !is_key_attributed_scheduling_skip_reason(reason_code) {
        return None;
    }
    let diagnostic = ProviderKeyDiagnostic {
        observed_at_ms,
        kind: ProviderKeyDiagnosticKind::SchedulingSkip,
        reason_code: reason_code.trim().to_string(),
        http_status: None,
        upstream_code: None,
        request_id: normalized_non_empty(request_id),
        model: normalized_non_empty(model),
        endpoint_id: normalized_non_empty(endpoint_id),
        api_format: normalized_non_empty(api_format),
    }
    .sanitized()?;
    Some(ProviderKeyDiagnosticRecord {
        key_id: key_id.to_string(),
        diagnostic,
    })
}

pub(crate) fn build_scheduling_skip_diagnostic_from_skipped_candidate(
    skipped: &SkippedLocalExecutionCandidate,
    request_id: Option<&str>,
    requested_model: Option<&str>,
    observed_at_ms: u64,
) -> Option<ProviderKeyDiagnosticRecord> {
    let is_pool_group_summary = skipped
        .extra_data
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|object| object.get("pool_group_exhaustion"))
        .is_some_and(Value::is_object);
    if is_pool_group_summary {
        return None;
    }
    let model = normalized_non_empty(requested_model)
        .or_else(|| {
            normalized_non_empty(Some(
                skipped.candidate.selected_provider_model_name.as_str(),
            ))
        })
        .or_else(|| normalized_non_empty(Some(skipped.candidate.global_model_name.as_str())));
    build_scheduling_skip_diagnostic_record(
        skipped.candidate.key_id.as_str(),
        skipped.skip_reason,
        request_id,
        model.as_deref(),
        Some(skipped.candidate.endpoint_id.as_str()),
        Some(skipped.candidate.endpoint_api_format.as_str()),
        observed_at_ms,
    )
}

/// 批量旁路持久化 Key 诊断：同批同 Key 只留最新，写入失败只记日志，绝不影响业务请求。
pub(crate) async fn record_provider_key_diagnostics(
    state: &AppState,
    records: &[ProviderKeyDiagnosticRecord],
    operation: &'static str,
) {
    let coalesced = coalesce_provider_key_diagnostics(records);
    if coalesced.is_empty() {
        return;
    }
    if let Err(err) = state.data.upsert_provider_key_diagnostics(&coalesced).await {
        let key_ids = coalesced
            .iter()
            .map(|record| record.key_id.as_str())
            .collect::<Vec<_>>();
        warn!(
            event_name = "provider_key_diagnostic_write_failed",
            log_type = "ops",
            operation,
            key_ids = ?key_ids,
            error = ?err,
            "gateway failed to persist provider key diagnostics"
        );
    }
}

pub(crate) async fn record_provider_key_diagnostic(
    state: &AppState,
    record: ProviderKeyDiagnosticRecord,
    operation: &'static str,
) {
    record_provider_key_diagnostics(state, std::slice::from_ref(&record), operation).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn failed_update(
        status_code: Option<u16>,
        error_type: Option<&str>,
        error_message: Option<&str>,
    ) -> SchedulerRequestCandidateStatusUpdate {
        SchedulerRequestCandidateStatusUpdate {
            status: RequestCandidateStatus::Failed,
            status_code,
            error_type: error_type.map(str::to_string),
            error_message: error_message.map(str::to_string),
            latency_ms: Some(120),
            started_at_unix_ms: Some(1_700_000_000_000),
            finished_at_unix_ms: Some(1_700_000_000_120),
        }
    }

    #[test]
    fn attempt_failure_classifies_upstream_429_structured_code_without_leaking_body() {
        let status_update = failed_update(
            Some(429),
            Some("rate_limit"),
            Some("Authorization: Bearer sk-secret-raw-token exhausted"),
        );
        let upstream_body = json!({
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": "secret raw message should never be persisted",
                "details": [{
                    "reason": "INSUFFICIENT_G1_CREDITS_BALANCE"
                }]
            }
        });
        let record = build_attempt_diagnostic_record(AttemptDiagnosticInput {
            key_id: "key-ag-1",
            request_id: Some("req-429"),
            endpoint_id: Some("ep-1"),
            model: Some("gemini-4-neon"),
            api_format: Some("gemini"),
            status_update: &status_update,
            report_context: None,
            upstream_body: Some(&upstream_body),
            failover_classification: Some("retry_quota_exhausted"),
            has_quota_exhaustion: true,
        })
        .expect("upstream 429 should emit diagnostic");

        assert_eq!(record.key_id, "key-ag-1");
        assert_eq!(
            record.diagnostic.kind,
            ProviderKeyDiagnosticKind::UpstreamError
        );
        assert_eq!(record.diagnostic.reason_code, "rate_limit");
        assert_eq!(
            record.diagnostic.upstream_code.as_deref(),
            Some("INSUFFICIENT_G1_CREDITS_BALANCE")
        );
        assert_eq!(record.diagnostic.http_status, Some(429));
        assert_eq!(record.diagnostic.request_id.as_deref(), Some("req-429"));
        let serialized = serde_json::to_string(&record.diagnostic).expect("serialize");
        assert!(!serialized.contains("sk-secret-raw-token"));
        assert!(!serialized.contains("secret raw message"));
    }

    #[test]
    fn attempt_failure_keeps_stream_terminal_and_transport_errors_as_execution_error() {
        let stream_terminal = failed_update(Some(200), Some("stream_terminal_error"), None);
        let record = build_attempt_diagnostic_record(AttemptDiagnosticInput {
            key_id: "key-stream-1",
            request_id: Some("req-stream-1"),
            endpoint_id: Some("ep-1"),
            model: Some("claude-sonnet"),
            api_format: Some("anthropic"),
            status_update: &stream_terminal,
            report_context: None,
            upstream_body: None,
            failover_classification: None,
            has_quota_exhaustion: false,
        })
        .expect("stream terminal error should emit diagnostic");
        assert_eq!(
            record.diagnostic.kind,
            ProviderKeyDiagnosticKind::ExecutionError
        );
        assert_eq!(record.diagnostic.reason_code, "stream_terminal_error");
        assert_eq!(record.diagnostic.http_status, None);

        let timeout = failed_update(None, Some("request_timeout"), None);
        let record = build_attempt_diagnostic_record(AttemptDiagnosticInput {
            key_id: "key-timeout-1",
            request_id: Some("req-timeout-1"),
            endpoint_id: None,
            model: None,
            api_format: None,
            status_update: &timeout,
            report_context: None,
            upstream_body: None,
            failover_classification: None,
            has_quota_exhaustion: false,
        })
        .expect("timeout should emit diagnostic");
        assert_eq!(
            record.diagnostic.kind,
            ProviderKeyDiagnosticKind::ExecutionError
        );
        assert_eq!(record.diagnostic.reason_code, "request_timeout");
        assert_eq!(record.diagnostic.http_status, None);
    }

    #[test]
    fn scheduling_skip_filters_non_key_and_transient_reasons_and_keeps_key_reasons() {
        for excluded in [
            "priority_deferred",
            "routing_profile_disallowed_key",
            "pool_group_exhausted",
            "pool_active_probe_sealed",
            "pool_concurrency_limited",
            "provider_inactive",
            "endpoint_inactive",
            "capability_mismatch",
        ] {
            assert!(
                build_scheduling_skip_diagnostic_record(
                    "key-1",
                    excluded,
                    Some("req-1"),
                    Some("gpt-5"),
                    Some("ep-1"),
                    Some("openai"),
                    1_700_000_000_000,
                )
                .is_none(),
                "{excluded} should not be written as a key diagnostic"
            );
        }

        for included in [
            "oauth_invalid",
            "pool_cooldown",
            "pool_account_exhausted",
            "pool_score_member_missing",
            "key_model_disabled",
            "key_rpm_exhausted",
            "key_circuit_open",
        ] {
            let record = build_scheduling_skip_diagnostic_record(
                "key-1",
                included,
                Some("req-1"),
                Some("gpt-5"),
                Some("ep-1"),
                Some("openai"),
                1_700_000_000_000,
            )
            .unwrap_or_else(|| panic!("{included} should produce key diagnostic"));
            assert_eq!(
                record.diagnostic.kind,
                ProviderKeyDiagnosticKind::SchedulingSkip
            );
            assert_eq!(record.diagnostic.reason_code, included);
            assert_eq!(record.diagnostic.http_status, None);
            assert_eq!(record.diagnostic.upstream_code, None);
        }
    }
}

use aether_contracts::ExecutionPlan;
use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::AppState;

mod adaptive;
mod antigravity_model_quota;
mod antigravity_pool_pause;
mod attempt;
mod classifier;
mod codex_cookie_jar;
mod codex_cyber_exclusion;
mod codex_jitter;
mod codex_quota_breaker;
mod codex_risk_breaker;
mod effects;
mod health;
mod oauth_error;
mod policy;
mod pool_error_protection;
mod recovery;
mod report_effects;

pub(crate) use self::adaptive::{
    project_local_adaptive_rate_limit, project_local_adaptive_success,
    LocalAdaptiveRateLimitProjection, LocalAdaptiveSuccessProjection,
};
pub(crate) use self::antigravity_model_quota::{
    antigravity_account_generation, antigravity_capture_subset, antigravity_key_account_generation,
    antigravity_model_quota_blocked_many_with_auth_configs,
    antigravity_model_quota_deadline_unix_secs, antigravity_positive_quota_models,
    antigravity_quota_model_names, antigravity_quota_upstream_model,
    capture_antigravity_model_quota_records, capture_antigravity_model_quota_refresh,
    classify_antigravity_model_quota_exhaustion, clear_captured_antigravity_model_quota_records,
    reconcile_antigravity_model_quota_refresh,
    record_antigravity_model_quota_exhaustion_with_auth_config, AntigravityModelQuotaCandidate,
    AntigravityModelQuotaEvidence, AntigravityModelQuotaRefreshCapture,
};
pub(crate) use self::antigravity_pool_pause::{
    antigravity_pool_pause_blocks_plan, antigravity_pool_pause_stops_failover,
    antigravity_tos_violation_response, clear_antigravity_pool_pause,
};
pub(crate) use self::attempt::{
    attempt_identity_from_report_context, insert_pool_key_lease_report_context_fields,
    local_execution_candidate_metadata_from_report_context, next_same_key_retry_attempt,
    next_same_key_retry_index, ExecutionAttemptIdentity, LocalExecutionCandidateMetadata,
    POOL_KEY_RETRY_INDEX_STRIDE, ROUTING_POOL_POLICY_OVERRIDE_REPORT_FIELD,
    SCHEDULER_AFFINITY_EPOCH_REPORT_FIELD,
};
pub(crate) use self::classifier::{
    classify_anthropic_failure_disposition, classify_failure_disposition, classify_local_failover,
    classify_local_transport_error, failure_disposition_from_local_classification,
    is_codex_cloudflare_challenge, is_codex_cloudflare_empty_404,
    local_error_response_has_cyber_policy_code, local_failover_error_message,
    local_quota_exhaustion_error_code, FailureDisposition, FailureRetryAction, FailureScope,
    FailureTokenAction, LocalFailoverClassification, LocalFailoverInput,
    LocalQuotaExhaustionConfidence, LocalQuotaExhaustionEvidence,
    LocalTransportFailoverClassification,
};
pub(crate) use self::codex_cookie_jar::{
    evict_codex_cf_clearance_cookie, record_codex_response_set_cookies,
    resolve_codex_outbound_cookie_header,
};
pub(crate) use self::codex_cyber_exclusion::{
    clear_codex_cyber_policy_session_exclusions, codex_cyber_policy_blocks_candidate,
    codex_cyber_session_hash_for_client_session, log_codex_cyber_policy_exclusion_error,
    record_codex_cyber_policy_session_exclusion, CODEX_CYBER_SESSION_HASH_REPORT_FIELD,
};
pub(crate) use self::codex_jitter::{
    codex_same_key_retry_jitter, periodic_refresh_jitter, random_jitter_sample,
};
pub(crate) use self::codex_quota_breaker::{
    clear_codex_quota_breaker_after_refresh, codex_account_id_from_headers,
    codex_model_quota_exhaustion_reset_at, codex_quota_breaker_blocks_candidate,
    codex_quota_exhaustion_reset_at, codex_subscription_sharing_error,
    codex_subscription_sharing_metadata, codex_subscription_sharing_status,
    codex_subscription_sharing_terminal, install_codex_quota_exhaustion_breaker,
    log_codex_quota_breaker_check_failure, log_codex_quota_breaker_install_failure,
};
pub(crate) use self::codex_risk_breaker::{
    clear_codex_risk_breaker_on_success, codex_risk_breaker_blocks_candidate,
    log_codex_risk_breaker_error, record_codex_cloudflare_challenge,
    record_codex_cloudflare_empty_404,
};
pub(crate) use self::effects::{
    apply_local_execution_effect, apply_local_stream_failure_effects,
    apply_local_stream_success_effects, release_local_pool_key_lease,
    release_pool_key_lease_from_report_context, spawn_local_oauth_success_effect,
    LocalAdaptiveRateLimitEffect, LocalAdaptiveSuccessEffect, LocalAttemptFailureEffect,
    LocalExecutionEffect, LocalExecutionEffectContext, LocalHealthFailureEffect,
    LocalHealthSuccessEffect, LocalOAuthInvalidationEffect, LocalOAuthSuccessEffect,
    LocalPoolErrorEffect, LocalSchedulingStateEffect, LocalStreamFailureEffect,
};
pub(crate) use self::health::{
    project_local_failure_health, project_local_key_circuit_closed,
    project_local_key_circuit_failure, project_local_success_health,
};
pub(crate) use self::oauth_error::{
    oauth_status_may_be_invalid, oauth_status_proves_access_token_invalid,
};
pub(crate) use self::policy::{
    append_local_failover_policy_to_value, codex_cyber_flag_passthrough_enabled,
    local_failover_policy_from_report_context, local_failover_policy_from_transport,
    resolve_local_failover_policy, responses_websocket_adapter,
    routing_execution_policy_from_report_context, LocalFailoverPolicy, LocalFailoverRegexRule,
    ResponsesWebSocketAdapter, PROVIDER_KEY_CREDENTIAL_FINGERPRINT_REPORT_FIELD,
    RESPONSES_WEBSOCKET_CONFIG_KEY, ROUTING_EXECUTION_POLICY_REPORT_FIELD,
};
pub(crate) use self::pool_error_protection::{
    clear_pool_error_freeze, evaluate_and_freeze_pool_error_protection,
    log_pool_error_protection_error, pool_error_freeze_blocks_candidate,
    run_pool_error_freeze_recovery_once,
};
pub(crate) use self::recovery::{
    analyze_local_failover, analyze_local_transport_error, apply_provider_failure_disposition,
    recover_local_failover_decision, LocalFailoverAnalysis, LocalFailoverDecision,
    LocalTransportFailoverAnalysis,
};
#[cfg(test)]
pub(crate) use self::report_effects::clear_local_report_effect_caches_for_tests;
pub(crate) use self::report_effects::{
    apply_local_report_effect, store_local_gemini_file_mapping,
    sync_codex_quota_from_429_response_headers, sync_codex_websocket_quota_metadata,
    LocalReportEffect,
};

pub(crate) async fn resolve_local_failover_analysis_for_attempt(
    state: &AppState,
    plan: &ExecutionPlan,
    report_context: Option<&serde_json::Value>,
    status_code: u16,
    response_text: Option<&str>,
    response_headers: Option<&std::collections::BTreeMap<String, String>>,
) -> LocalFailoverAnalysis {
    if attempt_identity_from_report_context(report_context).is_none() {
        return LocalFailoverAnalysis::use_default();
    }

    let policy = resolve_local_failover_policy(state, plan, report_context).await;
    let input = LocalFailoverInput::new(status_code, response_text).with_quota_reset_deadline(
        response_headers.is_some_and(local_quota_reset_deadline_header_present),
    );
    if policy.provider_type.trim().eq_ignore_ascii_case("codex")
        && !policy.stop_cyber_policy_errors
        && status_code >= 400
        && local_error_response_has_cyber_policy_code(response_text)
    {
        if let Err(error) =
            record_codex_cyber_policy_session_exclusion(state, report_context, plan.key_id.as_str())
                .await
        {
            log_codex_cyber_policy_exclusion_error("record", &error);
        }
    }

    let analysis = analyze_local_failover(&policy, input);
    apply_provider_failure_disposition(&plan.provider_api_format, status_code, analysis)
}

fn local_quota_reset_deadline_header_present(
    headers: &std::collections::BTreeMap<String, String>,
) -> bool {
    headers.iter().any(|(name, value)| {
        let reset_header = matches!(
            name.trim().to_ascii_lowercase().as_str(),
            "retry-after"
                | "ratelimit-reset"
                | "x-ratelimit-reset"
                | "x-ratelimit-reset-after"
                | "x-ratelimit-reset-requests"
                | "x-ratelimit-reset-tokens"
                | "x-quota-reset"
                | "x-quota-reset-at"
                | "x-quota-reset-seconds"
        );
        let value = value.trim();
        reset_header && !value.is_empty() && value != "0"
    })
}

pub(crate) async fn resolve_local_failover_decision_for_attempt(
    state: &AppState,
    plan: &ExecutionPlan,
    report_context: Option<&serde_json::Value>,
    status_code: u16,
    response_text: Option<&str>,
) -> LocalFailoverDecision {
    resolve_local_failover_analysis_for_attempt(
        state,
        plan,
        report_context,
        status_code,
        response_text,
        None,
    )
    .await
    .decision
}

pub(crate) async fn resolve_local_transport_failover_analysis_for_attempt(
    state: &AppState,
    plan: &ExecutionPlan,
    report_context: Option<&serde_json::Value>,
) -> LocalTransportFailoverAnalysis {
    let policy = resolve_local_failover_policy(state, plan, report_context).await;
    analyze_local_transport_error(&policy)
}

pub(crate) fn build_local_error_flow_metadata(
    status_code: u16,
    response_text: Option<&str>,
    analysis: LocalFailoverAnalysis,
) -> Value {
    let safe_to_expose = matches!(
        analysis.classification,
        LocalFailoverClassification::StopStatusCode
            | LocalFailoverClassification::StopErrorPattern
            | LocalFailoverClassification::StopExecutionError
            | LocalFailoverClassification::StopCyberPolicy
            | LocalFailoverClassification::StopContextOverflow
    );
    let propagation = match analysis.decision {
        LocalFailoverDecision::RetryNextCandidate => "suppressed",
        LocalFailoverDecision::StopLocalFailover if safe_to_expose => "converted",
        LocalFailoverDecision::StopLocalFailover => "suppressed",
        LocalFailoverDecision::UseDefault if status_code >= 400 => "passthrough",
        LocalFailoverDecision::UseDefault => "none",
    };
    let quota_exhaustion = analysis.quota_exhaustion.map(|evidence| {
        json!({
            "source": evidence.source.as_str(),
            "confidence": evidence.confidence.as_str(),
            "failure_scope": "credential",
        })
    });
    json!({
        "stage": "candidate",
        "source": "upstream_response",
        "status_code": status_code,
        "classification": analysis.classification.as_str(),
        "decision": analysis.decision.as_str(),
        "retryable": matches!(analysis.decision, LocalFailoverDecision::RetryNextCandidate),
        "safe_to_expose": safe_to_expose,
        "propagation": propagation,
        "message": local_failover_error_message(response_text),
        "quota_exhaustion": quota_exhaustion,
    })
}

pub(crate) fn with_error_flow_report_context(
    report_context: Option<&Value>,
    error_flow: Value,
) -> Option<Value> {
    let mut object = report_context?.as_object()?.clone();
    if !object.contains_key("analytics_failure")
        && error_flow.get("source").and_then(Value::as_str) == Some("upstream_response")
        && error_flow
            .get("status_code")
            .and_then(Value::as_u64)
            .is_some_and(|status| status >= 400)
    {
        object.insert("analytics_failure".into(), json!({
            "origin": "upstream", "stage": "response", "reason": "upstream_response_error", "schema_version": 1,
        }));
    }
    object.insert("error_flow".to_string(), error_flow);
    Some(Value::Object(object))
}

pub(crate) fn with_upstream_response_report_context(
    report_context: Option<&Value>,
    status_code: u16,
    headers: Option<&std::collections::BTreeMap<String, String>>,
    body: Option<&Value>,
    body_ref: Option<&str>,
    body_state: Option<&str>,
) -> Option<Value> {
    let mut object = report_context?.as_object()?.clone();
    let mut upstream_response = serde_json::Map::new();
    upstream_response.insert("status_code".to_string(), json!(status_code));
    if let Some(headers) = headers {
        upstream_response.insert("headers".to_string(), trace_headers_to_json(headers));
    }
    if let Some(body) = body {
        upstream_response.insert("body".to_string(), body.clone());
    }
    if let Some(body_ref) = body_ref {
        upstream_response.insert("body_ref".to_string(), json!(body_ref));
    }
    if let Some(body_state) = body_state {
        upstream_response.insert("body_state".to_string(), json!(body_state));
    }
    object.insert(
        "upstream_response".to_string(),
        Value::Object(upstream_response),
    );
    Some(Value::Object(object))
}

pub(crate) fn trace_upstream_response_body(
    body_json: Option<&Value>,
    body_bytes: &[u8],
) -> Option<Value> {
    if let Some(body_json) = body_json {
        return Some(limit_trace_upstream_response_body_json(body_json));
    }

    if body_bytes.is_empty() {
        return None;
    }

    if let Ok(text) = std::str::from_utf8(body_bytes) {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if let Ok(json_body) = serde_json::from_str::<Value>(text) {
            return Some(limit_trace_upstream_response_body_json(&json_body));
        }
        return Some(Value::String(limit_trace_upstream_response_text(text)));
    }

    Some(json!({
        "encoding": "base64",
        "data": base64::engine::general_purpose::STANDARD.encode(
            &body_bytes[..body_bytes.len().min(crate::MAX_ERROR_BODY_BYTES)]
        ),
        "truncated": body_bytes.len() > crate::MAX_ERROR_BODY_BYTES,
    }))
}

fn limit_trace_upstream_response_body_json(body_json: &Value) -> Value {
    let Ok(serialized) = serde_json::to_vec(body_json) else {
        return body_json.clone();
    };
    if serialized.len() <= crate::MAX_ERROR_BODY_BYTES {
        return body_json.clone();
    }
    Value::String(limit_trace_upstream_response_text(
        String::from_utf8_lossy(&serialized).as_ref(),
    ))
}

fn limit_trace_upstream_response_text(text: &str) -> String {
    let mut bytes = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let len = ch.len_utf8();
        if bytes + len > crate::MAX_ERROR_BODY_BYTES {
            out.push_str("...[truncated]");
            return out;
        }
        bytes += len;
        out.push(ch);
    }
    out
}

fn trace_headers_to_json(headers: &std::collections::BTreeMap<String, String>) -> Value {
    Value::Object(Map::from_iter(headers.iter().map(|(key, value)| {
        (
            key.clone(),
            Value::String(mask_trace_header_value(key, value)),
        )
    })))
}

fn mask_trace_header_value(name: &str, value: &str) -> String {
    if !trace_header_is_sensitive(name) {
        return value.to_string();
    }
    if value.len() <= 8 {
        return "****".to_string();
    }
    let prefix = value.chars().take(4).collect::<String>();
    let suffix = value
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    format!("{prefix}****{suffix}")
}

fn trace_header_is_sensitive(name: &str) -> bool {
    [
        "authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "cookie",
        "set-cookie",
        "proxy-authorization",
    ]
    .iter()
    .any(|candidate| name.trim().eq_ignore_ascii_case(candidate))
}

#[cfg(test)]
mod tests {
    use super::mask_trace_header_value;

    #[test]
    fn sensitive_header_masking_is_safe_for_unicode_values() {
        let masked = mask_trace_header_value("authorization", "令牌值-абвгдеж");
        assert!(masked.starts_with("令牌值-"));
        assert!(masked.contains("****"));
        assert!(masked.ends_with("гдеж"));
    }

    #[test]
    fn sensitive_header_masking_preserves_ascii_shape() {
        assert_eq!(
            mask_trace_header_value("x-api-key", "abcdefghijk"),
            "abcd****hijk"
        );
    }
}

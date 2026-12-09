use aether_contracts::{
    ExecutionError, ExecutionErrorKind, ExecutionPhase, ExecutionPlan, ExecutionResult,
};
use serde_json::Value;

use crate::orchestration::{
    apply_provider_failure_disposition, resolve_local_failover_analysis_for_attempt,
    LocalFailoverAnalysis, LocalFailoverClassification, LocalFailoverDecision,
};
use crate::AppState;

fn sync_plan_kind_disables_local_candidate_failover(plan_kind: &str) -> bool {
    matches!(
        plan_kind,
        "openai_video_delete_sync" | "openai_video_cancel_sync" | "gemini_video_cancel_sync"
    )
}

pub(super) fn openai_image_success_disables_local_success_failover(
    plan: &ExecutionPlan,
    status_code: u16,
) -> bool {
    status_code == 200
        && plan
            .provider_api_format
            .eq_ignore_ascii_case("openai:image")
}

/// Identifies execution errors that do not represent an authoritative
/// upstream HTTP terminal. These errors must not advance or clear quota
/// evidence even when a remote executor wrapped them in an ExecutionResult.
pub(crate) fn execution_error_is_transport(error: &ExecutionError) -> bool {
    if error.upstream_status.is_some() {
        return false;
    }
    let explicit_transport_kind = matches!(
        error.kind,
        ExecutionErrorKind::ConnectTimeout
            | ExecutionErrorKind::FirstByteTimeout
            | ExecutionErrorKind::ReadTimeout
            | ExecutionErrorKind::TlsError
            | ExecutionErrorKind::ProxyError
            | ExecutionErrorKind::ProtocolError
    );
    let retryable_internal_transport_phase = matches!(error.kind, ExecutionErrorKind::Internal)
        && (error.retryable || error.failover_recommended)
        && matches!(
            error.phase,
            ExecutionPhase::Connect
                | ExecutionPhase::Handshake
                | ExecutionPhase::Write
                | ExecutionPhase::FirstByte
                | ExecutionPhase::StreamRead
        );
    explicit_transport_kind || retryable_internal_transport_phase
}

pub(crate) async fn should_retry_next_local_candidate_sync(
    state: &AppState,
    plan: &ExecutionPlan,
    plan_kind: &str,
    report_context: Option<&serde_json::Value>,
    result: &ExecutionResult,
    response_text: Option<&str>,
) -> bool {
    matches!(
        analyze_local_candidate_failover_sync(
            state,
            plan,
            plan_kind,
            report_context,
            result,
            response_text,
            &result.headers,
        )
        .await
        .decision,
        LocalFailoverDecision::RetryNextCandidate
    )
}

pub(crate) async fn analyze_local_candidate_failover_sync(
    state: &AppState,
    plan: &ExecutionPlan,
    plan_kind: &str,
    report_context: Option<&serde_json::Value>,
    result: &ExecutionResult,
    response_text: Option<&str>,
    response_headers: &std::collections::BTreeMap<String, String>,
) -> LocalFailoverAnalysis {
    let mut analysis = resolve_local_failover_analysis_for_attempt(
        state,
        plan,
        report_context,
        result.status_code,
        response_text,
        Some(response_headers),
    )
    .await;
    if result
        .error
        .as_ref()
        .is_some_and(execution_error_is_transport)
    {
        analysis.quota_exhaustion = None;
        analysis.antigravity_model_quota_exhaustion = None;
        if matches!(
            analysis.classification,
            LocalFailoverClassification::RetryQuotaExhausted
        ) {
            analysis = apply_provider_failure_disposition(
                &plan.provider_api_format,
                result.status_code,
                LocalFailoverAnalysis {
                    classification: LocalFailoverClassification::RetryUpstreamFailure,
                    decision: LocalFailoverDecision::RetryNextCandidate,
                    quota_exhaustion: None,
                    antigravity_model_quota_exhaustion: None,
                },
            );
        }
    }

    if let Some(error) = result.error.as_ref() {
        if !error.retryable
            && !error.failover_recommended
            && !analysis
                .quota_exhaustion
                .is_some_and(|quota| quota.is_codex_subscription_sharing())
        {
            // A generic non-retryable upstream 400 cannot override a confirmed resettable
            // Codex sharing limit. Other explicit execution errors retain their stop behavior.
            return LocalFailoverAnalysis {
                classification: LocalFailoverClassification::StopExecutionError,
                decision: LocalFailoverDecision::StopLocalFailover,
                quota_exhaustion: analysis.quota_exhaustion,
                antigravity_model_quota_exhaustion: analysis.antigravity_model_quota_exhaustion,
            };
        }
    }

    if sync_plan_kind_disables_local_candidate_failover(plan_kind) {
        // Mutating cancel/delete operations must never be replayed on another
        // credential. Preserve quota evidence for scheduling, while the
        // request-level terminal rule remains authoritative.
        return if analysis.quota_exhaustion.is_some()
            || analysis.antigravity_model_quota_exhaustion.is_some()
        {
            LocalFailoverAnalysis {
                decision: LocalFailoverDecision::StopLocalFailover,
                ..analysis
            }
        } else {
            LocalFailoverAnalysis::use_default()
        };
    }

    if openai_image_success_disables_local_success_failover(plan, result.status_code) {
        // The image special case suppresses ordinary success-pattern failover;
        // an explicit quota error package still rotates the credential.
        return if analysis.quota_exhaustion.is_some() {
            analysis
        } else {
            LocalFailoverAnalysis::use_default()
        };
    }

    analysis
}

pub(crate) async fn should_stop_local_candidate_failover_sync(
    state: &AppState,
    plan: &ExecutionPlan,
    plan_kind: &str,
    report_context: Option<&serde_json::Value>,
    result: &ExecutionResult,
    response_text: Option<&str>,
) -> bool {
    matches!(
        analyze_local_candidate_failover_sync(
            state,
            plan,
            plan_kind,
            report_context,
            result,
            response_text,
            &result.headers,
        )
        .await,
        LocalFailoverAnalysis {
            decision: LocalFailoverDecision::StopLocalFailover,
            ..
        }
    )
}

/// 判断同步响应是否需回退到控制面最终化；成功 Responses 的 `error:null` 不算错误。
pub(crate) fn should_fallback_to_control_sync(
    plan_kind: &str,
    result: &ExecutionResult,
    body_json: Option<&serde_json::Value>,
    has_body_bytes: bool,
    explicit_finalize: bool,
    mapped_error_finalize: bool,
) -> bool {
    if explicit_finalize
        && matches!(
            plan_kind,
            "openai_video_delete_sync" | "openai_video_cancel_sync" | "gemini_video_cancel_sync"
        )
    {
        return false;
    }

    if !matches!(
        plan_kind,
        "openai_video_create_sync"
            | "openai_video_remix_sync"
            | "gemini_video_create_sync"
            | "openai_chat_sync"
            | "openai_responses_sync"
            | "openai_responses_compact_sync"
            | "claude_chat_sync"
            | "gemini_chat_sync"
            | "gemini_count_tokens_sync"
            | "claude_cli_sync"
            | "gemini_cli_sync"
    ) {
        return false;
    }

    if explicit_finalize {
        return result.status_code < 400 && body_json.is_none() && !has_body_bytes;
    }

    if mapped_error_finalize {
        return false;
    }

    if result.status_code >= 400 {
        return true;
    }

    let Some(body_json) = body_json else {
        return true;
    };

    sync_body_has_embedded_error(Some(body_json))
}

/// 识别成功 HTTP 状态内的结构化错误标记；只把非空 error、failed 或 error 类型视为失败。
fn sync_body_has_embedded_error(body_json: Option<&serde_json::Value>) -> bool {
    let Some(object) = body_json.and_then(serde_json::Value::as_object) else {
        return false;
    };

    object.get("error").is_some_and(|error| !error.is_null())
        || object.get("status").and_then(serde_json::Value::as_str) == Some("failed")
        || object
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| value == "error")
}

pub(crate) fn should_finalize_sync_response(report_kind: Option<&str>) -> bool {
    report_kind.is_some_and(|kind| kind.ends_with("_finalize"))
}

/// 为 HTTP 错误或内嵌错误选择同步错误最终化种类，正常成功体返回 None。
pub(crate) fn resolve_core_sync_error_finalize_report_kind(
    plan_kind: &str,
    result: &ExecutionResult,
    body_json: Option<&serde_json::Value>,
) -> Option<String> {
    let has_embedded_error = sync_body_has_embedded_error(body_json);
    if result.status_code < 400 && !has_embedded_error {
        return None;
    }

    let report_kind = match plan_kind {
        "openai_chat_sync" => "openai_chat_sync_finalize",
        "openai_responses_sync" => "openai_responses_sync_finalize",
        "openai_memories_sync" => "openai_memories_sync_finalize",
        "openai_responses_compact_sync" => "openai_responses_compact_sync_finalize",
        "claude_chat_sync" => "claude_chat_sync_finalize",
        "gemini_chat_sync" => "gemini_chat_sync_finalize",
        "gemini_count_tokens_sync" => "gemini_chat_sync_finalize",
        "gemini_interactions_sync" => "gemini_interactions_sync_finalize",
        "claude_cli_sync" => "claude_cli_sync_finalize",
        "gemini_cli_sync" => "gemini_cli_sync_finalize",
        _ => return None,
    };

    Some(report_kind.to_string())
}

pub(crate) async fn should_retry_next_local_candidate_stream(
    state: &AppState,
    plan: &ExecutionPlan,
    _plan_kind: &str,
    report_context: Option<&serde_json::Value>,
    status_code: u16,
    response_text: Option<&str>,
) -> bool {
    matches!(
        resolve_local_candidate_failover_analysis_stream(
            state,
            plan,
            report_context,
            status_code,
            response_text,
            None,
        )
        .await,
        LocalFailoverAnalysis {
            decision: LocalFailoverDecision::RetryNextCandidate,
            ..
        }
    )
}

pub(crate) async fn should_stop_local_candidate_failover_stream(
    state: &AppState,
    plan: &ExecutionPlan,
    _plan_kind: &str,
    report_context: Option<&serde_json::Value>,
    status_code: u16,
    response_text: Option<&str>,
) -> bool {
    matches!(
        resolve_local_candidate_failover_analysis_stream(
            state,
            plan,
            report_context,
            status_code,
            response_text,
            None,
        )
        .await,
        LocalFailoverAnalysis {
            decision: LocalFailoverDecision::StopLocalFailover,
            ..
        }
    )
}

pub(crate) async fn resolve_local_candidate_failover_analysis_stream(
    state: &AppState,
    plan: &ExecutionPlan,
    report_context: Option<&serde_json::Value>,
    status_code: u16,
    response_text: Option<&str>,
    response_headers: Option<&std::collections::BTreeMap<String, String>>,
) -> LocalFailoverAnalysis {
    let analysis = resolve_local_failover_analysis_for_attempt(
        state,
        plan,
        report_context,
        status_code,
        response_text,
        response_headers,
    )
    .await;
    if openai_image_success_disables_local_success_failover(plan, status_code)
        && analysis.quota_exhaustion.is_none()
    {
        LocalFailoverAnalysis::use_default()
    } else {
        analysis
    }
}

pub(crate) async fn resolve_local_candidate_failover_decision_stream(
    state: &AppState,
    plan: &ExecutionPlan,
    report_context: Option<&serde_json::Value>,
    status_code: u16,
    response_text: Option<&str>,
) -> LocalFailoverDecision {
    resolve_local_candidate_failover_analysis_stream(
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

pub(crate) fn local_failover_response_text(
    body_json: Option<&serde_json::Value>,
    body_bytes: &[u8],
    fallback_text: Option<&str>,
) -> Option<String> {
    if let Some(body_json) = body_json {
        return serde_json::to_string(body_json).ok();
    }
    if !body_bytes.is_empty() {
        return Some(String::from_utf8_lossy(body_bytes).into_owned());
    }
    fallback_text
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn should_fallback_to_control_stream(
    plan_kind: &str,
    status_code: u16,
    mapped_error_finalize: bool,
) -> bool {
    if mapped_error_finalize {
        return false;
    }

    matches!(
        plan_kind,
        "openai_chat_stream"
            | "claude_chat_stream"
            | "gemini_chat_stream"
            | "openai_responses_stream"
            | "openai_responses_compact_stream"
            | "claude_cli_stream"
            | "gemini_cli_stream"
    ) && status_code >= 400
}

pub(crate) fn resolve_core_stream_error_finalize_report_kind(
    plan_kind: &str,
    status_code: u16,
) -> Option<String> {
    if status_code < 400 {
        return None;
    }

    let report_kind = match plan_kind {
        "openai_chat_stream" => "openai_chat_sync_finalize",
        "claude_chat_stream" => "claude_chat_sync_finalize",
        "gemini_chat_stream" => "gemini_chat_sync_finalize",
        "gemini_interactions_stream" => "gemini_interactions_sync_finalize",
        "openai_responses_stream" => "openai_responses_sync_finalize",
        "openai_responses_compact_stream" => "openai_responses_compact_sync_finalize",
        "claude_cli_stream" => "claude_cli_sync_finalize",
        "gemini_cli_stream" => "gemini_cli_sync_finalize",
        _ => return None,
    };

    Some(report_kind.to_string())
}

pub(crate) fn resolve_core_stream_direct_finalize_report_kind(plan_kind: &str) -> Option<String> {
    let report_kind = match plan_kind {
        "openai_chat_stream" => "openai_chat_sync_finalize",
        "openai_image_stream" => "openai_image_sync_finalize",
        "claude_chat_stream" => "claude_chat_sync_finalize",
        "gemini_chat_stream" => "gemini_chat_sync_finalize",
        "gemini_interactions_stream" => "gemini_interactions_sync_finalize",
        "openai_responses_stream" => "openai_responses_sync_finalize",
        "openai_responses_compact_stream" => "openai_responses_compact_sync_finalize",
        "claude_cli_stream" => "claude_cli_sync_finalize",
        "gemini_cli_stream" => "gemini_cli_sync_finalize",
        _ => return None,
    };

    Some(report_kind.to_string())
}

#[cfg(test)]
mod tests {
    use aether_crypto::DEVELOPMENT_ENCRYPTION_KEY;
    use std::collections::BTreeSet;

    use aether_contracts::{ExecutionError, ExecutionErrorKind, ExecutionPhase, ExecutionResult};
    use aether_data::repository::provider_catalog::InMemoryProviderCatalogReadRepository;
    use aether_data_contracts::repository::provider_catalog::{
        StoredProviderCatalogEndpoint, StoredProviderCatalogKey, StoredProviderCatalogProvider,
    };

    use super::{
        analyze_local_candidate_failover_sync, resolve_core_stream_error_finalize_report_kind,
        resolve_core_sync_error_finalize_report_kind, should_fallback_to_control_stream,
        should_fallback_to_control_sync, should_retry_next_local_candidate_stream,
        should_retry_next_local_candidate_sync, should_stop_local_candidate_failover_stream,
        should_stop_local_candidate_failover_sync,
    };
    use crate::data::GatewayDataState;
    use crate::orchestration::{
        resolve_local_failover_policy, LocalFailoverPolicy, LocalFailoverRegexRule,
    };
    use crate::AppState;

    fn sample_plan() -> aether_contracts::ExecutionPlan {
        aether_contracts::ExecutionPlan {
            additional_headers: Vec::new(),
            request_id: "req-1".to_string(),
            candidate_id: Some("cand-1".to_string()),
            provider_name: Some("provider-1".to_string()),
            provider_id: "provider-1".to_string(),
            endpoint_id: "endpoint-1".to_string(),
            key_id: "key-1".to_string(),
            method: "POST".to_string(),
            url: "https://example.com/v1/chat/completions".to_string(),
            headers: Default::default(),
            content_type: Some("application/json".to_string()),
            content_encoding: None,
            body: aether_contracts::RequestBody::from_json(serde_json::json!({"model":"gpt-5"})),
            stream: false,
            client_api_format: "openai:chat".to_string(),
            provider_api_format: "openai:chat".to_string(),
            model_name: Some("gpt-5".to_string()),
            proxy: None,
            transport_profile: None,
            timeouts: None,
        }
    }

    fn sample_provider(config: Option<serde_json::Value>) -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-1".to_string(),
            "provider-1".to_string(),
            Some("https://provider.example".to_string()),
            "custom".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(true, false, false, None, Some(3), None, None, None, config)
    }

    fn sample_endpoint() -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-1".to_string(),
            "provider-1".to_string(),
            "openai:chat".to_string(),
            Some("openai".to_string()),
            Some("chat".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://api.provider.example".to_string(),
            None,
            None,
            Some(2),
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_key() -> StoredProviderCatalogKey {
        let credential_state = AppState::new()
            .expect("credential state should build")
            .with_data_state_for_tests(
                GatewayDataState::disabled()
                    .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY),
            );
        let encrypted_api_key = credential_state
            .seal_provider_catalog_key_api_key("provider-1", "key-1", "plain-upstream-key")
            .expect("api key should encrypt");
        StoredProviderCatalogKey::new(
            "key-1".to_string(),
            "provider-1".to_string(),
            "key-1".to_string(),
            "api_key".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["openai:chat"])),
            encrypted_api_key,
            None,
            None,
            Some(serde_json::json!({"openai:chat": 1})),
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    fn build_state_with_provider_config(config: Option<serde_json::Value>) -> AppState {
        let provider_catalog = InMemoryProviderCatalogReadRepository::seed(
            vec![sample_provider(config)],
            vec![sample_endpoint()],
            vec![sample_key()],
        );
        let data_state = GatewayDataState::with_provider_transport_reader_for_tests(
            std::sync::Arc::new(provider_catalog),
            DEVELOPMENT_ENCRYPTION_KEY,
        );
        AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(data_state)
    }

    #[test]
    fn sync_failover_marks_chat_errors() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 502,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };

        assert!(should_fallback_to_control_sync(
            "openai_chat_sync",
            &result,
            None,
            false,
            false,
            false,
        ));
        assert_eq!(
            resolve_core_sync_error_finalize_report_kind("openai_chat_sync", &result, None),
            Some("openai_chat_sync_finalize".to_string())
        );
    }

    /// 验证 Responses 成功体常见的 `error:null` 不会误入错误最终化或控制面回退。
    #[test]
    fn successful_responses_body_with_null_error_stays_on_success_path() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 200,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let body_json = serde_json::json!({
            "id": "resp_1",
            "object": "response",
            "status": "completed",
            "error": null,
            "output": [],
        });

        assert_eq!(
            resolve_core_sync_error_finalize_report_kind(
                "openai_responses_sync",
                &result,
                Some(&body_json)
            ),
            None
        );
        assert!(!should_fallback_to_control_sync(
            "openai_responses_sync",
            &result,
            Some(&body_json),
            true,
            false,
            false,
        ));
    }

    /// 验证 2xx 中的 failed/type=error/非空 error 仍强制进入错误最终化。
    #[test]
    fn error_like_success_status_bodies_still_map_to_error_finalize() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 200,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };

        assert_eq!(
            resolve_core_sync_error_finalize_report_kind(
                "openai_memories_sync",
                &result,
                Some(&serde_json::json!({"error":{"message":"synthetic"}}))
            ),
            Some("openai_memories_sync_finalize".to_string())
        );
        for body_json in [
            serde_json::json!({"status": "failed", "error": null}),
            serde_json::json!({"type": "error"}),
            serde_json::json!({"error": {"message": "boom"}}),
        ] {
            assert_eq!(
                resolve_core_sync_error_finalize_report_kind(
                    "openai_responses_sync",
                    &result,
                    Some(&body_json)
                ),
                Some("openai_responses_sync_finalize".to_string()),
                "error-like body must not escape through the success path: {body_json}"
            );
        }
    }

    #[test]
    fn stream_failover_marks_chat_errors() {
        assert!(should_fallback_to_control_stream(
            "openai_chat_stream",
            502,
            false,
        ));
        assert_eq!(
            resolve_core_stream_error_finalize_report_kind("openai_chat_stream", 502),
            Some("openai_chat_sync_finalize".to_string())
        );
    }

    #[tokio::test]
    async fn sync_retry_next_candidate_requires_local_candidate_context() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 502,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                None,
            )
            .await
        );
        assert!(
            should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "claude_cli_sync",
                Some(&local_report_context),
                &result,
                None,
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                None,
                &result,
                None,
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "claude_chat_sync",
                None,
                &result,
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn sync_retry_next_candidate_treats_rate_limit_as_retryable() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 429,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn sync_retry_next_candidate_treats_client_error_as_failover_by_default() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 401,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":{\"message\":\"invalid auth token\"}}"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn sync_failover_honors_non_retryable_execution_error() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 502,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: Some(ExecutionError {
                kind: ExecutionErrorKind::Upstream5xx,
                phase: ExecutionPhase::Finalize,
                message: "provider returned HTTP 200 without visible model output".to_string(),
                upstream_status: Some(200),
                retryable: false,
                failover_recommended: false,
            }),
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        let analysis = analyze_local_candidate_failover_sync(
            &state,
            &plan,
            "openai_chat_sync",
            Some(&local_report_context),
            &result,
            Some("provider returned HTTP 200 without visible model output"),
            &result.headers,
        )
        .await;

        assert_eq!(
            analysis.decision,
            crate::orchestration::LocalFailoverDecision::StopLocalFailover
        );
        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("provider returned HTTP 200 without visible model output"),
            )
            .await
        );
        assert!(
            should_stop_local_candidate_failover_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("provider returned HTTP 200 without visible model output"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn sync_retry_next_candidate_skips_video_follow_up_plan_kinds() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 404,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        for plan_kind in [
            "openai_video_delete_sync",
            "openai_video_cancel_sync",
            "gemini_video_cancel_sync",
        ] {
            assert!(
                !should_retry_next_local_candidate_sync(
                    &state,
                    &plan,
                    plan_kind,
                    Some(&local_report_context),
                    &result,
                    None,
                )
                .await,
                "{plan_kind} should not retry local failover candidates"
            );
            assert!(
                !should_stop_local_candidate_failover_sync(
                    &state,
                    &plan,
                    plan_kind,
                    Some(&local_report_context),
                    &result,
                    None,
                )
                .await,
                "{plan_kind} should not use local failover stop decisions"
            );
        }
    }

    #[tokio::test]
    async fn stream_retry_next_candidate_requires_local_candidate_context() {
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&local_report_context),
                502,
                None,
            )
            .await
        );
        assert!(
            should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "gemini_cli_stream",
                Some(&local_report_context),
                502,
                None,
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                None,
                502,
                None,
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "claude_chat_stream",
                None,
                502,
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn stream_retry_next_candidate_treats_rate_limit_as_retryable() {
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&local_report_context),
                429,
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn stream_retry_next_candidate_treats_client_error_as_failover_by_default() {
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&local_report_context),
                403,
                Some("{\"error\":{\"message\":\"invalid auth token\"}}"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn stream_success_failover_does_not_retry_openai_image_success() {
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "success_failover_patterns": [
                    {"pattern": ".*"}
                ]
            }
        })));
        let mut plan = sample_plan();
        plan.provider_api_format = "openai:image".to_string();

        assert!(
            !should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_image_stream",
                Some(&local_report_context),
                200,
                Some("{\"data\":[{\"b64_json\":\"aGVsbG8=\"}]}"),
            )
            .await,
            "successful OpenAI image responses should not be retried by success failover rules"
        );
    }

    #[tokio::test]
    async fn sync_success_failover_does_not_retry_openai_image_success() {
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "success_failover_patterns": [
                    {"pattern": ".*"}
                ]
            }
        })));
        let mut plan = sample_plan();
        plan.provider_api_format = "openai:image".to_string();
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 200,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };

        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_image_sync",
                Some(&local_report_context),
                &result,
                Some("{\"data\":[{\"b64_json\":\"aGVsbG8=\"}]}")
            )
            .await,
            "successful OpenAI image responses should not be retried by success failover rules"
        );
    }

    #[test]
    fn resolve_local_failover_policy_reads_provider_rules() {
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "max_retries": 1,
                "stop_on_status_codes": [503],
                "continue_on_status_codes": [409, 429]
            }
        })));
        let plan = sample_plan();
        let runtime = tokio::runtime::Runtime::new().expect("runtime should build");

        let policy = runtime.block_on(resolve_local_failover_policy(&state, &plan, None));
        assert_eq!(
            policy,
            LocalFailoverPolicy {
                provider_type: "custom".to_string(),
                max_retries: Some(1),
                routing_rules: Default::default(),
                max_transfer_count: 0,
                max_transfer_timeout_seconds: 0,
                stop_status_codes: [503].into_iter().collect(),
                continue_status_codes: [409, 429].into_iter().collect(),
                stop_on_transport_errors: false,
                success_failover_patterns: Vec::new(),
                error_stop_patterns: Vec::new(),
                quota_exhaustion_patterns: Vec::new(),
                stop_cyber_policy_errors: true,
                retry_client_errors_by_default: true,
            }
        );
    }

    #[tokio::test]
    async fn local_failover_policy_can_stop_retryable_statuses_and_continue_non_retryable_statuses()
    {
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "max_retries": 2,
                "stop_on_status_codes": [503],
                "continue_on_status_codes": [409]
            }
        })));
        let plan = sample_plan();
        let first_candidate = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let third_candidate = serde_json::json!({
            "candidate_index": 2,
            "retry_index": 0,
        });

        assert!(
            !should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&first_candidate),
                503,
                None,
            )
            .await
        );
        assert!(
            should_stop_local_candidate_failover_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&first_candidate),
                503,
                None,
            )
            .await
        );
        assert!(
            should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&first_candidate),
                409,
                None,
            )
            .await
        );
        assert!(
            should_retry_next_local_candidate_stream(
                &state,
                &plan,
                "openai_chat_stream",
                Some(&third_candidate),
                429,
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn provider_failover_rules_can_stop_rate_limit_status() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 429,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "stop_on_status_codes": [429]
            }
        })));
        let plan = sample_plan();

        assert!(
            should_stop_local_candidate_failover_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":{\"message\":\"rate limited\"}}"),
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":{\"message\":\"rate limited\"}}"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn status_only_error_stop_rule_can_stop_rate_limit_status() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 429,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "error_stop_patterns": [
                    {"status_codes": [429]}
                ]
            }
        })));
        let plan = sample_plan();

        assert!(
            should_stop_local_candidate_failover_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                None,
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                None,
            )
            .await
        );
    }

    #[test]
    fn resolve_local_failover_policy_reads_regex_rules() {
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "success_failover_patterns": [
                    {"pattern": "relay:.*格式错误"}
                ],
                "error_stop_patterns": [
                    {"pattern": "content_policy_violation", "status_codes": [400, 403]}
                ]
            }
        })));
        let plan = sample_plan();
        let runtime = tokio::runtime::Runtime::new().expect("runtime should build");

        let policy = runtime.block_on(resolve_local_failover_policy(&state, &plan, None));
        assert_eq!(
            policy.success_failover_patterns,
            vec![LocalFailoverRegexRule {
                pattern: "relay:.*格式错误".to_string(),
                status_codes: BTreeSet::new(),
            }]
        );
        assert_eq!(
            policy.error_stop_patterns,
            vec![LocalFailoverRegexRule {
                pattern: "content_policy_violation".to_string(),
                status_codes: [400, 403].into_iter().collect(),
            }]
        );
    }

    #[test]
    fn resolve_local_failover_policy_reads_status_only_error_stop_rules() {
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "success_failover_patterns": [
                    {"status_codes": [200]}
                ],
                "error_stop_patterns": [
                    {"status_codes": [429]}
                ]
            }
        })));
        let plan = sample_plan();
        let runtime = tokio::runtime::Runtime::new().expect("runtime should build");

        let policy = runtime.block_on(resolve_local_failover_policy(&state, &plan, None));
        assert!(policy.success_failover_patterns.is_empty());
        assert_eq!(
            policy.error_stop_patterns,
            vec![LocalFailoverRegexRule {
                pattern: String::new(),
                status_codes: [429].into_iter().collect(),
            }]
        );
    }

    #[tokio::test]
    async fn success_failover_pattern_can_retry_sync_candidate() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 200,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "success_failover_patterns": [
                    {"pattern": "relay:.*格式错误"}
                ]
            }
        })));
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":\"relay: 返回格式错误\"}"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn error_stop_pattern_can_stop_sync_failover() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 400,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "candidate_index": 0,
            "retry_index": 0,
        });
        let state = build_state_with_provider_config(Some(serde_json::json!({
            "failover_rules": {
                "error_stop_patterns": [
                    {"pattern": "content_policy_violation", "status_codes": [400]}
                ]
            }
        })));
        let plan = sample_plan();

        assert!(
            should_stop_local_candidate_failover_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":\"content_policy_violation\"}"),
            )
            .await
        );
        assert!(
            !should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_chat_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":\"content_policy_violation\"}"),
            )
            .await
        );
    }

    #[tokio::test]
    async fn report_context_failover_policy_does_not_override_provider_config() {
        let result = ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code: 429,
            headers: Default::default(),
            response_observation: None,
            body: None,
            telemetry: None,
            error: None,
        };
        let local_report_context = serde_json::json!({
            "chatgpt_web_image": true,
            "candidate_index": 0,
            "retry_index": 0,
            "local_failover_policy": {
                "stop_status_codes": [400, 401, 403, 429, 500, 502, 503, 504],
                "error_stop_patterns": [
                    {"pattern": ".*"}
                ]
            }
        });
        let state = build_state_with_provider_config(None);
        let plan = sample_plan();

        assert!(
            should_retry_next_local_candidate_sync(
                &state,
                &plan,
                "openai_image_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":{\"code\":\"chatgpt_web_image_execution_unavailable\"}}"),
            )
            .await
        );
        assert!(
            !should_stop_local_candidate_failover_sync(
                &state,
                &plan,
                "openai_image_sync",
                Some(&local_report_context),
                &result,
                Some("{\"error\":{\"code\":\"chatgpt_web_image_execution_unavailable\"}}"),
            )
            .await
        );
    }
}

use super::antigravity_model_quota::classify_antigravity_model_quota_exhaustion;
use super::classifier::{
    classify_failure_disposition, classify_local_failover_with_quota_evidence,
    classify_local_quota_exhaustion, classify_local_transport_error, FailureRetryAction,
    LocalFailoverClassification, LocalFailoverInput, LocalQuotaExhaustionEvidence,
    LocalTransportFailoverClassification,
};
use super::{AntigravityModelQuotaEvidence, LocalFailoverPolicy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalFailoverDecision {
    UseDefault,
    RetryNextCandidate,
    StopLocalFailover,
}

impl LocalFailoverDecision {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::UseDefault => "use_default",
            Self::RetryNextCandidate => "retry_next_candidate",
            Self::StopLocalFailover => "stop_local_failover",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalFailoverAnalysis {
    pub(crate) classification: LocalFailoverClassification,
    pub(crate) decision: LocalFailoverDecision,
    pub(crate) quota_exhaustion: Option<LocalQuotaExhaustionEvidence>,
    /// Resettable Antigravity per-model quota evidence.  Never account-wide.
    pub(crate) antigravity_model_quota_exhaustion: Option<AntigravityModelQuotaEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalTransportFailoverAnalysis {
    pub(crate) classification: LocalTransportFailoverClassification,
    pub(crate) decision: LocalFailoverDecision,
}

impl LocalFailoverAnalysis {
    pub(crate) const fn use_default() -> Self {
        Self {
            classification: LocalFailoverClassification::UseDefault,
            decision: LocalFailoverDecision::UseDefault,
            quota_exhaustion: None,
            antigravity_model_quota_exhaustion: None,
        }
    }
}

/// A stop here applies only to this request. It is not evidence for a durable ban.
fn antigravity_request_stop(
    status: u16,
    body: Option<&serde_json::Value>,
    has_quota: bool,
) -> Option<LocalFailoverClassification> {
    use serde_json::Value;

    if status == 409 {
        return Some(LocalFailoverClassification::StopStatusCode);
    }
    let error = body?.get("error")?;
    let rpc_status = error.get("status").and_then(Value::as_str);
    let details = error.get("details").and_then(Value::as_array);
    let mut rate_limit = false;
    if rpc_status == Some("PERMISSION_DENIED") {
        return Some(LocalFailoverClassification::StopErrorPattern);
    }
    for detail in details.into_iter().flatten() {
        match detail.get("@type").and_then(Value::as_str) {
            Some("type.googleapis.com/google.rpc.ErrorInfo") => {
                match detail.get("reason").and_then(Value::as_str) {
                    Some(
                        "POLICY_VIOLATION"
                        | "TOS_VIOLATION"
                        | "ACCOUNT_DISABLED"
                        | "ACCOUNT_SUSPENDED"
                        | "VALIDATION_REQUIRED",
                    ) => {
                        return Some(LocalFailoverClassification::StopErrorPattern);
                    }
                    Some("RATE_LIMIT_EXCEEDED") => rate_limit = true,
                    _ => {}
                }
            }
            Some("type.googleapis.com/google.rpc.RetryInfo") => rate_limit = true,
            _ => {}
        }
    }
    if matches!(status, 400 | 403)
        && aether_admin::provider::quota::antigravity_oauth_invalid_reason(status, body)
            .is_some_and(|reason| reason.starts_with("[ACCOUNT_BLOCK]"))
    {
        return Some(LocalFailoverClassification::StopErrorPattern);
    }
    (status == 429 && rpc_status == Some("RESOURCE_EXHAUSTED") && !rate_limit && !has_quota)
        .then_some(LocalFailoverClassification::StopStatusCode)
}

pub(crate) fn analyze_local_failover(
    policy: &LocalFailoverPolicy,
    input: LocalFailoverInput<'_>,
) -> LocalFailoverAnalysis {
    let quota_exhaustion = classify_local_quota_exhaustion(policy, input);
    // Administrator-configured and account-level quota evidence keeps
    // precedence; only otherwise-unclassified responses can become a scoped
    // Antigravity model fact.
    let antigravity_model_quota_exhaustion = quota_exhaustion
        .is_none()
        .then(|| {
            classify_antigravity_model_quota_exhaustion(
                &policy.provider_type,
                input.status_code,
                input.response_text,
            )
        })
        .flatten();
    if matches!(input.status_code, 400 | 403 | 409 | 429)
        && policy.provider_type.eq_ignore_ascii_case("antigravity")
    {
        let body = input
            .response_text
            .and_then(|text| serde_json::from_str(text).ok());
        if let Some(classification) = antigravity_request_stop(
            input.status_code,
            body.as_ref(),
            quota_exhaustion.is_some() || antigravity_model_quota_exhaustion.is_some(),
        ) {
            return LocalFailoverAnalysis {
                classification,
                decision: LocalFailoverDecision::StopLocalFailover,
                quota_exhaustion: None,
                antigravity_model_quota_exhaustion: None,
            };
        }
    }
    let classification = classify_local_failover_with_quota_evidence(
        policy,
        input,
        quota_exhaustion,
        antigravity_model_quota_exhaustion.is_some(),
    );
    LocalFailoverAnalysis {
        classification,
        decision: decision_from_classification(classification),
        quota_exhaustion,
        antigravity_model_quota_exhaustion,
    }
}

pub(crate) fn analyze_local_transport_error(
    policy: &LocalFailoverPolicy,
) -> LocalTransportFailoverAnalysis {
    let classification = classify_local_transport_error(policy);
    let decision = match classification {
        LocalTransportFailoverClassification::StopTransportError => {
            LocalFailoverDecision::StopLocalFailover
        }
        LocalTransportFailoverClassification::RetryTransportError => {
            LocalFailoverDecision::RetryNextCandidate
        }
    };
    LocalTransportFailoverAnalysis {
        classification,
        decision,
    }
}

pub(crate) fn apply_provider_failure_disposition(
    provider_api_format: &str,
    status_code: u16,
    analysis: LocalFailoverAnalysis,
) -> LocalFailoverAnalysis {
    if status_code < 400
        && matches!(
            analysis.classification,
            LocalFailoverClassification::UseDefault
        )
    {
        return analysis;
    }

    let disposition =
        classify_failure_disposition(provider_api_format, analysis.classification, status_code);
    let decision = match disposition.retry_action {
        FailureRetryAction::Stop | FailureRetryAction::SameCredential => {
            LocalFailoverDecision::StopLocalFailover
        }
        FailureRetryAction::NextCandidate
        | FailureRetryAction::NextCredential
        | FailureRetryAction::NextEndpoint => LocalFailoverDecision::RetryNextCandidate,
    };

    LocalFailoverAnalysis {
        classification: analysis.classification,
        decision,
        quota_exhaustion: analysis.quota_exhaustion,
        antigravity_model_quota_exhaustion: analysis.antigravity_model_quota_exhaustion,
    }
}

pub(crate) fn recover_local_failover_decision(
    policy: &LocalFailoverPolicy,
    input: LocalFailoverInput<'_>,
) -> LocalFailoverDecision {
    analyze_local_failover(policy, input).decision
}

const fn decision_from_classification(
    classification: LocalFailoverClassification,
) -> LocalFailoverDecision {
    match classification {
        LocalFailoverClassification::UseDefault => LocalFailoverDecision::UseDefault,
        LocalFailoverClassification::StopStatusCode
        | LocalFailoverClassification::StopErrorPattern
        | LocalFailoverClassification::StopExecutionError
        | LocalFailoverClassification::StopCyberPolicy
        | LocalFailoverClassification::StopContextOverflow => {
            LocalFailoverDecision::StopLocalFailover
        }
        LocalFailoverClassification::RetrySuccessPattern
        | LocalFailoverClassification::RetryStatusCode
        | LocalFailoverClassification::RetryUpstreamFailure
        | LocalFailoverClassification::RetryQuotaExhausted => {
            LocalFailoverDecision::RetryNextCandidate
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        analyze_local_failover, analyze_local_transport_error, apply_provider_failure_disposition,
        recover_local_failover_decision, LocalFailoverAnalysis, LocalFailoverDecision,
    };
    use crate::orchestration::{
        LocalFailoverClassification, LocalFailoverInput, LocalFailoverPolicy,
    };

    #[test]
    fn recovery_maps_retryable_status_to_retry_next_candidate() {
        let policy = LocalFailoverPolicy {
            continue_status_codes: [429].into_iter().collect(),
            ..LocalFailoverPolicy::default()
        };

        assert_eq!(
            recover_local_failover_decision(&policy, LocalFailoverInput::new(429, None)),
            LocalFailoverDecision::RetryNextCandidate
        );
    }

    #[test]
    fn recovery_maps_neutral_status_to_use_default() {
        assert_eq!(
            recover_local_failover_decision(
                &LocalFailoverPolicy::default(),
                LocalFailoverInput::new(200, None)
            ),
            LocalFailoverDecision::UseDefault
        );
    }

    #[test]
    fn transport_error_recovery_defaults_to_retry_and_can_stop() {
        assert_eq!(
            analyze_local_transport_error(&LocalFailoverPolicy::default()).decision,
            LocalFailoverDecision::RetryNextCandidate
        );

        let stop_policy = LocalFailoverPolicy {
            stop_on_transport_errors: true,
            ..LocalFailoverPolicy::default()
        };
        assert_eq!(
            analyze_local_transport_error(&stop_policy).decision,
            LocalFailoverDecision::StopLocalFailover
        );
    }

    #[test]
    fn recovery_retries_default_client_error_without_custom_rule() {
        assert_eq!(
            recover_local_failover_decision(
                &LocalFailoverPolicy::default(),
                LocalFailoverInput::new(
                    400,
                    Some("{\"error\":{\"message\":\"Unsupported parameter: max_tokens is not supported with this model\"}}")
                )
            ),
            LocalFailoverDecision::RetryNextCandidate
        );
    }

    #[test]
    fn recovery_stops_context_overflow_failover() {
        assert_eq!(
            recover_local_failover_decision(
                &LocalFailoverPolicy::default(),
                LocalFailoverInput::new(
                    400,
                    Some("{\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long\"}}")
                )
            ),
            LocalFailoverDecision::StopLocalFailover
        );
    }

    #[test]
    fn recovery_retries_any_error_status_without_custom_rule() {
        assert_eq!(
            recover_local_failover_decision(
                &LocalFailoverPolicy::default(),
                LocalFailoverInput::new(
                    400,
                    Some("{\"error\":{\"message\":\"invalid `signature` in `thinking` block\"}}")
                )
            ),
            LocalFailoverDecision::RetryNextCandidate
        );
    }

    #[test]
    fn analysis_keeps_classification_and_decision_together() {
        let analysis = analyze_local_failover(
            &LocalFailoverPolicy::default(),
            LocalFailoverInput::new(
                400,
                Some("{\"error\":{\"message\":\"Unsupported parameter: stream_options is not supported with this model\"}}"),
            ),
        );

        assert_eq!(analysis.decision, LocalFailoverDecision::RetryNextCandidate);
        assert_eq!(
            analysis.classification,
            LocalFailoverClassification::RetryUpstreamFailure
        );
    }

    #[test]
    fn recovery_stops_cyber_policy_failover() {
        let policy = LocalFailoverPolicy {
            stop_cyber_policy_errors: true,
            ..LocalFailoverPolicy::default()
        };
        let analysis = analyze_local_failover(
            &policy,
            LocalFailoverInput::new(400, Some(r#"{"error":{"code":"cyber_policy"}}"#)),
        );

        assert_eq!(analysis.decision, LocalFailoverDecision::StopLocalFailover);
        assert_eq!(
            analysis.classification,
            LocalFailoverClassification::StopCyberPolicy
        );
    }

    #[test]
    fn anthropic_failure_disposition_controls_candidate_retry() {
        let policy = LocalFailoverPolicy::default();

        for status_code in [400, 413] {
            let analysis = analyze_local_failover(
                &policy,
                LocalFailoverInput::new(status_code, Some(r#"{"error":{"message":"failed"}}"#)),
            );
            assert_eq!(
                apply_provider_failure_disposition("claude:messages", status_code, analysis,)
                    .decision,
                LocalFailoverDecision::StopLocalFailover,
                "Anthropic status {status_code} must not blindly rotate credentials"
            );
        }

        for status_code in [401, 403, 404, 429, 529] {
            let analysis = analyze_local_failover(
                &policy,
                LocalFailoverInput::new(status_code, Some(r#"{"error":{"message":"failed"}}"#)),
            );
            assert_eq!(
                apply_provider_failure_disposition("claude:messages", status_code, analysis,)
                    .decision,
                LocalFailoverDecision::RetryNextCandidate,
                "Anthropic status {status_code} should continue candidate failover"
            );
        }
    }

    #[test]
    fn provider_failure_disposition_preserves_non_failure_default() {
        let analysis = LocalFailoverAnalysis::use_default();
        assert_eq!(
            apply_provider_failure_disposition("claude:messages", 200, analysis).decision,
            LocalFailoverDecision::UseDefault
        );
    }
}

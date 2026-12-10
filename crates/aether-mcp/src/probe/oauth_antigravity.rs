//! Antigravity OAuth per-account probing primitives (reusable by Wave 3 `probe_oauth_pool`).

use crate::error::McpError;
use crate::probe::ProbeClient;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::Instant;

pub const DEFAULT_ANTIGRAVITY_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const ANTIGRAVITY_FETCH_AVAILABLE_MODELS_PATH: &str = "/v1internal:fetchAvailableModels";
pub const ANTIGRAVITY_GENERATE_CONTENT_PATH: &str = "/v1internal:generateContent";

const ANTIGRAVITY_CLIENT_NAME: &str = "antigravity";
const ANTIGRAVITY_GOOG_API_CLIENT: &str = "gl-node/18.18.2 fire/0.8.6 grpc/1.10.x";
const ANTIGRAVITY_CLI_VERSION: &str = "1.4.7";

fn antigravity_user_agent() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    format!("antigravity/cli/{ANTIGRAVITY_CLI_VERSION} {os}/{arch}")
}

fn apply_antigravity_headers(
    req: reqwest::RequestBuilder,
    access_token: &str,
) -> reqwest::RequestBuilder {
    req.bearer_auth(access_token.trim())
        .header("x-client-name", ANTIGRAVITY_CLIENT_NAME)
        .header("x-goog-api-client", ANTIGRAVITY_GOOG_API_CLIENT)
        .header("user-agent", antigravity_user_agent())
        .header("x-client-version", ANTIGRAVITY_CLI_VERSION)
        .header(http::header::ACCEPT, "application/json")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityModelQuotaInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_fraction: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityAvailableModelsResult {
    pub http_status: u16,
    pub latency_ms: u64,
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_disabled_models: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quota_by_model: BTreeMap<String, AntigravityModelQuotaInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<String>,
}

/// Fetch available models for an Antigravity OAuth account via `POST /v1internal:fetchAvailableModels`.
///
/// Important: real model IDs are the outer keys of the JSON `models` object (NOT inner
/// `MODEL_PLACEHOLDER_*` values). Entries with `disabled == true` or keys ending in `-disabled`
/// are ignored.
pub async fn fetch_available_models(
    client: &ProbeClient,
    access_token: &str,
    project_id: &str,
    base_url_override: Option<&str>,
) -> Result<AntigravityAvailableModelsResult, McpError> {
    let base = base_url_override
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_ANTIGRAVITY_BASE_URL)
        .trim_end_matches('/');
    let url = format!("{base}{ANTIGRAVITY_FETCH_AVAILABLE_MODELS_PATH}");

    let body = if project_id.trim().is_empty() {
        json!({})
    } else {
        json!({ "project": project_id.trim() })
    };

    let started = Instant::now();
    let resp = apply_antigravity_headers(client.http().post(&url), access_token)
        .json(&body)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                McpError::Timeout(format!("antigravity fetchAvailableModels: {err}"))
            } else {
                McpError::Transport(format!("antigravity fetchAvailableModels: {err}"))
            }
        })?;

    let http_status = resp.status().as_u16();
    let latency_ms = started.elapsed().as_millis() as u64;
    let raw_text = resp.text().await.unwrap_or_default();

    if http_status != 200 {
        return Ok(AntigravityAvailableModelsResult {
            http_status,
            latency_ms,
            models: Vec::new(),
            ignored_disabled_models: Vec::new(),
            quota_by_model: BTreeMap::new(),
            error_detail: Some(truncate_detail(&raw_text)),
        });
    }

    let parsed: Value = match serde_json::from_str(&raw_text) {
        Ok(val) => val,
        Err(err) => {
            return Ok(AntigravityAvailableModelsResult {
                http_status,
                latency_ms,
                models: Vec::new(),
                ignored_disabled_models: Vec::new(),
                quota_by_model: BTreeMap::new(),
                error_detail: Some(format!("invalid JSON from fetchAvailableModels: {err}")),
            });
        }
    };

    let mut active_models = BTreeSet::new();
    let mut disabled_models = BTreeSet::new();
    let mut quota_by_model = BTreeMap::new();

    if let Some(models_obj) = parsed.get("models").and_then(Value::as_object) {
        for (model_key, entry) in models_obj {
            let trimmed_key = model_key.trim();
            if trimmed_key.is_empty() {
                continue;
            }
            let entry_disabled = entry
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if entry_disabled || trimmed_key.to_ascii_lowercase().ends_with("-disabled") {
                disabled_models.insert(trimmed_key.to_string());
                continue;
            }
            active_models.insert(trimmed_key.to_string());

            if let Some(quota) = entry.get("quotaInfo").and_then(Value::as_object) {
                let remaining_fraction = quota.get("remainingFraction").and_then(Value::as_f64);
                let reset_time = quota
                    .get("resetTime")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if remaining_fraction.is_some() || reset_time.is_some() {
                    quota_by_model.insert(
                        trimmed_key.to_string(),
                        AntigravityModelQuotaInfo {
                            remaining_fraction,
                            reset_time,
                        },
                    );
                }
            }
        }
    }

    Ok(AntigravityAvailableModelsResult {
        http_status,
        latency_ms,
        models: active_models.into_iter().collect(),
        ignored_disabled_models: disabled_models.into_iter().collect(),
        quota_by_model,
        error_detail: None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityGenerateProbeResult {
    pub model: String,
    pub http_status: u16,
    pub has_candidates: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
    pub retried_with_thinking_budget: bool,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_in: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<String>,
}

/// Probe `POST /v1internal:generateContent` with `maxOutputTokens: 64`.
///
/// By default does NOT inject `thinkingBudget: 0` (which triggers HTTP 400 on thinking models).
/// If HTTP 200 returns candidates with empty text, automatically retries once with `thinkingBudget: 128`.
pub async fn probe_generate_content(
    client: &ProbeClient,
    access_token: &str,
    project_id: &str,
    model: &str,
    base_url_override: Option<&str>,
) -> Result<AntigravityGenerateProbeResult, McpError> {
    let base = base_url_override
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_ANTIGRAVITY_BASE_URL)
        .trim_end_matches('/');
    let url = format!("{base}{ANTIGRAVITY_GENERATE_CONTENT_PATH}");

    let first = send_generate_request(client, &url, access_token, project_id, model, None).await?;

    if first.http_status == 200 && first.has_candidates && first.text_preview.is_none() {
        let mut retry =
            send_generate_request(client, &url, access_token, project_id, model, Some(128)).await?;
        retry.retried_with_thinking_budget = true;
        return Ok(retry);
    }

    Ok(first)
}

async fn send_generate_request(
    client: &ProbeClient,
    url: &str,
    access_token: &str,
    project_id: &str,
    model: &str,
    thinking_budget: Option<u32>,
) -> Result<AntigravityGenerateProbeResult, McpError> {
    let mut generation_config = json!({ "maxOutputTokens": 64 });
    if let Some(budget) = thinking_budget {
        generation_config["thinkingConfig"] = json!({ "thinkingBudget": budget });
    }

    let body = json!({
        "project": project_id.trim(),
        "model": model.trim(),
        "request": {
            "contents": [
                {
                    "role": "user",
                    "parts": [{ "text": "hi" }]
                }
            ],
            "generationConfig": generation_config
        }
    });

    let started = Instant::now();
    let resp = apply_antigravity_headers(client.http().post(url), access_token)
        .json(&body)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                McpError::Timeout(format!("antigravity generateContent ({model}): {err}"))
            } else {
                McpError::Transport(format!("antigravity generateContent ({model}): {err}"))
            }
        })?;

    let http_status = resp.status().as_u16();
    let latency_ms = started.elapsed().as_millis() as u64;
    let raw_text = resp.text().await.unwrap_or_default();

    if http_status != 200 {
        let reset_in = if http_status == 429 {
            parse_resets_in(&raw_text)
        } else {
            None
        };
        return Ok(AntigravityGenerateProbeResult {
            model: model.to_string(),
            http_status,
            has_candidates: false,
            text_preview: None,
            retried_with_thinking_budget: thinking_budget.is_some(),
            latency_ms,
            reset_in,
            error_detail: Some(truncate_detail(&raw_text)),
        });
    }

    let parsed: Value = match serde_json::from_str(&raw_text) {
        Ok(val) => val,
        Err(err) => {
            return Ok(AntigravityGenerateProbeResult {
                model: model.to_string(),
                http_status,
                has_candidates: false,
                text_preview: None,
                retried_with_thinking_budget: thinking_budget.is_some(),
                latency_ms,
                reset_in: None,
                error_detail: Some(format!("invalid JSON from generateContent: {err}")),
            });
        }
    };

    let candidates = parsed
        .get("response")
        .and_then(|r| r.get("candidates"))
        .or_else(|| parsed.get("candidates"))
        .and_then(Value::as_array);

    let has_candidates = candidates.is_some_and(|arr| !arr.is_empty());
    let text_preview = candidates.and_then(|arr| extract_candidate_text(arr));

    Ok(AntigravityGenerateProbeResult {
        model: model.to_string(),
        http_status,
        has_candidates,
        text_preview,
        retried_with_thinking_budget: thinking_budget.is_some(),
        latency_ms,
        reset_in: None,
        error_detail: None,
    })
}

fn extract_candidate_text(candidates: &[Value]) -> Option<String> {
    for candidate in candidates {
        let Some(parts) = candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for part in parts {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(truncate_detail(trimmed));
                }
            }
        }
    }
    None
}

pub fn parse_resets_in(raw: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)resets?\s+in\s+([^\.,;\n\r\x22\}]+)").expect("valid resets_in regex")
    });
    RE.captures(raw)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AntigravityAccountStatus {
    Healthy,
    TosBanned,
    VerifyRequired,
    ModelNotEntitled,
    QuotaExhausted,
    UpstreamNoCapacity,
    TokenExpiredOrInvalid,
    UnknownError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityAccountClassification {
    pub status: AntigravityAccountStatus,
    pub recommended_action: String,
    pub disable_account: bool,
    pub restrict_allowed_models: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_in: Option<String>,
    pub detail: String,
}

/// Dual-model Antigravity account classifier combining target model probe and liveness model probe
/// (e.g. `gemini-2.5-flash`) to distinguish account-wide bans from single-model entitlement limits.
pub fn classify_antigravity_account(
    target_probe: &AntigravityGenerateProbeResult,
    liveness_probe: &AntigravityGenerateProbeResult,
) -> AntigravityAccountClassification {
    let liveness_detail = liveness_probe.error_detail.as_deref().unwrap_or_default();
    let liveness_lower = liveness_detail.to_ascii_lowercase();
    let target_detail = target_probe.error_detail.as_deref().unwrap_or_default();
    let target_lower = target_detail.to_ascii_lowercase();

    // 1. Account-wide 403 checks on liveness model first.
    if liveness_probe.http_status == 403 {
        if liveness_lower.contains("terms of service") {
            return AntigravityAccountClassification {
                status: AntigravityAccountStatus::TosBanned,
                recommended_action: "disable_and_preserve_for_appeal".to_string(),
                disable_account: true,
                restrict_allowed_models: false,
                reset_in: None,
                detail: format!("liveness model returned 403 Terms of Service: {liveness_detail}"),
            };
        }
        if liveness_lower.contains("verify your account") {
            return AntigravityAccountClassification {
                status: AntigravityAccountStatus::VerifyRequired,
                recommended_action: "disable_and_count_verify_required".to_string(),
                disable_account: true,
                restrict_allowed_models: false,
                reset_in: None,
                detail: format!(
                    "liveness model returned 403 Verify your account: {liveness_detail}"
                ),
            };
        }
    }

    // 2. OAuth token expiration / invalidation.
    if target_probe.http_status == 401 || liveness_probe.http_status == 401 {
        return AntigravityAccountClassification {
            status: AntigravityAccountStatus::TokenExpiredOrInvalid,
            recommended_action: "refresh_oauth_token".to_string(),
            disable_account: false,
            restrict_allowed_models: false,
            reset_in: None,
            detail: format!(
                "OAuth token rejected with 401 (target={}, liveness={})",
                target_probe.http_status, liveness_probe.http_status
            ),
        };
    }

    // 3. Target model not entitled while liveness model is healthy (200): tighten allowed_models only.
    if matches!(target_probe.http_status, 403 | 404) && liveness_probe.http_status == 200 {
        return AntigravityAccountClassification {
            status: AntigravityAccountStatus::ModelNotEntitled,
            recommended_action: "tighten_allowed_models_keep_account_active".to_string(),
            disable_account: false,
            restrict_allowed_models: true,
            reset_in: None,
            detail: format!(
                "target model '{}' returned {} while liveness model '{}' succeeded (200)",
                target_probe.model, target_probe.http_status, liveness_probe.model
            ),
        };
    }

    // 4. Quota exhausted (429).
    if target_probe.http_status == 429 || liveness_probe.http_status == 429 {
        let reset_in = target_probe
            .reset_in
            .clone()
            .or_else(|| liveness_probe.reset_in.clone())
            .or_else(|| parse_resets_in(target_detail))
            .or_else(|| parse_resets_in(liveness_detail));
        let detail = match &reset_in {
            Some(window) => format!("quota exhausted (429); resets in {window}"),
            None => "quota exhausted (429)".to_string(),
        };
        return AntigravityAccountClassification {
            status: AntigravityAccountStatus::QuotaExhausted,
            recommended_action: "wait_for_quota_reset".to_string(),
            disable_account: false,
            restrict_allowed_models: false,
            reset_in,
            detail,
        };
    }

    // 5. Upstream temporary capacity exhaustion (503).
    if target_probe.http_status == 503 || liveness_probe.http_status == 503 {
        return AntigravityAccountClassification {
            status: AntigravityAccountStatus::UpstreamNoCapacity,
            recommended_action: "retry_later_do_not_disable".to_string(),
            disable_account: false,
            restrict_allowed_models: false,
            reset_in: None,
            detail: "upstream returned 503 no capacity".to_string(),
        };
    }

    // 6. Target healthy (200 + candidates).
    if target_probe.http_status == 200 && target_probe.has_candidates {
        return AntigravityAccountClassification {
            status: AntigravityAccountStatus::Healthy,
            recommended_action: "keep_active".to_string(),
            disable_account: false,
            restrict_allowed_models: false,
            reset_in: None,
            detail: format!(
                "target model '{}' returned 200 with candidates",
                target_probe.model
            ),
        };
    }

    // Fallback check if target itself carried ToS / Verify 403 when liveness failed differently.
    if target_probe.http_status == 403 {
        if target_lower.contains("terms of service") {
            return AntigravityAccountClassification {
                status: AntigravityAccountStatus::TosBanned,
                recommended_action: "disable_and_preserve_for_appeal".to_string(),
                disable_account: true,
                restrict_allowed_models: false,
                reset_in: None,
                detail: format!("target model returned 403 Terms of Service: {target_detail}"),
            };
        }
        if target_lower.contains("verify your account") {
            return AntigravityAccountClassification {
                status: AntigravityAccountStatus::VerifyRequired,
                recommended_action: "disable_and_count_verify_required".to_string(),
                disable_account: true,
                restrict_allowed_models: false,
                reset_in: None,
                detail: format!("target model returned 403 Verify your account: {target_detail}"),
            };
        }
    }

    AntigravityAccountClassification {
        status: AntigravityAccountStatus::UnknownError,
        recommended_action: "inspect_error_detail".to_string(),
        disable_account: false,
        restrict_allowed_models: false,
        reset_in: None,
        detail: format!(
            "unclassified probe result (target={} has_candidates={}, liveness={}): {}",
            target_probe.http_status,
            target_probe.has_candidates,
            liveness_probe.http_status,
            if !target_detail.is_empty() {
                target_detail
            } else {
                liveness_detail
            }
        ),
    }
}

fn truncate_detail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() > 256 {
        let prefix: String = trimmed.chars().take(256).collect();
        format!("{prefix}...")
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_probe(
        model: &str,
        status: u16,
        has_candidates: bool,
        detail: Option<&str>,
    ) -> AntigravityGenerateProbeResult {
        AntigravityGenerateProbeResult {
            model: model.to_string(),
            http_status: status,
            has_candidates,
            text_preview: has_candidates.then(|| "ok".to_string()),
            retried_with_thinking_budget: false,
            latency_ms: 10,
            reset_in: detail.and_then(parse_resets_in),
            error_detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn parses_resets_in_window() {
        assert_eq!(
            parse_resets_in("You have exhausted your capacity. Resets in 2h 15m."),
            Some("2h 15m".to_string())
        );
    }

    #[test]
    fn classifies_dual_model_outcomes() {
        let tos = classify_antigravity_account(
            &mk_probe(
                "claude-opus-4-6",
                403,
                false,
                Some("Terms of Service violation"),
            ),
            &mk_probe(
                "gemini-2.5-flash",
                403,
                false,
                Some("Terms of Service violation"),
            ),
        );
        assert_eq!(tos.status, AntigravityAccountStatus::TosBanned);
        assert!(tos.disable_account);

        let verify = classify_antigravity_account(
            &mk_probe("claude-opus-4-6", 403, false, Some("Verify your account")),
            &mk_probe(
                "gemini-2.5-flash",
                403,
                false,
                Some("Please Verify your account to continue"),
            ),
        );
        assert_eq!(verify.status, AntigravityAccountStatus::VerifyRequired);
        assert!(verify.disable_account);

        let not_entitled = classify_antigravity_account(
            &mk_probe("claude-opus-4-6", 404, false, Some("model not found")),
            &mk_probe("gemini-2.5-flash", 200, true, None),
        );
        assert_eq!(
            not_entitled.status,
            AntigravityAccountStatus::ModelNotEntitled
        );
        assert!(!not_entitled.disable_account);
        assert!(not_entitled.restrict_allowed_models);

        let quota = classify_antigravity_account(
            &mk_probe(
                "claude-opus-4-6",
                429,
                false,
                Some("Quota exceeded. Resets in 45m"),
            ),
            &mk_probe("gemini-2.5-flash", 200, true, None),
        );
        assert_eq!(quota.status, AntigravityAccountStatus::QuotaExhausted);
        assert_eq!(quota.reset_in.as_deref(), Some("45m"));
    }
}

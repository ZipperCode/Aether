use crate::error::McpError;
use crate::redact::{mask_secret, redact_json_secrets, sha256_prefix12};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyHealthVerdict {
    Alive,
    DeadAuth,
    QuotaBalanceExhausted,
    QuotaSubscriptionWindow,
    ModelMismatch,
    Uncertain,
}

impl KeyHealthVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::DeadAuth => "dead_auth",
            Self::QuotaBalanceExhausted => "quota_balance_exhausted",
            Self::QuotaSubscriptionWindow => "quota_subscription_window",
            Self::ModelMismatch => "model_mismatch",
            Self::Uncertain => "uncertain",
        }
    }

    pub const fn recommended_action(self) -> &'static str {
        match self {
            Self::Alive => "keep_active",
            Self::DeadAuth => "archive_and_delete",
            Self::QuotaBalanceExhausted => "archive_and_delete",
            Self::QuotaSubscriptionWindow => "disable_and_retain",
            Self::ModelMismatch => "narrow_allowed_models_or_fix_binding",
            Self::Uncertain => "keep_uncertain",
        }
    }

    pub const fn is_deletable(self) -> bool {
        matches!(self, Self::DeadAuth | Self::QuotaBalanceExhausted)
    }

    pub const fn should_disable_only(self) -> bool {
        matches!(self, Self::QuotaSubscriptionWindow)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeClassification {
    pub verdict: KeyHealthVerdict,
    pub reason: String,
    pub recommended_action: String,
    pub evidence: String,
}

impl ProbeClassification {
    fn new(verdict: KeyHealthVerdict, reason: impl Into<String>, body_text: &str) -> Self {
        Self {
            verdict,
            reason: reason.into(),
            recommended_action: verdict.recommended_action().to_string(),
            evidence: compact_evidence(body_text),
        }
    }
}

fn compact_evidence(body_text: &str) -> String {
    let compact = body_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() > 240 {
        let prefix: String = compact.chars().take(240).collect();
        format!("{prefix}...")
    } else {
        compact
    }
}

fn looks_like_html_or_cloudflare(body_text: &str) -> bool {
    let trimmed = body_text.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("<!doctype html")
        || lower.starts_with("<html")
        || lower.starts_with("<?xml")
        || lower.contains("error code: 1010")
        || lower.contains("cloudflare")
        || lower.contains("cf-error")
        || lower.contains("cf-browser-verification")
        || lower.contains("just a moment...")
        || lower.contains("attention required!")
        || lower.contains("<div id=\"root\"")
        || lower.contains("<div id=\"app\"")
        || lower.contains("<title>403")
        || lower.contains("<title>502")
        || lower.contains("<title>503")
        || (lower.contains("<body") && lower.contains("</body>"))
}

fn contains_any(haystack: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| haystack.contains(p))
}

fn is_zhipu_1113(lower: &str, vendor_lower: &str) -> bool {
    if lower.contains("\"code\":\"1113\"")
        || lower.contains("\"code\": \"1113\"")
        || lower.contains("\"code\":1113")
        || lower.contains("\"code\": 1113")
        || lower.contains("code 1113")
        || lower.contains("code=1113")
        || lower.contains("error 1113")
    {
        return true;
    }
    (vendor_lower.contains("zhipu")
        || vendor_lower.contains("glm")
        || vendor_lower.contains("bigmodel"))
        && lower.contains("1113")
}

fn is_relay_or_transient_error(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "all channels failed",
            "no available channels",
            "no available channel",
            "do request failed",
            "upstream connect error",
            "bad gateway",
            "service unavailable",
            "temporarily unavailable",
            "gateway timeout",
            "server is busy",
            "system busy",
            "overloaded",
            "engine_overloaded",
            "too many concurrent",
            "upstream timeout",
            "upstream error",
            "connection reset",
            "connection refused",
            "当前分组负载已饱和",
            "上游负载过高",
            "服务繁忙",
        ],
    )
}

fn is_balance_exhausted_text(lower: &str, vendor_lower: &str) -> bool {
    is_zhipu_1113(lower, vendor_lower)
        || contains_any(
            lower,
            &[
                "insufficient account balance",
                "insufficient_balance",
                "insufficient balance",
                "insufficient_credits",
                "insufficient credits",
                "credit balance is too low",
                "out of credits",
                "no remaining credits",
                "payment required",
                "balance is 0",
                "zero balance",
                "account balance is insufficient",
                "余额不足或无可用资源包",
                "余额不足",
                "账户余额不足",
                "用户额度不足",
                "额度已用尽",
                "欠费",
                "arrearage",
                "please recharge",
                "请充值",
            ],
        )
}

fn is_subscription_window_text(lower: &str, vendor_lower: &str, status_code: Option<u16>) -> bool {
    if contains_any(
        lower,
        &[
            "subscription does not have access",
            "invalidsubscription",
            "invalid_subscription",
            "subscription quota",
            "subscription_limit",
            "subscription limit",
            "usage limit",
            "rolling window",
            "window exhausted",
            "quota will reset",
            "reset at",
            "5h limit",
            "5-hour",
            "7d limit",
            "7-day",
            "weekly limit",
            "daily limit",
            "monthly limit",
            "token-plan",
            "token plan",
            "coding plan",
            "plan quota",
            "plan limit",
            "quota exhausted",
            "access to model denied",
            "周额度",
            "月度配额",
            "周期配额",
            "套餐额度",
            "套餐已用尽",
        ],
    ) {
        return true;
    }

    if (vendor_lower.contains("kimi") || vendor_lower.contains("moonshot"))
        && status_code == Some(403)
        && contains_any(lower, &["subscription", "membership", "plan", "denied"])
    {
        return true;
    }

    if status_code == Some(429)
        && contains_any(lower, &["quota", "limit reached", "exhausted"])
        && !is_balance_exhausted_text(lower, vendor_lower)
        && !is_relay_or_transient_error(lower)
    {
        return true;
    }

    false
}

fn is_dead_auth_text(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "invalid api key",
            "invalid_api_key",
            "incorrect api key",
            "authentication fails",
            "authentication failed",
            "auth failed",
            "token_revoked",
            "token revoked",
            "invalid token",
            "invalid_token",
            "无效的令牌",
            "无效令牌",
            "无效的 api key",
            "无效的api key",
            "key expired",
            "api key expired",
            "expired api key",
            "token expired",
            "account deactivated",
            "account banned",
            "account suspended",
            "api key disabled",
            "key disabled",
            "invalid x-api-key",
            "bad credentials",
            "unauthorized",
            "authentication_error",
            "permission_denied: api key",
        ],
    )
}

fn is_model_mismatch_text(lower: &str) -> bool {
    contains_any(
        lower,
        &[
            "model_not_found",
            "model not found",
            "does not exist",
            "unsupported model",
            "invalid model",
            "unknown model",
            "no such model",
            "not supported on this endpoint",
            "unsupported endpoint",
            "not available for this endpoint",
            "not support this model",
            "does not support",
            "model is not supported",
            "模型不存在",
            "不支持该模型",
            "不支持的模型",
            "无权访问该模型",
            "unrecognized request argument",
            "not a chat model",
        ],
    )
}

fn extract_wrapped_200_error(parsed: &Value) -> Option<String> {
    let obj = parsed.as_object()?;
    if let Some(err) = obj.get("error") {
        if !err.is_null() && err != &Value::Bool(false) {
            return Some(err.to_string());
        }
    }
    if obj.get("success").and_then(Value::as_bool) == Some(false) {
        return Some(parsed.to_string());
    }
    if obj
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("failed"))
    {
        return Some(parsed.to_string());
    }
    if let Some(code_val) = obj.get("code") {
        let is_error_code = match code_val {
            Value::Number(n) => n.as_i64().is_some_and(|c| c != 0 && c != 200),
            Value::String(s) => {
                let t = s.trim();
                !t.is_empty() && t != "0" && t != "200" && !t.eq_ignore_ascii_case("ok")
            }
            _ => false,
        };
        if is_error_code {
            return Some(parsed.to_string());
        }
    }
    None
}

fn has_meaningful_200_payload(parsed: &Value, raw_trimmed: &str) -> bool {
    if let Some(obj) = parsed.as_object() {
        if obj.is_empty() {
            return false;
        }
        // Standard AI API payloads: OpenAI chat/responses, Anthropic messages, Gemini, /models, official balance
        for key in [
            "choices",
            "output",
            "content",
            "candidates",
            "data",
            "models",
            "id",
            "balance_infos",
            "is_available",
            "object",
        ] {
            if let Some(v) = obj.get(key) {
                match v {
                    Value::Array(arr) if !arr.is_empty() => return true,
                    Value::String(s) if !s.trim().is_empty() => return true,
                    Value::Bool(_) | Value::Number(_) | Value::Object(_) => return true,
                    Value::Array(_) => {
                        // Empty `data: []` on `/models` is still a valid authenticated JSON payload
                        if key == "data" || key == "models" {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        return false;
    }
    if let Some(arr) = parsed.as_array() {
        return !arr.is_empty();
    }
    raw_trimmed.starts_with("data:")
}

/// Pure decision-tree classifier for key health and quota probing outcomes.
pub fn classify_probe_outcome(
    status_code: Option<u16>,
    body_text: &str,
    vendor_hint: Option<&str>,
) -> ProbeClassification {
    let vendor_lower = vendor_hint.unwrap_or_default().trim().to_ascii_lowercase();
    let trimmed = body_text.trim();
    let lower = trimmed.to_ascii_lowercase();

    let Some(code) = status_code else {
        return ProbeClassification::new(
            KeyHealthVerdict::Uncertain,
            "network timeout or transport failure",
            body_text,
        );
    };

    if looks_like_html_or_cloudflare(trimmed) {
        return ProbeClassification::new(
            KeyHealthVerdict::Uncertain,
            format!("HTTP {code} returned HTML/Cloudflare/SPA challenge page"),
            body_text,
        );
    }

    if (200..=299).contains(&code) {
        if trimmed.is_empty() {
            return ProbeClassification::new(
                KeyHealthVerdict::Uncertain,
                format!("HTTP {code} with empty response body"),
                body_text,
            );
        }

        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            if let Some(wrapped_err) = extract_wrapped_200_error(&parsed) {
                let err_lower = wrapped_err.to_ascii_lowercase();
                if is_balance_exhausted_text(&err_lower, &vendor_lower) {
                    return ProbeClassification::new(
                        KeyHealthVerdict::QuotaBalanceExhausted,
                        "HTTP 200 wrapped balance-exhausted error",
                        &wrapped_err,
                    );
                }
                if is_subscription_window_text(&err_lower, &vendor_lower, Some(code)) {
                    return ProbeClassification::new(
                        KeyHealthVerdict::QuotaSubscriptionWindow,
                        "HTTP 200 wrapped subscription/window quota error",
                        &wrapped_err,
                    );
                }
                if is_dead_auth_text(&err_lower) {
                    return ProbeClassification::new(
                        KeyHealthVerdict::DeadAuth,
                        "HTTP 200 wrapped authentication error",
                        &wrapped_err,
                    );
                }
                if is_model_mismatch_text(&err_lower) {
                    return ProbeClassification::new(
                        KeyHealthVerdict::ModelMismatch,
                        "HTTP 200 wrapped model/endpoint mismatch error",
                        &wrapped_err,
                    );
                }
                return ProbeClassification::new(
                    KeyHealthVerdict::Uncertain,
                    "HTTP 200 wrapped upstream error payload",
                    &wrapped_err,
                );
            }

            if has_meaningful_200_payload(&parsed, trimmed) {
                return ProbeClassification::new(
                    KeyHealthVerdict::Alive,
                    format!("HTTP {code} returned valid upstream JSON payload"),
                    body_text,
                );
            }

            return ProbeClassification::new(
                KeyHealthVerdict::Uncertain,
                format!("HTTP {code} JSON payload lacked expected AI response fields"),
                body_text,
            );
        }

        // SSE stream response check
        if trimmed
            .lines()
            .any(|line| line.trim_start().starts_with("data:"))
        {
            if lower.contains("\"error\"")
                && !lower.contains("\"choices\"")
                && !lower.contains("\"delta\"")
            {
                return ProbeClassification::new(
                    KeyHealthVerdict::Uncertain,
                    "HTTP 200 SSE stream contained an error event",
                    body_text,
                );
            }
            return ProbeClassification::new(
                KeyHealthVerdict::Alive,
                format!("HTTP {code} returned valid SSE stream"),
                body_text,
            );
        }

        return ProbeClassification::new(
            KeyHealthVerdict::Uncertain,
            format!("HTTP {code} returned non-JSON/non-SSE body"),
            body_text,
        );
    }

    // Relay/transient 5xx or busy messages must never be judged dead
    if (500..=599).contains(&code) || is_relay_or_transient_error(&lower) {
        return ProbeClassification::new(
            KeyHealthVerdict::Uncertain,
            format!("HTTP {code} transient upstream or relay failure"),
            body_text,
        );
    }

    // 1. Balance / credit depletion (non-self-healing -> archive & delete)
    if code == 402 || is_balance_exhausted_text(&lower, &vendor_lower) {
        if code == 402 && is_subscription_window_text(&lower, &vendor_lower, Some(code)) {
            return ProbeClassification::new(
                KeyHealthVerdict::QuotaSubscriptionWindow,
                "HTTP 402 subscription/window quota exhausted",
                body_text,
            );
        }
        return ProbeClassification::new(
            KeyHealthVerdict::QuotaBalanceExhausted,
            format!("HTTP {code} account balance or credit pool exhausted"),
            body_text,
        );
    }

    // 2. Subscription / periodic quota window depletion (disable + retain, never delete)
    if is_subscription_window_text(&lower, &vendor_lower, Some(code)) {
        return ProbeClassification::new(
            KeyHealthVerdict::QuotaSubscriptionWindow,
            format!("HTTP {code} subscription or periodic quota window exhausted"),
            body_text,
        );
    }

    // 3. Explicit auth failure (dead key)
    if code == 401 || (code == 403 && is_dead_auth_text(&lower)) || is_dead_auth_text(&lower) {
        return ProbeClassification::new(
            KeyHealthVerdict::DeadAuth,
            format!("HTTP {code} authentication failed or key revoked/expired"),
            body_text,
        );
    }

    // 4. Model / format mismatch (do not judge dead)
    if is_model_mismatch_text(&lower) || code == 404 || code == 400 {
        return ProbeClassification::new(
            KeyHealthVerdict::ModelMismatch,
            format!("HTTP {code} model or endpoint format mismatch"),
            body_text,
        );
    }

    // 5. Remaining 429 (generic RPM/TPM rate limit) or ambiguous 403 -> Uncertain
    ProbeClassification::new(
        KeyHealthVerdict::Uncertain,
        format!("HTTP {code} inconclusive upstream response (retained safely)"),
        body_text,
    )
}

/// Classifies responses from official free balance APIs (DeepSeek, Moonshot, OpenRouter).
pub fn classify_official_balance(
    vendor: &str,
    status_code: u16,
    body_text: &str,
) -> ProbeClassification {
    if !(200..=299).contains(&status_code) {
        return classify_probe_outcome(Some(status_code), body_text, Some(vendor));
    }
    let Ok(parsed) = serde_json::from_str::<Value>(body_text.trim()) else {
        return classify_probe_outcome(Some(status_code), body_text, Some(vendor));
    };

    let v = vendor.trim().to_ascii_lowercase();
    if v.contains("deepseek") {
        let is_available = parsed.get("is_available").and_then(Value::as_bool);
        let total_balance: Option<f64> =
            parsed
                .get("balance_infos")
                .and_then(Value::as_array)
                .map(|infos| {
                    infos
                        .iter()
                        .filter_map(|item| {
                            item.get("total_balance").and_then(|v| {
                                v.as_f64()
                                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                            })
                        })
                        .sum()
                });
        if is_available == Some(false) || total_balance.is_some_and(|b| b <= 0.0) {
            return ProbeClassification::new(
                KeyHealthVerdict::QuotaBalanceExhausted,
                format!(
                    "DeepSeek official balance exhausted (is_available={is_available:?}, total_balance={total_balance:?})"
                ),
                body_text,
            );
        }
        return ProbeClassification::new(
            KeyHealthVerdict::Alive,
            format!(
                "DeepSeek official balance healthy (is_available={is_available:?}, total_balance={total_balance:?})"
            ),
            body_text,
        );
    }

    if v.contains("moonshot") || v.contains("kimi") {
        let available = parsed
            .get("data")
            .and_then(|d| d.get("available_balance"))
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            });
        if let Some(bal) = available {
            if bal <= 0.0 {
                return ProbeClassification::new(
                    KeyHealthVerdict::QuotaBalanceExhausted,
                    format!("Moonshot official available_balance <= 0 ({bal})"),
                    body_text,
                );
            }
            return ProbeClassification::new(
                KeyHealthVerdict::Alive,
                format!("Moonshot official available_balance healthy ({bal})"),
                body_text,
            );
        }
    }

    if v.contains("openrouter") {
        let data = parsed.get("data").unwrap_or(&parsed);
        let limit_remaining = data.get("limit_remaining").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        });
        if let Some(rem) = limit_remaining {
            if rem <= 0.0 {
                return ProbeClassification::new(
                    KeyHealthVerdict::QuotaBalanceExhausted,
                    format!("OpenRouter official limit_remaining <= 0 ({rem})"),
                    body_text,
                );
            }
            return ProbeClassification::new(
                KeyHealthVerdict::Alive,
                format!("OpenRouter official limit_remaining healthy ({rem})"),
                body_text,
            );
        }
        if data.get("label").is_some() || data.get("is_free_tier").is_some() {
            return ProbeClassification::new(
                KeyHealthVerdict::Alive,
                "OpenRouter auth/key check passed with unlimited/free-tier quota",
                body_text,
            );
        }
    }

    classify_probe_outcome(Some(status_code), body_text, Some(vendor))
}

/// Formats a canonical disable note appended to `note` without ever mutating the key `name`.
pub fn format_canonical_disable_note(
    existing_note: Option<&str>,
    verdict: KeyHealthVerdict,
    date_ymd: &str,
    detail: &str,
) -> String {
    let clean_detail = compact_evidence(detail);
    let tag = format!("[aether-mcp:{} {}]", verdict.as_str(), date_ymd.trim());
    let entry = if clean_detail.is_empty() {
        tag.clone()
    } else {
        format!("{tag} {clean_detail}")
    };

    match existing_note.map(str::trim).filter(|s| !s.is_empty()) {
        Some(prev) if prev.contains(&entry) => prev.to_string(),
        Some(prev) => format!("{prev} | {entry}"),
        None => entry,
    }
}

/// Formats a canonical re-enable note appended to `note` without mutating the key `name`.
pub fn format_canonical_reenable_note(
    existing_note: Option<&str>,
    date_ymd: &str,
    detail: &str,
) -> String {
    let clean_detail = compact_evidence(detail);
    let tag = format!("[aether-mcp:re_enabled {}]", date_ymd.trim());
    let entry = if clean_detail.is_empty() {
        tag
    } else {
        format!("{tag} {clean_detail}")
    };

    match existing_note.map(str::trim).filter(|s| !s.is_empty()) {
        Some(prev) if prev.contains(&entry) => prev.to_string(),
        Some(prev) => format!("{prev} | {entry}"),
        None => entry,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveRecordSummary {
    pub key_id: String,
    pub provider_id: String,
    pub key_name: String,
    pub masked_secret: String,
    pub sha256_prefix12: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveSummary {
    pub path: String,
    pub topic: String,
    pub record_count: usize,
    pub file_sha256_prefix12: String,
    pub records: Vec<ArchiveRecordSummary>,
}

fn sanitize_topic(topic: &str) -> String {
    let cleaned: String = topic
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "key-archive".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Writes full restorable key archive to `backup_dir` with 0700 dir and 0600 file permissions on Unix.
/// Never echoes plaintext secrets in the returned `ArchiveSummary`.
pub fn write_private_key_archive(
    backup_dir: &Path,
    topic: &str,
    records: &[Value],
) -> Result<ArchiveSummary, McpError> {
    fs::create_dir_all(backup_dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(backup_dir, fs::Permissions::from_mode(0o700))?;
    }

    let safe_topic = sanitize_topic(topic);
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    let short_id = &Uuid::new_v4().simple().to_string()[..8];
    let file_path = backup_dir.join(format!("{safe_topic}-{ts}-{short_id}.json"));

    let envelope = json!({
        "created_at": Utc::now().to_rfc3339(),
        "topic": topic,
        "record_count": records.len(),
        "records": records,
    });
    let serialized = serde_json::to_string_pretty(&envelope)?;
    let file_sha = sha256_prefix12(&serialized);

    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&file_path)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600))?;
    }

    let summaries = records
        .iter()
        .map(|rec| {
            let secret = rec
                .get("api_key")
                .and_then(Value::as_str)
                .or_else(|| rec.get("secret").and_then(Value::as_str))
                .unwrap_or_default();
            let sha = rec
                .get("sha256_prefix12")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if secret.is_empty() {
                        sha256_prefix12(&redact_json_secrets(rec).to_string())
                    } else {
                        sha256_prefix12(secret)
                    }
                });
            ArchiveRecordSummary {
                key_id: rec
                    .get("key_id")
                    .or_else(|| rec.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                provider_id: rec
                    .get("provider_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                key_name: rec
                    .get("name")
                    .or_else(|| rec.get("key_name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                masked_secret: mask_secret(secret),
                sha256_prefix12: sha,
                verdict: rec
                    .get("verdict")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                reason: rec
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        })
        .collect();

    Ok(ArchiveSummary {
        path: file_path.display().to_string(),
        topic: topic.to_string(),
        record_count: records.len(),
        file_sha256_prefix12: file_sha,
        records: summaries,
    })
}

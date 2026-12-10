//! Official provider templates, multi-service-line rules, and free balance/tier queries.

use crate::error::McpError;
use crate::probe::ProbeClient;
use crate::redact::redact_json_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

/// Fixed-template `provider_type` values whose endpoints are auto-provisioned by Aether backend
/// and whose credentials must be managed via OAuth (never manual endpoint POST or raw OAuth key POST).
pub const FIXED_TEMPLATE_PROVIDER_TYPES: &[&str] = &[
    "claude_code",
    "codex",
    "chatgpt_web",
    "kiro",
    "grok",
    "gemini_cli",
    "vertex_ai",
    "antigravity",
    "windsurf",
    "xai",
];

pub fn is_fixed_template_provider_type(provider_type: &str) -> bool {
    let normalized = provider_type.trim().to_ascii_lowercase();
    FIXED_TEMPLATE_PROVIDER_TYPES.contains(&normalized.as_str())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorEndpointSpec {
    pub api_format: String,
    pub base_url: String,
    pub auth_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficialVendorProfile {
    pub vendor_id: String,
    pub display_name: String,
    pub suggested_provider_type: String,
    pub canonical_base_url: String,
    pub endpoints: Vec<VendorEndpointSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Detect known official vendor service lines from `base_url` and optional `api_key_hint` prefix.
///
/// The `api_key_hint` only inspects key prefixes (e.g. `tp-` vs `sk-`) and is never returned.
pub fn detect_official_vendor_profile(
    base_url: &str,
    api_key_hint: Option<&str>,
) -> Option<OfficialVendorProfile> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parsed = Url::parse(trimmed)
        .or_else(|_| Url::parse(&format!("https://{trimmed}")))
        .ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();
    let key_hint = api_key_hint.map(str::trim).unwrap_or_default();

    match host.as_str() {
        "api.deepseek.com" => Some(OfficialVendorProfile {
            vendor_id: "deepseek".to_string(),
            display_name: "DeepSeek".to_string(),
            suggested_provider_type: "deepseek".to_string(),
            canonical_base_url: "https://api.deepseek.com/v1".to_string(),
            endpoints: vec![
                VendorEndpointSpec {
                    api_format: "openai:chat".to_string(),
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    auth_type: "bearer".to_string(),
                },
                VendorEndpointSpec {
                    api_format: "claude:messages".to_string(),
                    base_url: "https://api.deepseek.com/anthropic/v1".to_string(),
                    auth_type: "api_key".to_string(),
                },
            ],
            balance_endpoint: Some("https://api.deepseek.com/user/balance".to_string()),
            notes: vec![
                "DeepSeek exposes openai:chat at /v1 and claude:messages at /anthropic/v1."
                    .to_string(),
                "Free balance check available at GET https://api.deepseek.com/user/balance."
                    .to_string(),
            ],
        }),
        "open.bigmodel.cn" => {
            if path.contains("/coding/") || path.ends_with("/coding") {
                Some(OfficialVendorProfile {
                    vendor_id: "zhipu_glm_coding".to_string(),
                    display_name: "Zhipu GLM Coding".to_string(),
                    suggested_provider_type: "zhipu_coding".to_string(),
                    canonical_base_url: "https://open.bigmodel.cn/api/coding/paas/v4".to_string(),
                    endpoints: vec![
                        VendorEndpointSpec {
                            api_format: "openai:chat".to_string(),
                            base_url: "https://open.bigmodel.cn/api/coding/paas/v4".to_string(),
                            auth_type: "bearer".to_string(),
                        },
                        VendorEndpointSpec {
                            api_format: "claude:messages".to_string(),
                            base_url: "https://open.bigmodel.cn/api/anthropic/v1".to_string(),
                            auth_type: "api_key".to_string(),
                        },
                    ],
                    balance_endpoint: None,
                    notes: vec![
                        "GLM Coding (/api/coding/paas/v4) is an independent product line from GLM PaaS (/api/paas/v4) and must not be merged."
                            .to_string(),
                    ],
                })
            } else {
                Some(OfficialVendorProfile {
                    vendor_id: "zhipu_glm_paas".to_string(),
                    display_name: "Zhipu GLM PaaS".to_string(),
                    suggested_provider_type: "zhipu".to_string(),
                    canonical_base_url: "https://open.bigmodel.cn/api/paas/v4".to_string(),
                    endpoints: vec![
                        VendorEndpointSpec {
                            api_format: "openai:chat".to_string(),
                            base_url: "https://open.bigmodel.cn/api/paas/v4".to_string(),
                            auth_type: "bearer".to_string(),
                        },
                        VendorEndpointSpec {
                            api_format: "claude:messages".to_string(),
                            base_url: "https://open.bigmodel.cn/api/anthropic/v1".to_string(),
                            auth_type: "api_key".to_string(),
                        },
                    ],
                    balance_endpoint: None,
                    notes: vec![
                        "GLM PaaS (/api/paas/v4) is an independent product line from GLM Coding (/api/coding/paas/v4) and must not be merged."
                            .to_string(),
                    ],
                })
            }
        }
        "api.kimi.com" => Some(OfficialVendorProfile {
            vendor_id: "kimi_coding".to_string(),
            display_name: "Kimi Coding".to_string(),
            suggested_provider_type: "kimi_coding".to_string(),
            canonical_base_url: "https://api.kimi.com/coding/v1".to_string(),
            endpoints: vec![
                VendorEndpointSpec {
                    api_format: "openai:chat".to_string(),
                    base_url: "https://api.kimi.com/coding/v1".to_string(),
                    auth_type: "bearer".to_string(),
                },
                VendorEndpointSpec {
                    api_format: "claude:messages".to_string(),
                    base_url: "https://api.kimi.com/coding/v1".to_string(),
                    auth_type: "api_key".to_string(),
                },
            ],
            balance_endpoint: None,
            notes: vec![
                "Kimi Coding shares /coding/v1 for both openai:chat and claude:messages; do not rewrite to /anthropic/v1."
                    .to_string(),
            ],
        }),
        "api.moonshot.cn" => Some(OfficialVendorProfile {
            vendor_id: "moonshot_cn".to_string(),
            display_name: "Moonshot CN".to_string(),
            suggested_provider_type: "moonshot".to_string(),
            canonical_base_url: "https://api.moonshot.cn/v1".to_string(),
            endpoints: vec![VendorEndpointSpec {
                api_format: "openai:chat".to_string(),
                base_url: "https://api.moonshot.cn/v1".to_string(),
                auth_type: "bearer".to_string(),
            }],
            balance_endpoint: Some("https://api.moonshot.cn/v1/users/me/balance".to_string()),
            notes: vec![
                "Moonshot CN (api.moonshot.cn) uses an independent account system from Moonshot Global (api.moonshot.ai)."
                    .to_string(),
            ],
        }),
        "api.moonshot.ai" => Some(OfficialVendorProfile {
            vendor_id: "moonshot_global".to_string(),
            display_name: "Moonshot Global".to_string(),
            suggested_provider_type: "moonshot".to_string(),
            canonical_base_url: "https://api.moonshot.ai/v1".to_string(),
            endpoints: vec![VendorEndpointSpec {
                api_format: "openai:chat".to_string(),
                base_url: "https://api.moonshot.ai/v1".to_string(),
                auth_type: "bearer".to_string(),
            }],
            balance_endpoint: Some("https://api.moonshot.ai/v1/users/me/balance".to_string()),
            notes: vec![
                "Moonshot Global (api.moonshot.ai) uses an independent account system from Moonshot CN (api.moonshot.cn)."
                    .to_string(),
            ],
        }),
        "token-plan-cn.xiaomimimo.com" => Some(xiaomi_mimo_token_plan_profile()),
        "api.xiaomimimo.com" => {
            if key_hint.starts_with("tp-") {
                Some(xiaomi_mimo_token_plan_profile())
            } else {
                Some(xiaomi_mimo_intl_profile())
            }
        }
        "openrouter.ai" => Some(OfficialVendorProfile {
            vendor_id: "openrouter".to_string(),
            display_name: "OpenRouter".to_string(),
            suggested_provider_type: "openrouter".to_string(),
            canonical_base_url: "https://openrouter.ai/api/v1".to_string(),
            endpoints: vec![VendorEndpointSpec {
                api_format: "openai:chat".to_string(),
                base_url: "https://openrouter.ai/api/v1".to_string(),
                auth_type: "bearer".to_string(),
            }],
            balance_endpoint: Some("https://openrouter.ai/api/v1/auth/key".to_string()),
            notes: vec![
                "OpenRouter Free vs Paid tier can be checked via GET /api/v1/auth/key (data.is_free_tier)."
                    .to_string(),
            ],
        }),
        _ => None,
    }
}

fn xiaomi_mimo_intl_profile() -> OfficialVendorProfile {
    OfficialVendorProfile {
        vendor_id: "xiaomi_mimo_intl".to_string(),
        display_name: "Xiaomi MiMo International".to_string(),
        suggested_provider_type: "custom".to_string(),
        canonical_base_url: "https://api.xiaomimimo.com/v1".to_string(),
        endpoints: vec![VendorEndpointSpec {
            api_format: "openai:chat".to_string(),
            base_url: "https://api.xiaomimimo.com/v1".to_string(),
            auth_type: "bearer".to_string(),
        }],
        balance_endpoint: None,
        notes: vec![
            "Xiaomi MiMo International keys (sk- prefix) use https://api.xiaomimimo.com/v1."
                .to_string(),
        ],
    }
}

fn xiaomi_mimo_token_plan_profile() -> OfficialVendorProfile {
    OfficialVendorProfile {
        vendor_id: "xiaomi_mimo_token_plan".to_string(),
        display_name: "Xiaomi MiMo Token Plan".to_string(),
        suggested_provider_type: "custom".to_string(),
        canonical_base_url: "https://token-plan-cn.xiaomimimo.com/v1".to_string(),
        endpoints: vec![VendorEndpointSpec {
            api_format: "openai:chat".to_string(),
            base_url: "https://token-plan-cn.xiaomimimo.com/v1".to_string(),
            auth_type: "bearer".to_string(),
        }],
        balance_endpoint: None,
        notes: vec![
            "Xiaomi MiMo Token Plan keys (tp- prefix) use https://token-plan-cn.xiaomimimo.com/v1."
                .to_string(),
        ],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorBalanceStatus {
    Available,
    Exhausted,
    FreeTier,
    PaidTier,
    Unauthorized,
    UnsupportedVendor,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VendorBalanceReport {
    pub vendor_id: String,
    pub status: VendorBalanceStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_credit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_free_tier: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

/// Query free balance or tier endpoints for supported official vendors (DeepSeek, Moonshot CN/Global, OpenRouter).
///
/// Pass `base_url_override` in tests or custom relays to override the upstream origin.
pub async fn query_official_vendor_balance(
    client: &ProbeClient,
    vendor_id: &str,
    api_key: &str,
    base_url_override: Option<&str>,
) -> Result<VendorBalanceReport, McpError> {
    let normalized = vendor_id.trim().to_ascii_lowercase();
    let endpoint = match normalized.as_str() {
        "deepseek" => build_override_url(
            base_url_override,
            "https://api.deepseek.com",
            "/user/balance",
            &["/v1", "/anthropic/v1"],
        ),
        "moonshot" | "moonshot_cn" => build_override_url(
            base_url_override,
            "https://api.moonshot.cn",
            "/v1/users/me/balance",
            &["/v1"],
        ),
        "moonshot_global" | "moonshot_ai" => build_override_url(
            base_url_override,
            "https://api.moonshot.ai",
            "/v1/users/me/balance",
            &["/v1"],
        ),
        "openrouter" => build_override_url(
            base_url_override,
            "https://openrouter.ai",
            "/api/v1/auth/key",
            &["/api/v1", "/v1"],
        ),
        _ => {
            return Ok(VendorBalanceReport {
                vendor_id: normalized,
                status: VendorBalanceStatus::UnsupportedVendor,
                has_credit: None,
                is_free_tier: None,
                available_balance: None,
                currency: None,
                http_status: None,
                endpoint: String::new(),
                detail: Some(
                    "vendor does not have a built-in free balance/tier endpoint".to_string(),
                ),
                raw: None,
            });
        }
    };

    let response = client
        .http()
        .get(&endpoint)
        .bearer_auth(api_key.trim())
        .header(http::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                McpError::Timeout(format!("balance query GET {endpoint}: {err}"))
            } else {
                McpError::Transport(format!("balance query GET {endpoint}: {err}"))
            }
        })?;

    let status_code = response.status().as_u16();
    let body_text = response.text().await.unwrap_or_default();

    if matches!(status_code, 401 | 403) {
        return Ok(VendorBalanceReport {
            vendor_id: normalized,
            status: VendorBalanceStatus::Unauthorized,
            has_credit: Some(false),
            is_free_tier: None,
            available_balance: None,
            currency: None,
            http_status: Some(status_code),
            endpoint,
            detail: Some(truncate_detail(&body_text)),
            raw: None,
        });
    }

    if status_code != 200 {
        return Ok(VendorBalanceReport {
            vendor_id: normalized,
            status: VendorBalanceStatus::Error,
            has_credit: None,
            is_free_tier: None,
            available_balance: None,
            currency: None,
            http_status: Some(status_code),
            endpoint,
            detail: Some(truncate_detail(&body_text)),
            raw: None,
        });
    }

    let parsed: Value = match serde_json::from_str(&body_text) {
        Ok(val) => val,
        Err(err) => {
            return Ok(VendorBalanceReport {
                vendor_id: normalized,
                status: VendorBalanceStatus::Error,
                has_credit: None,
                is_free_tier: None,
                available_balance: None,
                currency: None,
                http_status: Some(status_code),
                endpoint,
                detail: Some(format!("invalid JSON in balance response: {err}")),
                raw: None,
            });
        }
    };

    let redacted_raw = Some(redact_json_secrets(&parsed));

    match normalized.as_str() {
        "deepseek" => Ok(parse_deepseek_balance(
            normalized,
            endpoint,
            status_code,
            &parsed,
            redacted_raw,
        )),
        "moonshot" | "moonshot_cn" | "moonshot_global" | "moonshot_ai" => Ok(
            parse_moonshot_balance(normalized, endpoint, status_code, &parsed, redacted_raw),
        ),
        "openrouter" => Ok(parse_openrouter_key_info(
            normalized,
            endpoint,
            status_code,
            &parsed,
            redacted_raw,
        )),
        _ => unreachable!(),
    }
}

fn parse_deepseek_balance(
    vendor_id: String,
    endpoint: String,
    http_status: u16,
    parsed: &Value,
    raw: Option<Value>,
) -> VendorBalanceReport {
    let is_available = parsed.get("is_available").and_then(Value::as_bool);
    let balance_infos = parsed
        .get("balance_infos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut total_sum = 0.0f64;
    let mut saw_balance = false;
    let mut currency: Option<String> = None;

    for info in &balance_infos {
        if currency.is_none() {
            currency = info
                .get("currency")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(bal) = info.get("total_balance").and_then(parse_json_number) {
            total_sum += bal;
            saw_balance = true;
        }
    }

    let exhausted = is_available == Some(false) || (saw_balance && total_sum <= 0.0);
    let status = if exhausted {
        VendorBalanceStatus::Exhausted
    } else if is_available == Some(true) || (saw_balance && total_sum > 0.0) {
        VendorBalanceStatus::Available
    } else {
        VendorBalanceStatus::Error
    };

    let detail = if exhausted {
        Some(format!(
            "deepseek balance unavailable (is_available={:?}, total_balance={:.4})",
            is_available, total_sum
        ))
    } else {
        Some(format!(
            "deepseek balance available (total_balance={:.4})",
            total_sum
        ))
    };

    VendorBalanceReport {
        vendor_id,
        status,
        has_credit: Some(!exhausted && status == VendorBalanceStatus::Available),
        is_free_tier: None,
        available_balance: saw_balance.then_some(total_sum),
        currency,
        http_status: Some(http_status),
        endpoint,
        detail,
        raw,
    }
}

fn parse_moonshot_balance(
    vendor_id: String,
    endpoint: String,
    http_status: u16,
    parsed: &Value,
    raw: Option<Value>,
) -> VendorBalanceReport {
    let available = parsed
        .get("data")
        .and_then(|d| d.get("available_balance"))
        .or_else(|| parsed.get("available_balance"))
        .and_then(parse_json_number);

    match available {
        Some(bal) if bal > 0.0 => VendorBalanceReport {
            vendor_id,
            status: VendorBalanceStatus::Available,
            has_credit: Some(true),
            is_free_tier: None,
            available_balance: Some(bal),
            currency: None,
            http_status: Some(http_status),
            endpoint,
            detail: Some(format!("moonshot available_balance={bal:.4}")),
            raw,
        },
        Some(bal) => VendorBalanceReport {
            vendor_id,
            status: VendorBalanceStatus::Exhausted,
            has_credit: Some(false),
            is_free_tier: None,
            available_balance: Some(bal),
            currency: None,
            http_status: Some(http_status),
            endpoint,
            detail: Some(format!("moonshot available_balance={bal:.4} (exhausted)")),
            raw,
        },
        None => VendorBalanceReport {
            vendor_id,
            status: VendorBalanceStatus::Error,
            has_credit: None,
            is_free_tier: None,
            available_balance: None,
            currency: None,
            http_status: Some(http_status),
            endpoint,
            detail: Some("missing data.available_balance in moonshot response".to_string()),
            raw,
        },
    }
}

fn parse_openrouter_key_info(
    vendor_id: String,
    endpoint: String,
    http_status: u16,
    parsed: &Value,
    raw: Option<Value>,
) -> VendorBalanceReport {
    let data = parsed.get("data").unwrap_or(parsed);
    let is_free_tier = data.get("is_free_tier").and_then(Value::as_bool);
    let limit_remaining = data.get("limit_remaining").and_then(parse_json_number);

    match is_free_tier {
        Some(true) => VendorBalanceReport {
            vendor_id,
            status: VendorBalanceStatus::FreeTier,
            has_credit: Some(false),
            is_free_tier: Some(true),
            available_balance: limit_remaining,
            currency: Some("USD".to_string()),
            http_status: Some(http_status),
            endpoint,
            detail: Some("openrouter key is on Free tier (is_free_tier=true)".to_string()),
            raw,
        },
        Some(false) => {
            let exhausted = limit_remaining.is_some_and(|rem| rem <= 0.0);
            VendorBalanceReport {
                vendor_id,
                status: if exhausted {
                    VendorBalanceStatus::Exhausted
                } else {
                    VendorBalanceStatus::PaidTier
                },
                has_credit: Some(!exhausted),
                is_free_tier: Some(false),
                available_balance: limit_remaining,
                currency: Some("USD".to_string()),
                http_status: Some(http_status),
                endpoint,
                detail: Some(if exhausted {
                    "openrouter Paid tier key has no remaining limit".to_string()
                } else {
                    "openrouter key is on Paid tier (is_free_tier=false)".to_string()
                }),
                raw,
            }
        }
        None => VendorBalanceReport {
            vendor_id,
            status: VendorBalanceStatus::Error,
            has_credit: None,
            is_free_tier: None,
            available_balance: limit_remaining,
            currency: Some("USD".to_string()),
            http_status: Some(http_status),
            endpoint,
            detail: Some("missing data.is_free_tier in openrouter response".to_string()),
            raw,
        },
    }
}

fn build_override_url(
    base_url_override: Option<&str>,
    default_origin: &str,
    path: &str,
    strip_suffixes: &[&str],
) -> String {
    let raw = base_url_override
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(default_origin)
        .trim_end_matches('/');

    if raw.ends_with(path) {
        return raw.to_string();
    }

    let mut base = raw;
    for suffix in strip_suffixes {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped;
            break;
        }
    }
    format!("{base}{path}")
}

fn parse_json_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(num) => num.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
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

    #[test]
    fn fixed_template_provider_types_match_expected_list() {
        for ty in [
            "claude_code",
            "codex",
            "chatgpt_web",
            "kiro",
            "grok",
            "gemini_cli",
            "vertex_ai",
            "antigravity",
            "windsurf",
            "xai",
        ] {
            assert!(is_fixed_template_provider_type(ty), "{ty} should be fixed");
        }
        assert!(is_fixed_template_provider_type("  CLAUDE_CODE "));
        assert!(!is_fixed_template_provider_type("custom"));
        assert!(!is_fixed_template_provider_type("openai"));
        assert!(!is_fixed_template_provider_type("deepseek"));
    }

    #[test]
    fn detects_official_vendor_service_lines() {
        let ds = detect_official_vendor_profile("https://api.deepseek.com", None).unwrap();
        assert_eq!(ds.vendor_id, "deepseek");
        assert_eq!(ds.endpoints.len(), 2);
        assert_eq!(
            ds.endpoints[1].base_url,
            "https://api.deepseek.com/anthropic/v1"
        );

        let glm_paas =
            detect_official_vendor_profile("https://open.bigmodel.cn/api/paas/v4", None).unwrap();
        let glm_coding =
            detect_official_vendor_profile("https://open.bigmodel.cn/api/coding/paas/v4", None)
                .unwrap();
        assert_eq!(glm_paas.vendor_id, "zhipu_glm_paas");
        assert_eq!(glm_coding.vendor_id, "zhipu_glm_coding");
        assert_ne!(glm_paas.canonical_base_url, glm_coding.canonical_base_url);

        let kimi = detect_official_vendor_profile("https://api.kimi.com/coding/v1", None).unwrap();
        assert_eq!(kimi.vendor_id, "kimi_coding");
        assert_eq!(kimi.endpoints[0].base_url, "https://api.kimi.com/coding/v1");
        assert_eq!(kimi.endpoints[1].base_url, "https://api.kimi.com/coding/v1");

        let ms_cn = detect_official_vendor_profile("https://api.moonshot.cn/v1", None).unwrap();
        let ms_ai = detect_official_vendor_profile("https://api.moonshot.ai/v1", None).unwrap();
        assert_eq!(ms_cn.vendor_id, "moonshot_cn");
        assert_eq!(ms_ai.vendor_id, "moonshot_global");

        let mimo_intl =
            detect_official_vendor_profile("https://api.xiaomimimo.com/v1", Some("sk-abc"))
                .unwrap();
        let mimo_tp =
            detect_official_vendor_profile("https://api.xiaomimimo.com/v1", Some("tp-abc"))
                .unwrap();
        assert_eq!(mimo_intl.vendor_id, "xiaomi_mimo_intl");
        assert_eq!(mimo_tp.vendor_id, "xiaomi_mimo_token_plan");
        assert_eq!(
            mimo_tp.canonical_base_url,
            "https://token-plan-cn.xiaomimimo.com/v1"
        );
    }
}

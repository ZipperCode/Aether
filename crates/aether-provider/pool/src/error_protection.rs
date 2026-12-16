//! Configurable error-protection auto-freeze rules for pool-managed providers.
//!
//! Operates on `provider.config.pool_advanced.error_protection`. When enabled, matching upstream
//! error responses install a bounded runtime freeze on the affected key (with optional background
//! probe recovery) instead of letting repeated errors hammer the account or trigger false bans.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const POOL_ERROR_PROTECTION_CONFIG_KEY: &str = "error_protection";
pub const MAX_POOL_ERROR_PROTECTION_RULES: usize = 32;
pub const MIN_POOL_ERROR_FREEZE_COOLDOWN_SECS: u64 = 30;
pub const MAX_POOL_ERROR_FREEZE_COOLDOWN_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_POOL_ERROR_FREEZE_COOLDOWN_SECS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolErrorProtectionRule {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub status_codes: Vec<u16>,
    #[serde(default)]
    pub error_code_patterns: Vec<String>,
    #[serde(default)]
    pub message_patterns: Vec<String>,
    #[serde(default = "default_cooldown_seconds")]
    pub cooldown_seconds: u64,
    #[serde(default = "default_true")]
    pub auto_probe_recovery: bool,
}

fn default_true() -> bool {
    true
}

fn default_cooldown_seconds() -> u64 {
    DEFAULT_POOL_ERROR_FREEZE_COOLDOWN_SECS
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PoolErrorProtectionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub rules: Vec<PoolErrorProtectionRule>,
}

pub fn parse_pool_error_protection_config(
    pool_advanced: Option<&Value>,
) -> Option<PoolErrorProtectionConfig> {
    let raw = pool_advanced
        .and_then(Value::as_object)
        .and_then(|obj| obj.get(POOL_ERROR_PROTECTION_CONFIG_KEY))?;
    if raw.is_null() {
        return None;
    }
    serde_json::from_value::<PoolErrorProtectionConfig>(raw.clone()).ok()
}

pub fn validate_pool_error_protection_config(
    raw: &Value,
) -> Result<PoolErrorProtectionConfig, String> {
    if !raw.is_object() {
        return Err("pool_advanced.error_protection must be a JSON object".to_string());
    }
    let mut parsed: PoolErrorProtectionConfig = serde_json::from_value(raw.clone())
        .map_err(|err| format!("invalid pool_advanced.error_protection: {err}"))?;

    if parsed.rules.len() > MAX_POOL_ERROR_PROTECTION_RULES {
        return Err(format!(
            "pool_advanced.error_protection.rules cannot exceed {MAX_POOL_ERROR_PROTECTION_RULES} entries"
        ));
    }

    for (idx, rule) in parsed.rules.iter_mut().enumerate() {
        rule.id = rule.id.trim().to_string();
        if rule.id.is_empty() {
            rule.id = format!("rule-{}", idx + 1);
        }
        rule.name = rule.name.trim().to_string();
        if rule.name.is_empty() {
            rule.name = rule.id.clone();
        }
        rule.error_code_patterns = rule
            .error_code_patterns
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        rule.message_patterns = rule
            .message_patterns
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        rule.status_codes.retain(|code| (400..=599).contains(code));

        if rule.enabled
            && rule.status_codes.is_empty()
            && rule.error_code_patterns.is_empty()
            && rule.message_patterns.is_empty()
        {
            return Err(format!(
                "pool_advanced.error_protection.rules[{idx}] must define at least one status code, error code pattern, or message pattern"
            ));
        }

        if rule.cooldown_seconds < MIN_POOL_ERROR_FREEZE_COOLDOWN_SECS
            || rule.cooldown_seconds > MAX_POOL_ERROR_FREEZE_COOLDOWN_SECS
        {
            return Err(format!(
                "pool_advanced.error_protection.rules[{idx}].cooldown_seconds must be between {MIN_POOL_ERROR_FREEZE_COOLDOWN_SECS} and {MAX_POOL_ERROR_FREEZE_COOLDOWN_SECS}"
            ));
        }
    }

    Ok(parsed)
}

fn extract_error_code_and_message(response_text: Option<&str>) -> (Option<String>, String) {
    let raw = response_text.unwrap_or("").trim();
    if raw.is_empty() {
        return (None, String::new());
    }
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return (None, raw.to_ascii_lowercase());
    };
    let error_obj = parsed.get("error").and_then(Value::as_object);
    let code = error_obj
        .and_then(|obj| obj.get("code").or_else(|| obj.get("type")))
        .or_else(|| parsed.get("code"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let message = error_obj
        .and_then(|obj| obj.get("message"))
        .or_else(|| parsed.get("message"))
        .or_else(|| parsed.get("detail"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| raw.to_ascii_lowercase());
    (code, message)
}

pub fn match_pool_error_protection<'a>(
    config: &'a PoolErrorProtectionConfig,
    status_code: u16,
    response_text: Option<&str>,
) -> Option<&'a PoolErrorProtectionRule> {
    if !config.enabled || config.rules.is_empty() {
        return None;
    }
    let (error_code, message) = extract_error_code_and_message(response_text);
    let raw_lower = response_text.unwrap_or("").to_ascii_lowercase();

    for rule in &config.rules {
        if !rule.enabled {
            continue;
        }
        if rule.status_codes.is_empty()
            && rule.error_code_patterns.is_empty()
            && rule.message_patterns.is_empty()
        {
            continue;
        }
        if !rule.status_codes.is_empty() && !rule.status_codes.contains(&status_code) {
            continue;
        }
        if !rule.error_code_patterns.is_empty() {
            let Some(code) = error_code.as_deref() else {
                continue;
            };
            let matched = rule
                .error_code_patterns
                .iter()
                .any(|pat| !pat.is_empty() && code.contains(&pat.to_ascii_lowercase()));
            if !matched {
                continue;
            }
        }
        if !rule.message_patterns.is_empty() {
            let matched = rule.message_patterns.iter().any(|pat| {
                let needle = pat.to_ascii_lowercase();
                !needle.is_empty() && (message.contains(&needle) || raw_lower.contains(&needle))
            });
            if !matched {
                continue;
            }
        }
        return Some(rule);
    }

    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn matches_structured_error_code_and_message_patterns_case_insensitively() {
        let cfg = validate_pool_error_protection_config(&json!({
            "enabled": true,
            "rules": [
                {
                    "id": "risk-hold",
                    "name": "Risk Hold",
                    "enabled": true,
                    "status_codes": [403, 429],
                    "error_code_patterns": ["account_risk"],
                    "message_patterns": ["temporarily restricted"],
                    "cooldown_seconds": 900,
                    "auto_probe_recovery": true
                }
            ]
        }))
        .expect("valid error protection config");

        let matched = match_pool_error_protection(
            &cfg,
            403,
            Some(
                r#"{"error":{"code":"ACCOUNT_RISK_CHECK","message":"Account temporarily restricted"}}"#,
            ),
        );
        assert_eq!(matched.map(|r| r.id.as_str()), Some("risk-hold"));

        assert!(match_pool_error_protection(
            &cfg,
            500,
            Some(r#"{"error":{"code":"ACCOUNT_RISK_CHECK","message":"Account temporarily restricted"}}"#),
        )
        .is_none());
    }

    #[test]
    fn rejects_empty_condition_or_out_of_range_cooldown() {
        assert!(validate_pool_error_protection_config(&json!({
            "enabled": true,
            "rules": [{ "enabled": true, "cooldown_seconds": 600 }]
        }))
        .is_err());

        assert!(validate_pool_error_protection_config(&json!({
            "enabled": true,
            "rules": [{ "enabled": true, "status_codes": [429], "cooldown_seconds": 5 }]
        }))
        .is_err());
    }
}

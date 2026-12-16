use std::collections::BTreeSet;
use std::net::IpAddr;

use serde_json::{json, Map, Value};

pub(crate) fn provider_conversion_endpoint_has_official_origin(
    provider_type: &str,
    base_url: &str,
) -> bool {
    let official_hosts: &[&str] = match provider_type {
        "deepseek" => &["api.deepseek.com"],
        "openrouter" => &["openrouter.ai"],
        "moonshot" => &["api.moonshot.cn", "api.moonshot.ai"],
        "kimi_coding" => &["api.kimi.com", "api.kimi.ai"],
        "siliconflow" => &["api.siliconflow.cn", "api.siliconflow.com"],
        "zhipu" => &["bigmodel.cn", "open.bigmodel.cn"],
        "zai" => &["api.z.ai"],
        "minimax" => &["api.minimaxi.com", "api.minimax.io"],
        _ => return false,
    };
    let Ok(url) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    host.parse::<IpAddr>().is_err()
        && official_hosts
            .iter()
            .any(|official| host.eq_ignore_ascii_case(official))
}

pub(crate) fn normalize_allowed_models(values: Option<Vec<String>>) -> Option<serde_json::Value> {
    values.map(|values| {
        serde_json::json!(
            crate::handlers::admin::shared::normalize_string_list(Some(values)).unwrap_or_default()
        )
    })
}

pub(crate) fn normalize_provider_type_input(value: &str) -> Result<String, String> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "custom" | "claude_code" | "kiro" | "codex" | "chatgpt_web" | "gemini_cli"
        | "antigravity" | "vertex_ai" | "grok" | "windsurf" | "nous" | "xai" | "deepseek"
        | "openrouter" | "moonshot" | "kimi_coding" | "siliconflow" | "zhipu" | "zai" | "minimax" => Ok(normalized),
        _ => Err(
            "provider_type 仅支持 custom / claude_code / kiro / codex / chatgpt_web / gemini_cli / antigravity / vertex_ai / grok / windsurf / nous / xai / deepseek / openrouter / moonshot / kimi_coding / siliconflow / zhipu / zai / minimax"
                .to_string(),
        ),
    }
}

pub(crate) fn normalize_api_format_list(values: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    for value in values {
        let canonical = crate::ai_serving::normalize_api_format_alias(&value);
        if seen.insert(canonical.clone()) {
            normalized.push(canonical);
        }
    }
    normalized
}

pub(crate) fn normalize_api_format_json_object_keys(
    value: Option<serde_json::Value>,
    field_name: &str,
) -> Result<Option<serde_json::Value>, String> {
    let Some(value) = normalize_json_like_object(value, field_name)? else {
        return Ok(None);
    };
    let serde_json::Value::Object(map) = value else {
        return Ok(Some(value));
    };
    let mut normalized = serde_json::Map::new();
    for (key, value) in map {
        let canonical = crate::ai_serving::normalize_api_format_alias(&key);
        normalized.insert(canonical, value);
    }
    Ok(Some(serde_json::Value::Object(normalized)))
}

pub(crate) fn normalize_rate_multipliers(
    value: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    let Some(value) = normalize_json_like_object(value, "rate_multipliers")? else {
        return Ok(None);
    };
    let serde_json::Value::Object(map) = value else {
        return Ok(Some(value));
    };
    let mut normalized = serde_json::Map::new();
    for (key, value) in map {
        let canonical = crate::ai_serving::normalize_api_format_alias(&key);
        let multiplier = value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or_else(|| format!("rate_multipliers.{canonical} 必须是大于或等于 0 的有限数值"))?;
        normalized.insert(canonical, serde_json::Value::from(multiplier));
    }
    if normalized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::Value::Object(normalized)))
    }
}

pub(crate) fn normalize_auth_type_by_format(
    value: Option<serde_json::Value>,
    field_name: &str,
    api_formats: &[String],
) -> Result<Option<serde_json::Value>, String> {
    let Some(value) = normalize_json_like_object(value, field_name)? else {
        return Ok(None);
    };
    let serde_json::Value::Object(map) = value else {
        return Ok(Some(value));
    };
    let allowed = api_formats.iter().cloned().collect::<BTreeSet<_>>();
    let mut normalized = serde_json::Map::new();
    for (key, value) in map {
        let canonical = crate::ai_serving::normalize_api_format_alias(&key);
        if !allowed.is_empty() && !allowed.contains(&canonical) {
            return Err(format!("{field_name} 包含未选择的 API 格式: {canonical}"));
        }
        let Some(auth_type) = value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err(format!("{field_name}.{canonical} 必须是字符串"));
        };
        let auth_type = match auth_type.to_ascii_lowercase().as_str() {
            "api_key" | "apikey" | "api-key" => "api_key",
            "bearer" | "bearer_token" | "bearer-token" | "authorization" => "bearer",
            _ => return Err(format!("{field_name}.{canonical} 仅支持 api_key / bearer")),
        };
        normalized.insert(canonical, serde_json::Value::String(auth_type.to_string()));
    }
    if normalized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::Value::Object(normalized)))
    }
}

pub(crate) fn normalize_allow_auth_channel_mismatch_formats(
    values: Option<Vec<String>>,
    field_name: &str,
    api_formats: &[String],
) -> Result<Option<serde_json::Value>, String> {
    let Some(values) = canonical_allow_auth_channel_mismatch_formats(values) else {
        return Ok(None);
    };
    let allowed = api_formats.iter().cloned().collect::<BTreeSet<_>>();
    for value in &values {
        if !allowed.is_empty() && !allowed.contains(value) {
            return Err(format!("{field_name} 包含未选择的 API 格式: {value}"));
        }
    }
    Ok(Some(json_string_array(values)))
}

pub(crate) fn reconcile_allow_auth_channel_mismatch_formats(
    values: Option<Vec<String>>,
    api_formats: &[String],
) -> Option<serde_json::Value> {
    let values = canonical_allow_auth_channel_mismatch_formats(values)?;
    let allowed = api_formats.iter().cloned().collect::<BTreeSet<_>>();
    Some(json_string_array(
        values
            .into_iter()
            .filter(|value| allowed.contains(value))
            .collect(),
    ))
}

fn canonical_allow_auth_channel_mismatch_formats(
    values: Option<Vec<String>>,
) -> Option<Vec<String>> {
    let values = values?;
    let mut seen = BTreeSet::new();
    Some(
        values
            .into_iter()
            .map(|value| crate::ai_serving::normalize_api_format_alias(&value))
            .filter(|value| !value.is_empty())
            .filter(|value| seen.insert(value.clone()))
            .collect(),
    )
}

fn json_string_array(values: Vec<String>) -> serde_json::Value {
    serde_json::Value::Array(values.into_iter().map(serde_json::Value::String).collect())
}

pub(crate) fn normalize_auth_type(value: Option<&str>) -> Result<String, String> {
    let auth_type = value.unwrap_or("api_key").trim().to_ascii_lowercase();
    match auth_type.as_str() {
        "api_key" | "service_account" | "oauth" | "bearer" => Ok(auth_type),
        _ => Err("auth_type 仅支持 api_key / service_account / oauth / bearer".to_string()),
    }
}

pub(crate) fn normalize_max_probe_interval_minutes(value: i32) -> Result<i32, String> {
    if (0..=32).contains(&value) {
        Ok(value)
    } else {
        Err("max_probe_interval_minutes 必须在 0 到 32 之间".to_string())
    }
}

pub(crate) fn normalize_weekly_quota_reserve_percent(value: i32) -> Result<i32, String> {
    if (0..=99).contains(&value) {
        Ok(value)
    } else {
        Err("weekly_quota_reserve_percent 必须在 0 到 99 之间".to_string())
    }
}

pub(crate) fn normalize_pool_advanced_config(
    value: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        serde_json::Value::Null => Ok(None),
        // `pool_advanced: {}` still means "enable pool mode with defaults".
        serde_json::Value::Object(mut map) => {
            if let Some(settings) = map.get("antigravity") {
                validate_antigravity_advanced_config(settings)?;
            }
            if let Some(settings) = map.get("duty_schedule") {
                if !settings.is_null() {
                    let normalized =
                        aether_provider_pool::validate_pool_duty_schedule_config(settings)?;
                    let serialized = serde_json::to_value(normalized)
                        .map_err(|err| format!("pool_advanced.duty_schedule 序列化失败: {err}"))?;
                    map.insert("duty_schedule".to_string(), serialized);
                }
            }
            if let Some(settings) = map.get("error_protection") {
                if !settings.is_null() {
                    let normalized =
                        aether_provider_pool::validate_pool_error_protection_config(settings)?;
                    let serialized = serde_json::to_value(normalized).map_err(|err| {
                        format!("pool_advanced.error_protection 序列化失败: {err}")
                    })?;
                    map.insert("error_protection".to_string(), serialized);
                }
            }
            Ok(Some(serde_json::Value::Object(map)))
        }
        _ => Err("pool_advanced 必须是 JSON 对象".to_string()),
    }
}

pub(crate) fn validate_antigravity_advanced_config(
    value: &serde_json::Value,
) -> Result<(), String> {
    let config = value
        .as_object()
        .ok_or("pool_advanced.antigravity 必须是 JSON 对象")?;
    for field in [
        "tos_pause_enabled",
        "short_retry_enabled",
        "identity_neutralization_enabled",
    ] {
        if config.get(field).is_some_and(|value| !value.is_boolean()) {
            return Err(format!("antigravity.{field} 必须是布尔值"));
        }
    }
    for (field, max) in [
        ("tos_pause_seconds", 86400),
        ("short_retry_max_delay_ms", 7000),
    ] {
        if let Some(value) = config.get(field) {
            if !value
                .as_u64()
                .is_some_and(|value| (1..=max).contains(&value))
            {
                return Err(format!("antigravity.{field} 必须是 1 到 {max} 之间的整数"));
            }
        }
    }
    if let Some(mode) = config.get("identity_neutralization_mode") {
        if !matches!(
            mode.as_str(),
            Some("exact" | "literal" | "opening_identity")
        ) {
            return Err("身份中和模式必须是 exact、literal 或 opening_identity".to_string());
        }
    }
    if let Some(rules) = config.get("identity_neutralization_rules") {
        let rules = rules.as_array().ok_or("身份中和规则必须是数组")?;
        if rules.len() > 32 {
            return Err("身份中和规则不能超过 32 条".to_string());
        }
        let mut matches = std::collections::BTreeSet::new();
        for rule in rules {
            let rule = rule.as_object().ok_or("身份中和规则必须是对象")?;
            let source = rule
                .get("match")
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty() && text.len() <= 16384)
                .ok_or("身份中和 match 必须是非空字符串，且不超过 16384 字节")?;
            let replacement = rule
                .get("replacement")
                .and_then(serde_json::Value::as_str)
                .ok_or("身份中和 replacement 必须是字符串")?;
            if replacement.len() > 16384 {
                return Err("身份中和 replacement 不能超过 16384 字节".to_string());
            }
            // 重复匹配没有隐式优先级；拒绝歧义而不是依赖规则顺序。
            if !matches.insert(source) {
                return Err("身份中和 match 不能重复".to_string());
            }
        }
    }
    Ok(())
}

pub(crate) fn normalize_chat_pii_redaction_config(
    value: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Object(mut map) => {
            if map.len() != 1 || !map.contains_key("enabled") {
                return Err("chat_pii_redaction 仅支持 enabled 布尔配置".to_string());
            }
            let enabled = map
                .remove("enabled")
                .and_then(|value| value.as_bool())
                .ok_or_else(|| "chat_pii_redaction.enabled 必须是布尔值".to_string())?;
            Ok(Some(serde_json::json!({ "enabled": enabled })))
        }
        _ => Err("chat_pii_redaction 必须是 JSON 对象".to_string()),
    }
}

pub(crate) fn set_responses_websocket_enabled(
    config: &mut serde_json::Map<String, serde_json::Value>,
    enabled: bool,
) -> Result<(), String> {
    let mut responses = match config.remove("responses_websocket") {
        None => serde_json::Map::new(),
        Some(serde_json::Value::Object(config)) => config,
        Some(_) => return Err("config.responses_websocket 必须是 JSON 对象".to_string()),
    };
    responses.insert("enabled".to_string(), serde_json::Value::Bool(enabled));
    config.insert(
        "responses_websocket".to_string(),
        serde_json::Value::Object(responses),
    );
    Ok(())
}

pub(crate) fn remove_responses_websocket_enabled(
    config: &mut serde_json::Map<String, serde_json::Value>,
) {
    let Some(serde_json::Value::Object(responses)) = config.get_mut("responses_websocket") else {
        return;
    };
    responses.remove("enabled");
    if responses.is_empty() {
        config.remove("responses_websocket");
    }
}

pub(crate) fn validate_responses_websocket_config(
    config: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if let Some(value) = config.get("responses_websocket") {
        let responses = value
            .as_object()
            .ok_or_else(|| "config.responses_websocket 必须是 JSON 对象".to_string())?;
        let enabled = responses
            .get("enabled")
            .ok_or_else(|| "config.responses_websocket.enabled 为必填布尔值".to_string())?;
        if !enabled.is_boolean() {
            return Err("config.responses_websocket.enabled 必须是布尔值".to_string());
        }
    }

    Ok(())
}

pub(crate) fn validate_vertex_api_formats(
    provider_type: &str,
    auth_type: &str,
    api_formats: &[String],
) -> Result<(), String> {
    if !provider_type.trim().eq_ignore_ascii_case("vertex_ai") {
        return Ok(());
    }

    let allowed = match auth_type {
        "api_key" => &["gemini:generate_content", "gemini:embedding"][..],
        "service_account" | "vertex_ai" => &[
            "gemini:generate_content",
            "gemini:embedding",
            "gemini:interactions",
        ][..],
        _ => return Ok(()),
    };
    let invalid = api_formats
        .iter()
        .filter(|value| !allowed.contains(&value.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if invalid.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Vertex {auth_type} 不支持以下 API 格式: {}；允许: {}",
        invalid.join(", "),
        allowed.join(", ")
    ))
}

fn normalize_json_like_object(
    value: Option<serde_json::Value>,
    field_name: &str,
) -> Result<Option<serde_json::Value>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Object(map) => Ok(Some(serde_json::Value::Object(map))),
        _ => Err(format!("{field_name} 必须是 JSON 对象")),
    }
}

pub(in crate::handlers::admin::provider::write) struct CodexRiskConfigPatch<'a> {
    pub(in crate::handlers::admin::provider::write) anonymize_workspaces_enabled:
        Option<Option<bool>>,
    pub(in crate::handlers::admin::provider::write) request_country_mode: Option<Option<&'a str>>,
    pub(in crate::handlers::admin::provider::write) request_country: Option<Option<&'a str>>,
    pub(in crate::handlers::admin::provider::write) align_location_fields_enabled:
        Option<Option<bool>>,
    pub(in crate::handlers::admin::provider::write) location: Option<Option<&'a Value>>,
}

pub(in crate::handlers::admin::provider::write) fn apply_codex_risk_config(
    provider_type: &str,
    config_map: &mut Map<String, Value>,
    patch: CodexRiskConfigPatch<'_>,
) -> Result<(), String> {
    let is_codex = provider_type == "codex";

    if let Some(enabled_opt) = patch.anonymize_workspaces_enabled {
        let Some(enabled) = enabled_opt else {
            return Err("codex_anonymize_workspaces_enabled 必须是布尔值".to_string());
        };
        if !is_codex && enabled {
            return Err(
                "codex_anonymize_workspaces_enabled 仅适用于 provider_type=codex".to_string(),
            );
        }
        if is_codex {
            let codex_config = ensure_codex_config_object(config_map)?;
            codex_config.insert(
                crate::provider_transport::CODEX_ANONYMIZE_WORKSPACES_ENABLED_CONFIG_KEY
                    .to_string(),
                json!(enabled),
            );
        }
    }

    if let Some(mode_opt) = patch.request_country_mode {
        let mode = match mode_opt {
            Some(raw) if !raw.trim().is_empty() => {
                crate::provider_transport::CodexRequestCountryMode::parse(raw)?
            }
            _ => crate::provider_transport::CodexRequestCountryMode::Passthrough,
        };
        if !is_codex && mode != crate::provider_transport::CodexRequestCountryMode::Passthrough {
            return Err("codex_request_country_mode 仅适用于 provider_type=codex".to_string());
        }
        if is_codex {
            let codex_config = ensure_codex_config_object(config_map)?;
            codex_config.insert(
                crate::provider_transport::CODEX_REQUEST_COUNTRY_MODE_CONFIG_KEY.to_string(),
                json!(mode.as_str()),
            );
        }
    }

    if let Some(country_opt) = patch.request_country {
        match country_opt.map(str::trim).filter(|value| !value.is_empty()) {
            Some(raw) => {
                if !is_codex {
                    return Err("codex_request_country 仅适用于 provider_type=codex".to_string());
                }
                let normalized = crate::provider_transport::validate_codex_country_code(
                    raw,
                    "codex_request_country",
                )?;
                let codex_config = ensure_codex_config_object(config_map)?;
                codex_config.insert(
                    crate::provider_transport::CODEX_REQUEST_COUNTRY_CONFIG_KEY.to_string(),
                    json!(normalized),
                );
            }
            None => {
                if is_codex {
                    if let Some(codex_config) = config_map
                        .get_mut(crate::provider_transport::CODEX_FINGERPRINT_CONFIG_NAMESPACE)
                        .and_then(Value::as_object_mut)
                    {
                        codex_config
                            .remove(crate::provider_transport::CODEX_REQUEST_COUNTRY_CONFIG_KEY);
                    }
                }
            }
        }
    }

    if let Some(align_opt) = patch.align_location_fields_enabled {
        let Some(enabled) = align_opt else {
            return Err("codex_align_location_fields_enabled 必须是布尔值".to_string());
        };
        if !is_codex && enabled {
            return Err(
                "codex_align_location_fields_enabled 仅适用于 provider_type=codex".to_string(),
            );
        }
        if is_codex {
            let codex_config = ensure_codex_config_object(config_map)?;
            codex_config.insert(
                crate::provider_transport::CODEX_ALIGN_LOCATION_FIELDS_ENABLED_CONFIG_KEY
                    .to_string(),
                json!(enabled),
            );
        }
    }

    if let Some(location_opt) = patch.location {
        match location_opt {
            Some(value) if !value.is_null() => {
                if !is_codex {
                    return Err("codex_location 仅适用于 provider_type=codex".to_string());
                }
                let validated = crate::provider_transport::validate_codex_request_location(value)?;
                let codex_config = ensure_codex_config_object(config_map)?;
                codex_config.insert(
                    crate::provider_transport::CODEX_LOCATION_CONFIG_KEY.to_string(),
                    serde_json::to_value(&validated)
                        .map_err(|_| "codex_location 序列化失败".to_string())?,
                );
            }
            _ => {
                if is_codex {
                    if let Some(codex_config) = config_map
                        .get_mut(crate::provider_transport::CODEX_FINGERPRINT_CONFIG_NAMESPACE)
                        .and_then(Value::as_object_mut)
                    {
                        codex_config.remove(crate::provider_transport::CODEX_LOCATION_CONFIG_KEY);
                    }
                }
            }
        }
    }

    if is_codex {
        let config_value = Value::Object(config_map.clone());
        let final_mode = crate::provider_transport::codex_request_country_mode(
            provider_type,
            Some(&config_value),
        );
        if final_mode == crate::provider_transport::CodexRequestCountryMode::Custom
            && crate::provider_transport::codex_request_country(provider_type, Some(&config_value))
                .is_none()
        {
            return Err(
                "codex_request_country_mode 为 custom 时必须填写 2 位大写国家代码（例如 US）"
                    .to_string(),
            );
        }
    } else {
        remove_codex_risk_config(config_map);
    }

    Ok(())
}

fn ensure_codex_config_object(
    config_map: &mut Map<String, Value>,
) -> Result<&mut Map<String, Value>, String> {
    let codex_config = config_map
        .entry(crate::provider_transport::CODEX_FINGERPRINT_CONFIG_NAMESPACE.to_string())
        .or_insert_with(|| json!({}));
    codex_config
        .as_object_mut()
        .ok_or_else(|| "config.codex 必须是 JSON 对象".to_string())
}

pub(in crate::handlers::admin::provider::write) fn remove_codex_risk_config(
    config_map: &mut Map<String, Value>,
) {
    let namespace = crate::provider_transport::CODEX_FINGERPRINT_CONFIG_NAMESPACE;
    let mut remove_namespace = false;
    if let Some(codex_config) = config_map.get_mut(namespace).and_then(Value::as_object_mut) {
        for key in [
            crate::provider_transport::CODEX_FINGERPRINT_ENABLED_CONFIG_KEY,
            crate::provider_transport::CODEX_ANONYMIZE_WORKSPACES_ENABLED_CONFIG_KEY,
            crate::provider_transport::CODEX_REQUEST_COUNTRY_MODE_CONFIG_KEY,
            crate::provider_transport::CODEX_REQUEST_COUNTRY_CONFIG_KEY,
            crate::provider_transport::CODEX_ALIGN_LOCATION_FIELDS_ENABLED_CONFIG_KEY,
            crate::provider_transport::CODEX_LOCATION_CONFIG_KEY,
        ] {
            codex_config.remove(key);
        }
        remove_namespace = codex_config.is_empty();
    }
    if remove_namespace {
        config_map.remove(namespace);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_allow_auth_channel_mismatch_formats, normalize_api_format_json_object_keys,
        normalize_api_format_list, normalize_auth_type, normalize_auth_type_by_format,
        normalize_chat_pii_redaction_config, normalize_pool_advanced_config,
        normalize_provider_type_input, normalize_rate_multipliers,
        provider_conversion_endpoint_has_official_origin,
        reconcile_allow_auth_channel_mismatch_formats, remove_responses_websocket_enabled,
        set_responses_websocket_enabled, validate_responses_websocket_config,
        validate_vertex_api_formats,
    };
    use serde_json::json;

    #[test]
    fn allowed_models_preserves_unrestricted_empty_and_explicit_permissions() {
        assert_eq!(super::normalize_allowed_models(None), None);
        assert_eq!(
            super::normalize_allowed_models(Some(vec![])),
            Some(json!([]))
        );
        assert_eq!(
            super::normalize_allowed_models(Some(vec![
                " model-a ".into(),
                "model-a".into(),
                "".into()
            ])),
            Some(json!(["model-a"]))
        );
    }

    #[test]
    fn normalize_pool_advanced_preserves_empty_object() {
        assert_eq!(
            normalize_pool_advanced_config(Some(json!({}))).expect("empty object should normalize"),
            Some(json!({}))
        );
    }

    #[test]
    fn normalize_pool_advanced_validates_antigravity_boundaries() {
        let config = json!({"antigravity": {
            "tos_pause_enabled": true, "tos_pause_seconds": 900,
            "short_retry_enabled": true, "short_retry_max_delay_ms": 2000,
            "identity_neutralization_enabled": true,
            "identity_neutralization_mode": "opening_identity",
            "identity_neutralization_rules": [{"match": "exact system text", "replacement": ""}]
        }, "unrelated": {"preserve": true}});
        assert_eq!(
            normalize_pool_advanced_config(Some(config.clone())).unwrap(),
            Some(config)
        );
        for settings in [
            json!(true),
            json!({"tos_pause_enabled": "true"}),
            json!({"tos_pause_seconds": 0}),
            json!({"tos_pause_seconds": 86401}),
            json!({"short_retry_max_delay_ms": 7001}),
            json!({"short_retry_max_delay_ms": 1.5}),
            json!({"identity_neutralization_mode": "unknown"}),
            json!({"identity_neutralization_mode": true}),
            json!({"identity_neutralization_rules": [{"match": "", "replacement": "x"}]}),
            json!({"identity_neutralization_rules": [{"match": "x"}]}),
            json!({"identity_neutralization_rules": [
                {"match": "x", "replacement": "a"}, {"match": "x", "replacement": "b"}
            ]}),
        ] {
            assert!(
                normalize_pool_advanced_config(Some(json!({"antigravity": settings}))).is_err()
            );
        }
    }

    #[test]
    fn normalize_pool_advanced_accepts_identity_modes_without_changing_legacy_defaults() {
        for settings in [
            json!({"identity_neutralization_enabled": true}),
            json!({"identity_neutralization_mode": "exact"}),
            json!({"identity_neutralization_mode": "literal"}),
            json!({"identity_neutralization_mode": "opening_identity"}),
        ] {
            let config = json!({"antigravity": settings});
            assert_eq!(
                normalize_pool_advanced_config(Some(config.clone())).unwrap(),
                Some(config)
            );
        }
    }

    #[test]
    fn rate_multipliers_require_non_negative_finite_numbers() {
        assert_eq!(
            normalize_rate_multipliers(Some(json!({" OPENAI:RESPONSES ": 1.25})))
                .expect("valid multiplier should normalize"),
            Some(json!({"openai:responses": 1.25}))
        );
        for value in [
            json!({"openai:responses": -0.1}),
            json!({"openai:responses": "1.0"}),
        ] {
            assert!(normalize_rate_multipliers(Some(value)).is_err());
        }
    }

    #[test]
    fn normalize_pool_advanced_rejects_legacy_booleans() {
        assert_eq!(
            normalize_pool_advanced_config(Some(json!(true))).unwrap_err(),
            "pool_advanced 必须是 JSON 对象"
        );
        assert_eq!(
            normalize_pool_advanced_config(Some(json!(false))).unwrap_err(),
            "pool_advanced 必须是 JSON 对象"
        );
    }

    #[test]
    fn normalize_chat_pii_redaction_requires_enabled_boolean_only() {
        assert_eq!(
            normalize_chat_pii_redaction_config(Some(json!({ "enabled": true })))
                .expect("chat pii redaction should normalize"),
            Some(json!({ "enabled": true }))
        );
        assert_eq!(
            normalize_chat_pii_redaction_config(Some(
                json!({ "enabled": true, "entities": ["email"] })
            ))
            .unwrap_err(),
            "chat_pii_redaction 仅支持 enabled 布尔配置"
        );
        assert_eq!(
            normalize_chat_pii_redaction_config(Some(json!({ "enabled": "yes" }))).unwrap_err(),
            "chat_pii_redaction.enabled 必须是布尔值"
        );
    }

    #[test]
    fn responses_websocket_setting_is_available_to_explicitly_enabled_providers() {
        let mut config = serde_json::Map::new();
        set_responses_websocket_enabled(&mut config, true)
            .expect("Responses setting should be accepted");
        assert_eq!(
            config.get("responses_websocket"),
            Some(&json!({"enabled": true}))
        );
        validate_responses_websocket_config(&config).expect("Responses setting should validate");

        remove_responses_websocket_enabled(&mut config);
        assert!(config.get("responses_websocket").is_none());
    }

    #[test]
    fn normalize_auth_type_supports_bearer() {
        assert_eq!(
            normalize_auth_type(Some("bearer")).expect("bearer should normalize"),
            "bearer"
        );
    }

    #[test]
    fn normalize_provider_type_supports_chatgpt_web() {
        assert_eq!(
            normalize_provider_type_input(" ChatGPT_Web ").expect("type should normalize"),
            "chatgpt_web"
        );
    }

    #[test]
    fn normalize_provider_type_supports_grok() {
        assert_eq!(
            normalize_provider_type_input(" Grok ").expect("type should normalize"),
            "grok"
        );
    }

    #[test]
    fn normalize_provider_type_supports_official_balance_providers() {
        assert_eq!(
            normalize_provider_type_input(" DeepSeek ").expect("type should normalize"),
            "deepseek"
        );
        assert_eq!(
            normalize_provider_type_input(" OpenRouter ").expect("type should normalize"),
            "openrouter"
        );
    }

    #[test]
    fn normalize_provider_type_supports_xai() {
        assert_eq!(
            normalize_provider_type_input(" xAI ").expect("type should normalize"),
            "xai"
        );
    }

    #[test]
    fn provider_conversion_accepts_only_seven_official_origins() {
        for (provider_type, base_url) in [
            ("deepseek", "https://api.deepseek.com/v1"),
            ("openrouter", "https://openrouter.ai/api/v1"),
            ("moonshot", "https://api.moonshot.cn/v1"),
            ("kimi_coding", "https://api.kimi.com/coding/v1"),
            ("siliconflow", "https://api.siliconflow.com/v1"),
            ("zhipu", "https://open.bigmodel.cn/api/paas/v4"),
            ("zai", "https://api.z.ai/api/paas/v4"),
        ] {
            assert!(
                provider_conversion_endpoint_has_official_origin(provider_type, base_url),
                "expected official origin for {provider_type}"
            );
        }
        for (provider_type, base_url) in [
            ("codex", "https://chatgpt.com/backend-api/codex"),
            ("deepseek", "http://api.deepseek.com"),
            ("deepseek", "https://api.deepseek.com.evil.test"),
            ("deepseek", "https://user@api.deepseek.com"),
            ("deepseek", "not a url"),
        ] {
            assert!(!provider_conversion_endpoint_has_official_origin(
                provider_type,
                base_url
            ));
        }
    }

    #[test]
    fn normalize_api_format_list_dedupes_canonical_formats() {
        assert_eq!(
            normalize_api_format_list(vec![
                "claude:messages".to_string(),
                "claude:messages".to_string(),
                "gemini:generate_content".to_string(),
                "openai:image".to_string(),
            ]),
            vec![
                "claude:messages".to_string(),
                "gemini:generate_content".to_string(),
                "openai:image".to_string(),
            ]
        );
    }

    #[test]
    fn normalize_api_format_json_object_keys_keeps_canonical_keys() {
        assert_eq!(
            normalize_api_format_json_object_keys(
                Some(json!({
                    "claude:messages": 2,
                    "gemini:generate_content": 3,
                    "openai:video": 4
                })),
                "rate_multipliers",
            )
            .expect("object should normalize"),
            Some(json!({
                "claude:messages": 2,
                "gemini:generate_content": 3,
                "openai:video": 4
            }))
        );
    }

    #[test]
    fn normalize_auth_type_by_format_accepts_per_format_bearer_override() {
        assert_eq!(
            normalize_auth_type_by_format(
                Some(json!({
                    "claude:messages": "bearer",
                    "gemini:generate_content": "api-key"
                })),
                "auth_type_by_format",
                &[
                    "claude:messages".to_string(),
                    "gemini:generate_content".to_string(),
                ],
            )
            .expect("auth map should normalize"),
            Some(json!({
                "claude:messages": "bearer",
                "gemini:generate_content": "api_key"
            }))
        );
    }

    #[test]
    fn normalize_allow_auth_channel_mismatch_formats_preserves_explicit_empty_array() {
        assert_eq!(
            normalize_allow_auth_channel_mismatch_formats(
                Some(Vec::new()),
                "allow_auth_channel_mismatch_formats",
                &["claude:messages".to_string()],
            )
            .expect("empty array should normalize"),
            Some(json!([]))
        );
    }

    #[test]
    fn normalize_allow_auth_channel_mismatch_formats_normalizes_and_dedupes_values() {
        assert_eq!(
            normalize_allow_auth_channel_mismatch_formats(
                Some(vec![
                    "claude:messages".to_string(),
                    "CLAUDE:MESSAGES".to_string(),
                    " claude:messages ".to_string(),
                ]),
                "allow_auth_channel_mismatch_formats",
                &["claude:messages".to_string()],
            )
            .expect("format list should normalize"),
            Some(json!(["claude:messages"]))
        );
    }

    #[test]
    fn reconcile_allow_auth_channel_mismatch_formats_keeps_only_selected_formats() {
        assert_eq!(
            reconcile_allow_auth_channel_mismatch_formats(
                Some(vec![
                    "OPENAI:EMBEDDING".to_string(),
                    "gemini:generate_content".to_string(),
                    " GEMINI:GENERATE_CONTENT ".to_string(),
                ]),
                &["gemini:generate_content".to_string()],
            ),
            Some(json!(["gemini:generate_content"]))
        );
        assert_eq!(
            reconcile_allow_auth_channel_mismatch_formats(
                Some(vec!["openai:embedding".to_string()]),
                &["gemini:generate_content".to_string()],
            ),
            Some(json!([]))
        );
    }

    #[test]
    fn validate_vertex_api_formats_rejects_unimplemented_anthropic_transport() {
        assert!(validate_vertex_api_formats(
            "vertex_ai",
            "service_account",
            &["claude:messages".to_string()],
        )
        .is_err());
    }

    #[test]
    fn validate_vertex_api_formats_allows_gemini_embedding() {
        assert!(validate_vertex_api_formats(
            "vertex_ai",
            "api_key",
            &[
                "gemini:generate_content".to_string(),
                "gemini:embedding".to_string()
            ],
        )
        .is_ok());
        assert!(validate_vertex_api_formats(
            "vertex_ai",
            "service_account",
            &[
                "gemini:generate_content".to_string(),
                "gemini:embedding".to_string()
            ],
        )
        .is_ok());
    }

    #[test]
    fn apply_codex_risk_config_persists_valid_settings_and_rejects_invalid_combinations() {
        use super::{apply_codex_risk_config, CodexRiskConfigPatch};
        use serde_json::Map;

        let mut config = Map::new();
        let location = json!({
            "country": "us",
            "region": "Ohio",
            "city": "Piketon",
            "timezone": "America/New_York"
        });
        apply_codex_risk_config(
            "codex",
            &mut config,
            CodexRiskConfigPatch {
                anonymize_workspaces_enabled: Some(Some(true)),
                request_country_mode: Some(Some("follow_location")),
                request_country: None,
                align_location_fields_enabled: Some(Some(true)),
                location: Some(Some(&location)),
            },
        )
        .expect("valid codex risk settings");

        assert_eq!(config["codex"]["anonymize_workspaces_enabled"], json!(true));
        assert_eq!(
            config["codex"]["request_country_mode"],
            json!("follow_location")
        );
        assert_eq!(
            config["codex"]["align_location_fields_enabled"],
            json!(true)
        );
        assert_eq!(config["codex"]["location"]["country"], json!("US"));

        // Custom mode without country code must fail.
        let mut bad_custom = Map::new();
        assert!(apply_codex_risk_config(
            "codex",
            &mut bad_custom,
            CodexRiskConfigPatch {
                anonymize_workspaces_enabled: None,
                request_country_mode: Some(Some("custom")),
                request_country: None,
                align_location_fields_enabled: None,
                location: None,
            },
        )
        .is_err());

        // Non-codex provider rejects enabling codex risk settings and strips stale keys.
        assert!(apply_codex_risk_config(
            "openai",
            &mut config,
            CodexRiskConfigPatch {
                anonymize_workspaces_enabled: Some(Some(true)),
                request_country_mode: None,
                request_country: None,
                align_location_fields_enabled: None,
                location: None,
            },
        )
        .is_err());

        apply_codex_risk_config(
            "openai",
            &mut config,
            CodexRiskConfigPatch {
                anonymize_workspaces_enabled: None,
                request_country_mode: None,
                request_country: None,
                align_location_fields_enabled: None,
                location: None,
            },
        )
        .expect("cleanup for non-codex succeeds");
        assert!(config.get("codex").is_none());
    }

    #[test]
    fn normalize_pool_advanced_validates_duty_schedule_and_error_protection() {
        let valid = normalize_pool_advanced_config(Some(json!({
            "duty_schedule": {
                "enabled": true,
                "timezone": "Asia/Shanghai",
                "off_shift_behavior": "hard_exclude",
                "shifts": [{ "id": "day", "start_minute": 540, "end_minute": 1320 }],
                "daily_usage_limit_percent": 80
            },
            "error_protection": {
                "enabled": true,
                "rules": [{
                    "id": "r1",
                    "name": "Risk 403",
                    "enabled": true,
                    "status_codes": [403],
                    "error_code_patterns": ["risk_hold"],
                    "message_patterns": [],
                    "cooldown_seconds": 600,
                    "auto_probe_recovery": true
                }]
            }
        })))
        .expect("valid duty schedule and error protection should normalize")
        .expect("normalized object");
        assert_eq!(valid["duty_schedule"]["timezone"], "Asia/Shanghai");
        assert_eq!(
            valid["error_protection"]["rules"][0]["cooldown_seconds"],
            600
        );

        assert!(normalize_pool_advanced_config(Some(json!({
            "duty_schedule": { "enabled": true, "timezone": "Not/A_Zone" }
        })))
        .is_err());
        assert!(normalize_pool_advanced_config(Some(json!({
            "error_protection": {
                "enabled": true,
                "rules": [{ "enabled": true, "cooldown_seconds": 600 }]
            }
        })))
        .is_err());
    }
}

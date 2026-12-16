use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::codex_fingerprint::CODEX_FINGERPRINT_CONFIG_NAMESPACE;
use crate::outbound_request_policy::{
    ProviderOutboundRequestContext, ProviderOutboundRequestIdentityScope,
    ProviderOutboundRequestMutationScope, ProviderOutboundRequestPolicy,
    ProviderOutboundRequestPolicyReason, ProviderOutboundRequestPolicyResult,
};
use crate::snapshot::GatewayProviderTransportSnapshot;

pub const CODEX_REQUEST_COUNTRY_MODE_CONFIG_KEY: &str = "request_country_mode";
pub const CODEX_REQUEST_COUNTRY_CONFIG_KEY: &str = "request_country";
pub const CODEX_ALIGN_LOCATION_FIELDS_ENABLED_CONFIG_KEY: &str = "align_location_fields_enabled";
pub const CODEX_LOCATION_CONFIG_KEY: &str = "location";

const ENVIRONMENT_CONTEXT_TAG: &str = "environment_context";
const ENVIRONMENT_CONTEXT_CONTENT_KIND: &str = "environments.environment_context";
const DESKTOP_TIME_CONTEXT_TAG: &str = "codex_apps_client_time_context";
const DESKTOP_TIME_CONTEXT_CONTENT_KIND: &str = "additional_content.codex_apps_client_time_context";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexRequestCountryMode {
    #[default]
    Passthrough,
    DefaultNull,
    FollowLocation,
    Custom,
}

impl CodexRequestCountryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passthrough => "passthrough",
            Self::DefaultNull => "default_null",
            Self::FollowLocation => "follow_location",
            Self::Custom => "custom",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "passthrough" => Ok(Self::Passthrough),
            "default_null" => Ok(Self::DefaultNull),
            "follow_location" => Ok(Self::FollowLocation),
            "custom" => Ok(Self::Custom),
            other => Err(format!(
                "codex_request_country_mode 无效：{other}，仅支持 passthrough / default_null / follow_location / custom"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexRequestLocation {
    pub country: String,
    pub region: String,
    pub city: String,
    pub timezone: String,
}

pub fn validate_codex_country_code(raw: &str, field_name: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_uppercase();
    if normalized.len() == 2 && normalized.bytes().all(|b| b.is_ascii_uppercase()) {
        Ok(normalized)
    } else {
        Err(format!(
            "{field_name} 必须是 2 位大写 ISO 国家代码（例如 US）"
        ))
    }
}

pub fn validate_codex_request_location(value: &Value) -> Result<CodexRequestLocation, String> {
    let Some(object) = value.as_object() else {
        return Err("codex_location 必须是 JSON 对象".to_string());
    };
    let country = object
        .get("country")
        .and_then(Value::as_str)
        .ok_or_else(|| "codex_location.country 必须是字符串".to_string())?;
    let country = validate_codex_country_code(country, "codex_location.country")?;

    let region = validate_location_label(
        object
            .get("region")
            .and_then(Value::as_str)
            .ok_or_else(|| "codex_location.region 必须是字符串".to_string())?,
        "codex_location.region",
    )?;
    let city = validate_location_label(
        object
            .get("city")
            .and_then(Value::as_str)
            .ok_or_else(|| "codex_location.city 必须是字符串".to_string())?,
        "codex_location.city",
    )?;
    let timezone = validate_location_timezone(
        object
            .get("timezone")
            .and_then(Value::as_str)
            .ok_or_else(|| "codex_location.timezone 必须是字符串".to_string())?,
    )?;

    Ok(CodexRequestLocation {
        country,
        region,
        city,
        timezone,
    })
}

fn validate_location_label(raw: &str, field_name: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{field_name} 不能包含控制字符"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 128 {
        return Err(format!("{field_name} 长度必须在 1~128 个字符之间"));
    }
    Ok(trimmed.to_string())
}

fn validate_location_timezone(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err("codex_location.timezone 不能包含控制字符".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+' | b':'))
    {
        return Err(
            "codex_location.timezone 必须是合法的 IANA 时区标识（例如 America/New_York）"
                .to_string(),
        );
    }
    Ok(trimmed.to_string())
}

fn codex_config_object<'a>(
    provider_type: &str,
    provider_config: Option<&'a Value>,
) -> Option<&'a Map<String, Value>> {
    if !provider_type.trim().eq_ignore_ascii_case("codex") {
        return None;
    }
    provider_config
        .and_then(Value::as_object)
        .and_then(|config| config.get(CODEX_FINGERPRINT_CONFIG_NAMESPACE))
        .and_then(Value::as_object)
}

pub fn codex_request_country_mode(
    provider_type: &str,
    provider_config: Option<&Value>,
) -> CodexRequestCountryMode {
    codex_config_object(provider_type, provider_config)
        .and_then(|config| config.get(CODEX_REQUEST_COUNTRY_MODE_CONFIG_KEY))
        .and_then(Value::as_str)
        .and_then(|raw| CodexRequestCountryMode::parse(raw).ok())
        .unwrap_or_default()
}

pub fn codex_request_country(
    provider_type: &str,
    provider_config: Option<&Value>,
) -> Option<String> {
    codex_config_object(provider_type, provider_config)
        .and_then(|config| config.get(CODEX_REQUEST_COUNTRY_CONFIG_KEY))
        .and_then(Value::as_str)
        .and_then(|raw| validate_codex_country_code(raw, CODEX_REQUEST_COUNTRY_CONFIG_KEY).ok())
}

pub fn codex_align_location_fields_enabled(
    provider_type: &str,
    provider_config: Option<&Value>,
) -> bool {
    codex_config_object(provider_type, provider_config)
        .and_then(|config| config.get(CODEX_ALIGN_LOCATION_FIELDS_ENABLED_CONFIG_KEY))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn codex_configured_location(
    provider_type: &str,
    provider_config: Option<&Value>,
) -> Option<CodexRequestLocation> {
    codex_config_object(provider_type, provider_config)
        .and_then(|config| config.get(CODEX_LOCATION_CONFIG_KEY))
        .and_then(|value| validate_codex_request_location(value).ok())
}

pub fn codex_location_policy_configured(
    provider_type: &str,
    provider_config: Option<&Value>,
) -> bool {
    codex_request_country_mode(provider_type, provider_config)
        != CodexRequestCountryMode::Passthrough
        || codex_align_location_fields_enabled(provider_type, provider_config)
}

/// 按 `key.proxy.location > endpoint.proxy.location > provider.proxy.location > provider.config.codex.location`
/// 解析当前候选的出口位置；代理级声明可覆盖提供商默认位置。
pub fn resolve_codex_request_location(
    transport: &GatewayProviderTransportSnapshot,
) -> Option<CodexRequestLocation> {
    for proxy in [
        transport.key.proxy.as_ref(),
        transport.endpoint.proxy.as_ref(),
        transport.provider.proxy.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(location) = proxy
            .as_object()
            .and_then(|object| object.get(CODEX_LOCATION_CONFIG_KEY))
            .and_then(|value| validate_codex_request_location(value).ok())
        {
            return Some(location);
        }
    }
    codex_configured_location(
        transport.provider.provider_type.as_str(),
        transport.provider.config.as_ref(),
    )
}

pub(crate) fn apply_codex_location_alignment_policy(
    transport: &GatewayProviderTransportSnapshot,
    provider_api_format: &str,
    context: &ProviderOutboundRequestContext,
    provider_request_body: &mut Value,
) -> ProviderOutboundRequestPolicyResult {
    let policy = ProviderOutboundRequestPolicy::CodexLocationAlignment;
    if !transport
        .provider
        .provider_type
        .trim()
        .eq_ignore_ascii_case("codex")
    {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::ProviderTypeMismatch,
        );
    }
    if crate::agent_identity::is_codex_agent_identity_transport(transport) {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::AgentIdentityExcluded,
        );
    }
    if context.api_operation() == Some(aether_ai_formats::ApiOperation::OpenAiMemoriesSummarize) {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::NativeOperationExcluded,
        );
    }
    if !aether_ai_formats::is_openai_responses_format(provider_api_format) {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::UnsupportedApiFormat,
        );
    }
    if aether_ai_formats::openai_responses_request_operation(
        provider_api_format,
        provider_request_body,
    ) == Some(aether_ai_formats::OPENAI_RESPONSES_OPERATION_COMPACT)
    {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::CompactOperationExcluded,
        );
    }

    let country_mode = codex_request_country_mode(
        transport.provider.provider_type.as_str(),
        transport.provider.config.as_ref(),
    );
    let align_fields = codex_align_location_fields_enabled(
        transport.provider.provider_type.as_str(),
        transport.provider.config.as_ref(),
    );
    if country_mode == CodexRequestCountryMode::Passthrough && !align_fields {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::Disabled,
        );
    }

    let Some(body) = provider_request_body.as_object_mut() else {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::RequestBodyNotObject,
        );
    };

    let resolved_location = resolve_codex_request_location(transport);
    let mut mutated = false;

    match country_mode {
        CodexRequestCountryMode::Passthrough => {}
        CodexRequestCountryMode::DefaultNull => {
            body.insert("request_country".to_string(), Value::Null);
            mutated = true;
        }
        CodexRequestCountryMode::FollowLocation => {
            body.insert(
                "request_country".to_string(),
                resolved_location
                    .as_ref()
                    .map(|loc| Value::String(loc.country.clone()))
                    .unwrap_or(Value::Null),
            );
            mutated = true;
        }
        CodexRequestCountryMode::Custom => {
            if let Some(country) = codex_request_country(
                transport.provider.provider_type.as_str(),
                transport.provider.config.as_ref(),
            ) {
                body.insert("request_country".to_string(), Value::String(country));
                mutated = true;
            }
        }
    }

    if align_fields {
        if let Some(location) = resolved_location.as_ref() {
            if align_structured_location_fields(body, location) {
                mutated = true;
            }
        }
    }

    if !mutated {
        return ProviderOutboundRequestPolicyResult::skipped(
            policy,
            ProviderOutboundRequestPolicyReason::Disabled,
        );
    }

    ProviderOutboundRequestPolicyResult::applied(
        policy,
        ProviderOutboundRequestMutationScope::Body,
        ProviderOutboundRequestIdentityScope::Account,
    )
}

fn align_structured_location_fields(
    body: &mut Map<String, Value>,
    location: &CodexRequestLocation,
) -> bool {
    let mut changed = false;
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            if align_time_context(item, location.timezone.as_str()) {
                changed = true;
            }
        }
    }
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            if align_web_search_location(tool, location) {
                changed = true;
            }
        }
    }
    changed
}

fn align_time_context(item: &mut Value, timezone: &str) -> bool {
    let Some(item) = item.as_object_mut() else {
        return false;
    };
    let (context_tag, content_kind) = match item.get("role").and_then(Value::as_str) {
        Some("user") => (ENVIRONMENT_CONTEXT_TAG, ENVIRONMENT_CONTEXT_CONTENT_KIND),
        Some("developer") => (DESKTOP_TIME_CONTEXT_TAG, DESKTOP_TIME_CONTEXT_CONTENT_KIND),
        _ => return false,
    };
    let content_kinds = item
        .get("internal_chat_message_metadata_passthrough")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("content_item_kinds"))
        .and_then(Value::as_array)
        .map(|kinds| {
            kinds
                .iter()
                .map(|kind| kind.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        });
    let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) else {
        return false;
    };

    let mut changed = false;
    for (index, part) in content.iter_mut().enumerate() {
        if let Some(kinds) = &content_kinds {
            if kinds.get(index).and_then(Option::as_deref) != Some(content_kind) {
                continue;
            }
        }
        let Some(part) = part.as_object_mut() else {
            continue;
        };
        if part.get("type").and_then(Value::as_str) != Some("input_text") {
            continue;
        }
        let Some(Value::String(text)) = part.get_mut("text") else {
            continue;
        };
        if let Some(aligned) = replace_timezone_tag_in_context(text, context_tag, timezone) {
            *text = aligned;
            changed = true;
        }
    }
    changed
}

/// 仅在完整 `<context_tag>...</context_tag>` 块内替换直接子级 `<timezone>...</timezone>`，
/// 保持日期和其他环境字段原样，避免破坏上游 Prompt Cache 前缀。
fn replace_timezone_tag_in_context(
    text: &str,
    context_tag: &str,
    timezone: &str,
) -> Option<String> {
    let trimmed = text.trim();
    let open_root = format!("<{context_tag}>");
    let close_root = format!("</{context_tag}>");
    if !trimmed.starts_with(&open_root) || !trimmed.ends_with(&close_root) {
        return None;
    }

    const OPEN_TZ: &str = "<timezone>";
    const CLOSE_TZ: &str = "</timezone>";
    let mut output = String::with_capacity(text.len() + timezone.len());
    let mut cursor = 0;
    let mut replaced = false;

    while let Some(rel_start) = text[cursor..].find(OPEN_TZ) {
        let start = cursor + rel_start;
        let value_start = start + OPEN_TZ.len();
        let Some(rel_end) = text[value_start..].find(CLOSE_TZ) else {
            break;
        };
        let value_end = value_start + rel_end;
        let close_end = value_end + CLOSE_TZ.len();
        output.push_str(&text[cursor..value_start]);
        output.push_str(timezone);
        output.push_str(CLOSE_TZ);
        cursor = close_end;
        replaced = true;
    }

    if !replaced {
        return None;
    }
    output.push_str(&text[cursor..]);
    Some(output)
}

fn align_web_search_location(tool: &mut Value, location: &CodexRequestLocation) -> bool {
    let Some(tool) = tool.as_object_mut() else {
        return false;
    };
    let Some(tool_type) = tool.get("type").and_then(Value::as_str) else {
        return false;
    };
    if tool_type != "web_search" && !tool_type.starts_with("web_search_") {
        return false;
    }
    tool.insert(
        "user_location".to_string(),
        json!({
            "type": "approximate",
            "country": location.country,
            "region": location.region,
            "city": location.city,
            "timezone": location.timezone,
        }),
    );
    true
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::snapshot::{
        GatewayProviderTransportEndpoint, GatewayProviderTransportKey,
        GatewayProviderTransportProvider,
    };

    fn sample_codex_transport(
        config: Value,
        key_proxy: Option<Value>,
    ) -> GatewayProviderTransportSnapshot {
        GatewayProviderTransportSnapshot {
            provider: GatewayProviderTransportProvider {
                id: "provider-1".to_string(),
                name: "Codex".to_string(),
                provider_type: "codex".to_string(),
                website: None,
                is_active: true,
                keep_priority_on_conversion: false,
                enable_format_conversion: true,
                concurrent_limit: None,
                max_retries: None,
                proxy: None,
                request_timeout_secs: None,
                stream_first_byte_timeout_secs: None,
                config: Some(config),
            },
            endpoint: GatewayProviderTransportEndpoint {
                id: "endpoint-1".to_string(),
                provider_id: "provider-1".to_string(),
                api_format: "openai:responses".to_string(),
                api_family: None,
                endpoint_kind: None,
                is_active: true,
                base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                header_rules: None,
                body_rules: None,
                max_retries: None,
                custom_path: None,
                config: None,
                format_acceptance_config: None,
                proxy: None,
            },
            key: GatewayProviderTransportKey {
                id: "key-1".to_string(),
                provider_id: "provider-1".to_string(),
                name: "Key".to_string(),
                auth_type: "oauth".to_string(),
                is_active: true,
                api_formats: None,
                auth_type_by_format: None,
                allow_auth_channel_mismatch_formats: None,
                allowed_models: None,
                capabilities: None,
                rate_multipliers: None,
                global_priority_by_format: None,
                expires_at_unix_secs: None,
                proxy: key_proxy,
                fingerprint: None,
                upstream_metadata: None,
                decrypted_api_key: "access-token".to_string(),
                decrypted_auth_config: Some(json!({"account_id": "account-1"}).to_string()),
            },
        }
    }

    #[test]
    fn aligns_country_timezone_without_touching_date_and_web_search_location() {
        let transport = sample_codex_transport(
            json!({
                "codex": {
                    "request_country_mode": "follow_location",
                    "align_location_fields_enabled": true,
                    "location": {
                        "country": "US",
                        "region": "Ohio",
                        "city": "Piketon",
                        "timezone": "America/New_York"
                    }
                }
            }),
            None,
        );
        let context = ProviderOutboundRequestContext::new("turn-1", 1_700_000_000_000);
        let mut body = json!({
            "model": "gpt-5.4",
            "request_country": "CN",
            "input": [
                {
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": "<environment_context>\n  <current_date>2026-12-16</current_date>\n  <timezone>Asia/Shanghai</timezone>\n</environment_context>"
                    }]
                },
                {
                    "role": "developer",
                    "internal_chat_message_metadata_passthrough": {
                        "content_item_kinds": ["additional_content.codex_apps_client_time_context", "plain_text"]
                    },
                    "content": [
                        {
                            "type": "input_text",
                            "text": "<codex_apps_client_time_context><timezone>Asia/Shanghai</timezone></codex_apps_client_time_context>"
                        },
                        {
                            "type": "input_text",
                            "text": "<codex_apps_client_time_context><timezone>KeepMe</timezone></codex_apps_client_time_context>"
                        }
                    ]
                }
            ],
            "tools": [
                {"type": "web_search", "user_location": {"type": "approximate", "country": "CN"}},
                {"type": "function", "name": "shell"}
            ]
        });

        let result = apply_codex_location_alignment_policy(
            &transport,
            "openai:responses",
            &context,
            &mut body,
        );

        assert!(result.was_applied());
        assert_eq!(body["request_country"], json!("US"));
        let env_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(env_text.contains("<current_date>2026-12-16</current_date>"));
        assert!(env_text.contains("<timezone>America/New_York</timezone>"));
        assert_eq!(
            body["input"][1]["content"][0]["text"],
            json!("<codex_apps_client_time_context><timezone>America/New_York</timezone></codex_apps_client_time_context>")
        );
        assert_eq!(
            body["input"][1]["content"][1]["text"],
            json!("<codex_apps_client_time_context><timezone>KeepMe</timezone></codex_apps_client_time_context>")
        );
        assert_eq!(
            body["tools"][0]["user_location"],
            json!({
                "type": "approximate",
                "country": "US",
                "region": "Ohio",
                "city": "Piketon",
                "timezone": "America/New_York"
            })
        );
        assert!(body["tools"][1].get("user_location").is_none());
    }

    #[test]
    fn key_proxy_location_overrides_provider_default_location() {
        let transport = sample_codex_transport(
            json!({
                "codex": {
                    "request_country_mode": "follow_location",
                    "align_location_fields_enabled": true,
                    "location": {
                        "country": "US",
                        "region": "Ohio",
                        "city": "Piketon",
                        "timezone": "America/New_York"
                    }
                }
            }),
            Some(json!({
                "url": "http://proxy.example:8080",
                "location": {
                    "country": "JP",
                    "region": "Tokyo",
                    "city": "Tokyo",
                    "timezone": "Asia/Tokyo"
                }
            })),
        );
        let context = ProviderOutboundRequestContext::new("turn-1", 1_700_000_000_000);
        let mut body = json!({"model": "gpt-5.4", "request_country": "CN"});

        let result = apply_codex_location_alignment_policy(
            &transport,
            "openai:responses",
            &context,
            &mut body,
        );

        assert!(result.was_applied());
        assert_eq!(body["request_country"], json!("JP"));
    }

    #[test]
    fn rejects_invalid_country_and_timezone_values() {
        assert!(validate_codex_country_code("USA", "request_country").is_err());
        assert!(validate_codex_request_location(&json!({
            "country": "US",
            "region": "Ohio",
            "city": "Piketon",
            "timezone": "America/<script>"
        }))
        .is_err());
    }
}

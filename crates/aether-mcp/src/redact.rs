use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const SAFE_KEY_NAMES: &[&str] = &[
    "token_type",
    "token_count",
    "total_tokens",
    "input_tokens",
    "output_tokens",
    "prompt_tokens",
    "completion_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "max_tokens",
    "max_output_tokens",
    "max_completion_tokens",
    "has_refresh_token",
    "has_access_token",
    "key_id",
    "key_ids",
    "key_name",
    "key_count",
    "api_key_id",
    "api_key_ids",
    "api_key_name",
    "api_key_prefix",
    "key_prefix",
    "provider_key_id",
    "provider_key_name",
    "auth_type",
    "auth_method",
];

const SECRET_EXACT_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "encrypted_api_key",
    "encrypted_auth_config",
    "access_token",
    "accesstoken",
    "refresh_token",
    "refreshtoken",
    "id_token",
    "idtoken",
    "session_token",
    "client_secret",
    "secret",
    "password",
    "passwd",
    "private_key",
    "authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-goog-api-key",
    "bearer",
    "token",
];

pub fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

pub fn sha256_prefix12(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.trim().to_ascii_lowercase();
    if SAFE_KEY_NAMES.contains(&normalized.as_str()) {
        return false;
    }
    if SECRET_EXACT_KEYS.contains(&normalized.as_str()) {
        return true;
    }
    normalized.ends_with("_secret")
        || normalized.ends_with("_password")
        || normalized.ends_with("_api_key")
        || normalized.ends_with("_access_token")
        || normalized.ends_with("_refresh_token")
        || normalized.ends_with("_private_key")
        || normalized.ends_with("secretkey")
        || normalized.ends_with("apikey")
}

fn mask_header_or_secret_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once(' ') {
        if scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic") {
            return format!("{scheme} {}", mask_secret(rest));
        }
    }
    mask_secret(trimmed)
}

pub fn redact_json_secrets(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                if is_sensitive_key(key) {
                    let redacted = match val {
                        Value::Null => Value::Null,
                        Value::String(s) => Value::String(mask_header_or_secret_string(s)),
                        Value::Object(_) | Value::Array(_) => Value::String("[REDACTED]".into()),
                        other => other.clone(),
                    };
                    out.insert(key.clone(), redacted);
                } else {
                    out.insert(key.clone(), redact_json_secrets(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json_secrets).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::{mask_secret, redact_json_secrets, sha256_prefix12};
    use serde_json::json;

    #[test]
    fn masks_secrets_and_short_values() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("short"), "***");
        assert_eq!(mask_secret("12345678"), "***");
        assert_eq!(mask_secret("sk-1234567890abcdef"), "sk-1...cdef");
    }

    #[test]
    fn computes_stable_sha256_prefix12() {
        assert_eq!(sha256_prefix12("hello"), "2cf24dba5fb0");
        assert_eq!(sha256_prefix12("hello").len(), 12);
    }

    #[test]
    fn redacts_secret_fields_without_corrupting_safe_metadata() {
        let input = json!({
            "api_key": "sk-secret-1234567890",
            "api_key_id": "key-uuid-1",
            "api_key_name": "prod-key",
            "max_tokens": 4096,
            "nested": {
                "refresh_token": "1//0gREFRESH_TOKEN_VALUE",
                "headers": {
                    "Authorization": "Bearer ae-management-secret-9999",
                    "X-Api-Key": "secret-header-value",
                    "Content-Type": "application/json"
                }
            }
        });

        let redacted = redact_json_secrets(&input);
        assert_eq!(redacted["api_key"], "sk-s...7890");
        assert_eq!(redacted["api_key_id"], "key-uuid-1");
        assert_eq!(redacted["api_key_name"], "prod-key");
        assert_eq!(redacted["max_tokens"], 4096);
        assert_eq!(redacted["nested"]["refresh_token"], "1//0...ALUE");
        assert_eq!(
            redacted["nested"]["headers"]["Authorization"],
            "Bearer ae-m...9999"
        );
        assert_eq!(redacted["nested"]["headers"]["X-Api-Key"], "secr...alue");
        assert_eq!(
            redacted["nested"]["headers"]["Content-Type"],
            "application/json"
        );
    }
}

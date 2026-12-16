//! Encrypted runtime-KV cookie jar and LB routing-affinity store for Codex upstreams.
//!
//! Cookies are strictly filtered through `aether_provider_transport::codex_cookie` whitelists,
//! encrypted at rest with the gateway encryption key, and scoped by `(key_id, credential_fingerprint)`
//! so credential rotation or account switching never leaks cookies across accounts.
//!
//! Outbound `Cookie` headers are attached directly at the HTTP/WebSocket transport boundary and
//! are never written back to `ExecutionPlan.headers`, `report_context`, or usage capture logs.

use std::collections::BTreeMap;

use aether_crypto::{
    decrypt_python_fernet_ciphertext, encrypt_python_fernet_plaintext, DEVELOPMENT_ENCRYPTION_KEY,
};
use aether_provider_transport::{
    build_codex_cookie_header, codex_cookie_entries_ttl_secs, codex_cookie_url_origin,
    evict_codex_cookie_by_name, is_allowed_codex_cookie_url, merge_codex_cookie_entries,
    parse_codex_set_cookie_headers, CodexCookieEntry, CODEX_CF_CLEARANCE_COOKIE_NAME,
    CODEX_COOKIE_JAR_MAX_TTL_SECS, CODEX_LB_AFFINITY_MAX_TTL_SECS,
};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::clock::current_unix_secs;
use crate::{AppState, GatewayError};

const CODEX_COOKIE_JAR_KEY_PREFIX: &str = "aether:codex:cookie-jar:v1";
const CODEX_LB_AFFINITY_KEY_PREFIX: &str = "aether:codex:lb-affinity:v1";

fn find_header<'a>(headers: &'a BTreeMap<String, String>, target: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(target))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

fn sha256_prefix(input: &str, hex_chars: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(hex_chars);
    for byte in digest.iter() {
        if out.len() >= hex_chars {
            break;
        }
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out.truncate(hex_chars);
    out
}

pub(crate) fn is_codex_cookie_eligible(
    url: &str,
    headers: &BTreeMap<String, String>,
    provider_type: Option<&str>,
) -> bool {
    if !is_allowed_codex_cookie_url(url) {
        return false;
    }
    if let Some(provider_type) = provider_type {
        return provider_type.trim().eq_ignore_ascii_case("codex");
    }
    if url.to_ascii_lowercase().contains("chatgpt.com") {
        return true;
    }
    if find_header(headers, "chatgpt-account-id").is_some() {
        return true;
    }
    find_header(headers, "originator")
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("codex"))
}

fn credential_fingerprint(key_id: &str, headers: &BTreeMap<String, String>) -> String {
    if let Some(auth) = find_header(headers, "authorization") {
        return sha256_prefix(&format!("auth:{auth}"), 16);
    }
    sha256_prefix(&format!("key:{key_id}:no-auth"), 16)
}

fn cookie_jar_kv_key(key_id: &str, headers: &BTreeMap<String, String>) -> Option<String> {
    let key_id = key_id.trim();
    if key_id.is_empty() {
        return None;
    }
    let cred_fp = credential_fingerprint(key_id, headers);
    let key_hash = sha256_prefix(key_id, 16);
    Some(format!(
        "{CODEX_COOKIE_JAR_KEY_PREFIX}:{key_hash}:{cred_fp}"
    ))
}

fn lb_affinity_kv_key(
    url: &str,
    key_id: &str,
    headers: &BTreeMap<String, String>,
) -> Option<String> {
    let origin = codex_cookie_url_origin(url)?;
    let key_id = key_id.trim();
    if key_id.is_empty() {
        return None;
    }
    let session = find_header(headers, "session_id")
        .or_else(|| find_header(headers, "conversation_id"))
        .or_else(|| find_header(headers, "chatgpt-account-id"))
        .unwrap_or(key_id);
    let scope_hash = sha256_prefix(&format!("{origin}|{key_id}|{session}"), 24);
    Some(format!("{CODEX_LB_AFFINITY_KEY_PREFIX}:{scope_hash}"))
}

fn cookie_encryption_key(state: &AppState) -> &str {
    state
        .encryption_key()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEVELOPMENT_ENCRYPTION_KEY)
}

async fn load_encrypted_cookie_entries(
    state: &AppState,
    kv_key: &str,
) -> Result<Vec<CodexCookieEntry>, GatewayError> {
    let Some(ciphertext) = state.runtime_kv_get(kv_key).await? else {
        return Ok(Vec::new());
    };
    let encryption_key = cookie_encryption_key(state);
    let Ok(plaintext) = decrypt_python_fernet_ciphertext(encryption_key, &ciphertext) else {
        let _ = state.runtime_kv_del(kv_key).await;
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str::<Vec<CodexCookieEntry>>(&plaintext).unwrap_or_default())
}

async fn store_encrypted_cookie_entries(
    state: &AppState,
    kv_key: &str,
    entries: &[CodexCookieEntry],
    now_unix_secs: u64,
    max_ttl_secs: u64,
) -> Result<(), GatewayError> {
    let Some(ttl_secs) = codex_cookie_entries_ttl_secs(entries, now_unix_secs, max_ttl_secs) else {
        state.runtime_kv_del(kv_key).await?;
        return Ok(());
    };
    let plaintext = serde_json::to_string(entries).map_err(|err| {
        GatewayError::Internal(format!("codex cookie serialization failed: {err}"))
    })?;
    let encryption_key = cookie_encryption_key(state);
    let ciphertext = encrypt_python_fernet_plaintext(encryption_key, &plaintext)
        .map_err(|err| GatewayError::Internal(format!("codex cookie encryption failed: {err}")))?;
    state.runtime_kv_setex(kv_key, &ciphertext, ttl_secs).await
}

/// Resolve outbound `Cookie` header value for a Codex HTTP/WebSocket request.
/// Returns `None` for non-Codex or non-allowed origins, or when no valid cookies are cached.
pub(crate) async fn resolve_codex_outbound_cookie_header(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: &str,
    request_url: &str,
    request_headers: &BTreeMap<String, String>,
    existing_cookie_header: Option<&str>,
) -> Option<String> {
    if !is_codex_cookie_eligible(request_url, request_headers, provider_type) {
        return None;
    }
    let now = current_unix_secs();
    let account_entries = match cookie_jar_kv_key(key_id, request_headers) {
        Some(kv_key) => match load_encrypted_cookie_entries(state, &kv_key).await {
            Ok(entries) => entries,
            Err(error) => {
                warn!(
                    event_name = "codex_cookie_jar_read_failed",
                    log_type = "ops",
                    error = ?error,
                    "gateway failed to load Codex account cookie jar"
                );
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    let lb_entries = match lb_affinity_kv_key(request_url, key_id, request_headers) {
        Some(kv_key) => match load_encrypted_cookie_entries(state, &kv_key).await {
            Ok(entries) => entries,
            Err(error) => {
                warn!(
                    event_name = "codex_lb_affinity_read_failed",
                    log_type = "ops",
                    error = ?error,
                    "gateway failed to load Codex LB affinity cookies"
                );
                Vec::new()
            }
        },
        None => Vec::new(),
    };

    if account_entries.is_empty() && lb_entries.is_empty() {
        return None;
    }
    build_codex_cookie_header(
        request_url,
        &account_entries,
        &lb_entries,
        existing_cookie_header,
        now,
    )
}

/// Persist whitelisted account cookies and LB affinity cookies from upstream `Set-Cookie` headers.
pub(crate) async fn record_codex_response_set_cookies(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: &str,
    request_url: &str,
    request_headers: &BTreeMap<String, String>,
    raw_set_cookie_headers: &[String],
) {
    if raw_set_cookie_headers.is_empty()
        || !is_codex_cookie_eligible(request_url, request_headers, provider_type)
    {
        return;
    }
    let now = current_unix_secs();
    let parsed = parse_codex_set_cookie_headers(request_url, raw_set_cookie_headers, now);
    if parsed.is_empty() {
        return;
    }

    if !parsed.account_upserts.is_empty() || !parsed.account_removals.is_empty() {
        if let Some(kv_key) = cookie_jar_kv_key(key_id, request_headers) {
            let existing = load_encrypted_cookie_entries(state, &kv_key)
                .await
                .unwrap_or_default();
            let merged = merge_codex_cookie_entries(
                existing,
                &parsed.account_upserts,
                &parsed.account_removals,
                now,
            );
            if let Err(error) = store_encrypted_cookie_entries(
                state,
                &kv_key,
                &merged,
                now,
                CODEX_COOKIE_JAR_MAX_TTL_SECS,
            )
            .await
            {
                warn!(
                    event_name = "codex_cookie_jar_write_failed",
                    log_type = "ops",
                    error = ?error,
                    "gateway failed to persist Codex account cookie jar"
                );
            }
        }
    }

    if !parsed.lb_upserts.is_empty() || !parsed.lb_removals.is_empty() {
        if let Some(kv_key) = lb_affinity_kv_key(request_url, key_id, request_headers) {
            let existing = load_encrypted_cookie_entries(state, &kv_key)
                .await
                .unwrap_or_default();
            let merged =
                merge_codex_cookie_entries(existing, &parsed.lb_upserts, &parsed.lb_removals, now);
            if let Err(error) = store_encrypted_cookie_entries(
                state,
                &kv_key,
                &merged,
                now,
                CODEX_LB_AFFINITY_MAX_TTL_SECS,
            )
            .await
            {
                warn!(
                    event_name = "codex_lb_affinity_write_failed",
                    log_type = "ops",
                    error = ?error,
                    "gateway failed to persist Codex LB affinity cookies"
                );
            }
        }
    }
}

/// Evict stale `cf_clearance` from the account cookie jar when Cloudflare challenges the account.
pub(crate) async fn evict_codex_cf_clearance_cookie(
    state: &AppState,
    key_id: &str,
    request_headers: &BTreeMap<String, String>,
) {
    let Some(kv_key) = cookie_jar_kv_key(key_id, request_headers) else {
        return;
    };
    let Ok(mut entries) = load_encrypted_cookie_entries(state, &kv_key).await else {
        return;
    };
    if !evict_codex_cookie_by_name(&mut entries, CODEX_CF_CLEARANCE_COOKIE_NAME) {
        return;
    }
    let now = current_unix_secs();
    if let Err(error) =
        store_encrypted_cookie_entries(state, &kv_key, &entries, now, CODEX_COOKIE_JAR_MAX_TTL_SECS)
            .await
    {
        warn!(
            event_name = "codex_cookie_jar_evict_failed",
            log_type = "ops",
            error = ?error,
            "gateway failed to evict stale cf_clearance cookie"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cookie_jar_isolates_by_credential_and_evicts_cf_clearance() {
        let state = AppState::new().expect("gateway state should build");
        let url = "https://chatgpt.com/backend-api/codex/responses";
        let headers_a = BTreeMap::from([
            ("authorization".to_string(), "Bearer token-a".to_string()),
            ("chatgpt-account-id".to_string(), "acct-1".to_string()),
            ("session_id".to_string(), "sess-1".to_string()),
        ]);
        let headers_b = BTreeMap::from([
            ("authorization".to_string(), "Bearer token-b".to_string()),
            ("chatgpt-account-id".to_string(), "acct-1".to_string()),
            ("session_id".to_string(), "sess-1".to_string()),
        ]);

        record_codex_response_set_cookies(
            &state,
            Some("codex"),
            "key-1",
            url,
            &headers_a,
            &[
                "oai-did=did-alpha; Path=/; Max-Age=3600; Secure".to_string(),
                "cf_clearance=cf-1; Path=/; Max-Age=3600; Secure".to_string(),
                "__oailb=backend-7; Path=/; Max-Age=1800; Secure".to_string(),
                "ignored_cookie=nope; Path=/; Max-Age=3600; Secure".to_string(),
            ],
        )
        .await;

        let cookie_a = resolve_codex_outbound_cookie_header(
            &state,
            Some("codex"),
            "key-1",
            url,
            &headers_a,
            None,
        )
        .await
        .expect("credential A should receive its cookies");
        assert!(cookie_a.contains("oai-did=did-alpha"));
        assert!(cookie_a.contains("cf_clearance=cf-1"));
        assert!(cookie_a.contains("__oailb=backend-7"));
        assert!(!cookie_a.contains("ignored_cookie"));

        // Rotated credential token must not inherit the old account cookie jar.
        let cookie_b = resolve_codex_outbound_cookie_header(
            &state,
            Some("codex"),
            "key-1",
            url,
            &headers_b,
            None,
        )
        .await
        .unwrap_or_default();
        assert!(!cookie_b.contains("oai-did=did-alpha"));
        assert!(!cookie_b.contains("cf_clearance=cf-1"));

        // Evicting cf_clearance keeps oai-did intact.
        evict_codex_cf_clearance_cookie(&state, "key-1", &headers_a).await;
        let cookie_after_evict = resolve_codex_outbound_cookie_header(
            &state,
            Some("codex"),
            "key-1",
            url,
            &headers_a,
            None,
        )
        .await
        .expect("oai-did and LB cookie should remain");
        assert!(cookie_after_evict.contains("oai-did=did-alpha"));
        assert!(!cookie_after_evict.contains("cf_clearance"));
    }
}

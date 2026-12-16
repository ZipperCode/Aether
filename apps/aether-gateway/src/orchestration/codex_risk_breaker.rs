//! Short-lived runtime risk breaker for Codex Cloudflare challenges and empty 404 path blocks.
//!
//! Cloudflare 403 challenges and edge empty 404 responses are transient anti-bot or edge-path
//! disruptions, not permanent credential revocations.  This module tracks short streaks in
//! `runtime_kv`, installs progressive cooldowns (`10s -> 30s -> 90s -> 120s`, respecting
//! `Retry-After`), evicts stale `cf_clearance` cookies on challenge, and clears streaks on
//! any subsequent 2xx response.

use std::collections::BTreeMap;

use serde_json::json;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::codex_cookie_jar::evict_codex_cf_clearance_cookie;
use crate::clock::current_unix_secs;
use crate::{AppState, GatewayError};

const CODEX_CF_STREAK_KEY_PREFIX: &str = "aether:codex:cf-streak:v1";
const CODEX_CF_404_STREAK_KEY_PREFIX: &str = "aether:codex:cf-404-streak:v1";
const CODEX_CF_COOLDOWN_KEY_PREFIX: &str = "aether:codex:cf-cooldown:v1";

const CODEX_CF_STREAK_TTL_SECS: u64 = 60 * 60;
const CODEX_CF_404_STREAK_TTL_SECS: u64 = 15 * 60;
const CODEX_CF_RETRY_AFTER_CAP_SECS: u64 = 10 * 60;
const CODEX_CF_404_BLOCK_THRESHOLD: u64 = 3;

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

fn find_header<'a>(headers: &'a BTreeMap<String, String>, target: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(target))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

fn is_codex_provider(provider_type: Option<&str>) -> bool {
    provider_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("codex"))
}

fn risk_scope_tokens(
    key_id: Option<&str>,
    request_headers: Option<&BTreeMap<String, String>>,
) -> Vec<String> {
    let mut tokens = Vec::with_capacity(2);
    if let Some(account_id) = request_headers.and_then(|h| find_header(h, "chatgpt-account-id")) {
        tokens.push(format!("acct:{}", sha256_prefix(account_id, 24)));
    }
    if let Some(key_id) = key_id.map(str::trim).filter(|value| !value.is_empty()) {
        tokens.push(format!("key:{}", sha256_prefix(key_id, 24)));
    }
    tokens
}

fn streak_key(prefix: &str, scope: &str) -> String {
    format!("{prefix}:{scope}")
}

fn cooldown_key(scope: &str) -> String {
    format!("{CODEX_CF_COOLDOWN_KEY_PREFIX}:{scope}")
}

pub(crate) fn codex_cf_challenge_backoff_secs(streak: u64) -> u64 {
    match streak {
        0 | 1 => 10,
        2 => 30,
        3 => 90,
        _ => 120,
    }
}

pub(crate) fn codex_cf_404_backoff_secs(streak: u64) -> Option<u64> {
    if streak < CODEX_CF_404_BLOCK_THRESHOLD {
        return None;
    }
    Some(match streak {
        3 => 30,
        4 => 90,
        _ => 120,
    })
}

fn parse_retry_after_secs(
    response_headers: Option<&BTreeMap<String, String>>,
    now_unix_secs: u64,
) -> Option<u64> {
    let raw = response_headers.and_then(|h| find_header(h, "retry-after"))?;
    if let Ok(seconds) = raw.parse::<u64>() {
        return (seconds > 0).then_some(seconds.min(CODEX_CF_RETRY_AFTER_CAP_SECS));
    }
    let parsed = httpdate::parse_http_date(raw).ok()?;
    let target_secs = parsed.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    target_secs
        .checked_sub(now_unix_secs)
        .filter(|secs| *secs > 0)
        .map(|secs| secs.min(CODEX_CF_RETRY_AFTER_CAP_SECS))
}

async fn increment_streak(
    state: &AppState,
    prefix: &str,
    scopes: &[String],
    ttl_secs: u64,
) -> Result<u64, GatewayError> {
    let mut max_streak = 0_u64;
    for scope in scopes {
        let key = streak_key(prefix, scope);
        let current = state
            .runtime_kv_get(&key)
            .await?
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let next = current.saturating_add(1);
        state
            .runtime_kv_setex(&key, &next.to_string(), ttl_secs)
            .await?;
        max_streak = max_streak.max(next);
    }
    Ok(max_streak)
}

async fn install_cooldown(
    state: &AppState,
    scopes: &[String],
    reason: &str,
    streak: u64,
    cooldown_secs: u64,
    now_unix_secs: u64,
) -> Result<(), GatewayError> {
    let payload = json!({
        "reason": reason,
        "streak": streak,
        "cooldown_secs": cooldown_secs,
        "retry_until_unix_secs": now_unix_secs.saturating_add(cooldown_secs),
    })
    .to_string();
    for scope in scopes {
        state
            .runtime_kv_setex(&cooldown_key(scope), &payload, cooldown_secs)
            .await?;
    }
    Ok(())
}

/// Record a Codex Cloudflare 403 challenge: evict stale `cf_clearance`, escalate streak,
/// and install progressive short cooldown (`10s -> 30s -> 90s -> 120s`, respecting `Retry-After`).
pub(crate) async fn record_codex_cloudflare_challenge(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: Option<&str>,
    request_headers: &BTreeMap<String, String>,
    response_headers: Option<&BTreeMap<String, String>>,
) -> Result<Option<u64>, GatewayError> {
    if !is_codex_provider(provider_type) {
        return Ok(None);
    }
    if let Some(key_id) = key_id.map(str::trim).filter(|value| !value.is_empty()) {
        evict_codex_cf_clearance_cookie(state, key_id, request_headers).await;
    }
    let scopes = risk_scope_tokens(key_id, Some(request_headers));
    if scopes.is_empty() {
        return Ok(None);
    }
    let now = current_unix_secs();
    let streak = increment_streak(
        state,
        CODEX_CF_STREAK_KEY_PREFIX,
        &scopes,
        CODEX_CF_STREAK_TTL_SECS,
    )
    .await?;
    let retry_after = parse_retry_after_secs(response_headers, now).unwrap_or(0);
    let cooldown_secs = codex_cf_challenge_backoff_secs(streak).max(retry_after);
    install_cooldown(
        state,
        &scopes,
        "cloudflare_challenge",
        streak,
        cooldown_secs,
        now,
    )
    .await?;
    info!(
        event_name = "codex_cloudflare_challenge_cooldown",
        log_type = "ops",
        key_id = key_id.unwrap_or(""),
        streak,
        cooldown_secs,
        "installed short progressive cooldown after Codex Cloudflare 403 challenge"
    );
    Ok(Some(cooldown_secs))
}

/// Record a Codex Cloudflare empty 404 response.  After 3 consecutive occurrences, installs a
/// short progressive cooldown to prevent one path-blocked account from amplifying 404 failures.
pub(crate) async fn record_codex_cloudflare_empty_404(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: Option<&str>,
    request_headers: &BTreeMap<String, String>,
) -> Result<Option<u64>, GatewayError> {
    if !is_codex_provider(provider_type) {
        return Ok(None);
    }
    let scopes = risk_scope_tokens(key_id, Some(request_headers));
    if scopes.is_empty() {
        return Ok(None);
    }
    let now = current_unix_secs();
    let streak = increment_streak(
        state,
        CODEX_CF_404_STREAK_KEY_PREFIX,
        &scopes,
        CODEX_CF_404_STREAK_TTL_SECS,
    )
    .await?;
    let Some(cooldown_secs) = codex_cf_404_backoff_secs(streak) else {
        return Ok(None);
    };
    install_cooldown(
        state,
        &scopes,
        "cloudflare_empty_404",
        streak,
        cooldown_secs,
        now,
    )
    .await?;
    warn!(
        event_name = "codex_cloudflare_404_path_blocked",
        log_type = "ops",
        key_id = key_id.unwrap_or(""),
        streak,
        cooldown_secs,
        "installed short cooldown after consecutive Codex Cloudflare empty 404 responses"
    );
    Ok(Some(cooldown_secs))
}

/// Clear Cloudflare challenge / empty-404 streaks and active cooldown after a 2xx Codex response.
pub(crate) async fn clear_codex_risk_breaker_on_success(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: Option<&str>,
    request_headers: Option<&BTreeMap<String, String>>,
) -> Result<(), GatewayError> {
    if !is_codex_provider(provider_type) {
        return Ok(());
    }
    let scopes = risk_scope_tokens(key_id, request_headers);
    for scope in scopes {
        let _ = state
            .runtime_kv_del(&streak_key(CODEX_CF_STREAK_KEY_PREFIX, &scope))
            .await;
        let _ = state
            .runtime_kv_del(&streak_key(CODEX_CF_404_STREAK_KEY_PREFIX, &scope))
            .await;
        let _ = state.runtime_kv_del(&cooldown_key(&scope)).await;
    }
    Ok(())
}

/// Check whether a Codex candidate is temporarily cooled down due to Cloudflare challenge or
/// repeated empty-404 path blocks.
pub(crate) async fn codex_risk_breaker_blocks_candidate(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: Option<&str>,
    request_headers: &BTreeMap<String, String>,
) -> Result<bool, GatewayError> {
    if !is_codex_provider(provider_type) {
        return Ok(false);
    }
    for scope in risk_scope_tokens(key_id, Some(request_headers)) {
        if state.runtime_kv_exists(&cooldown_key(&scope)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn log_codex_risk_breaker_error(action: &str, error: &GatewayError) {
    warn!(
        event_name = "codex_risk_breaker_kv_error",
        log_type = "ops",
        action,
        error = ?error,
        "gateway Codex risk breaker runtime_kv operation failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cloudflare_challenge_escalates_respects_retry_after_and_clears_on_success() {
        let state = AppState::new().expect("gateway state should build");
        let req_headers =
            BTreeMap::from([("chatgpt-account-id".to_string(), "acct-cf-1".to_string())]);

        let first = record_codex_cloudflare_challenge(
            &state,
            Some("codex"),
            Some("key-1"),
            &req_headers,
            None,
        )
        .await
        .expect("first challenge");
        assert_eq!(first, Some(10));

        // Same ChatGPT account via another key shares the cooldown.
        assert!(codex_risk_breaker_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-2"),
            &req_headers
        )
        .await
        .expect("check blocked"));

        let retry_after = BTreeMap::from([("Retry-After".to_string(), "45".to_string())]);
        let second = record_codex_cloudflare_challenge(
            &state,
            Some("codex"),
            Some("key-1"),
            &req_headers,
            Some(&retry_after),
        )
        .await
        .expect("second challenge");
        assert_eq!(second, Some(45));

        let third = record_codex_cloudflare_challenge(
            &state,
            Some("codex"),
            Some("key-1"),
            &req_headers,
            None,
        )
        .await
        .expect("third challenge");
        assert_eq!(third, Some(90));

        let fourth = record_codex_cloudflare_challenge(
            &state,
            Some("codex"),
            Some("key-1"),
            &req_headers,
            None,
        )
        .await
        .expect("fourth challenge");
        assert_eq!(fourth, Some(120));

        clear_codex_risk_breaker_on_success(
            &state,
            Some("codex"),
            Some("key-1"),
            Some(&req_headers),
        )
        .await
        .expect("clear on success");
        assert!(!codex_risk_breaker_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-1"),
            &req_headers
        )
        .await
        .expect("unblocked after success"));
    }

    #[tokio::test]
    async fn cloudflare_empty_404_blocks_only_after_three_consecutive_hits() {
        let state = AppState::new().expect("gateway state should build");
        let req_headers = BTreeMap::new();

        assert_eq!(
            record_codex_cloudflare_empty_404(&state, Some("codex"), Some("key-404"), &req_headers)
                .await
                .unwrap(),
            None
        );
        assert!(!codex_risk_breaker_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-404"),
            &req_headers
        )
        .await
        .unwrap());
        assert_eq!(
            record_codex_cloudflare_empty_404(&state, Some("codex"), Some("key-404"), &req_headers)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            record_codex_cloudflare_empty_404(&state, Some("codex"), Some("key-404"), &req_headers)
                .await
                .unwrap(),
            Some(30)
        );
        assert!(codex_risk_breaker_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-404"),
            &req_headers
        )
        .await
        .unwrap());
    }
}

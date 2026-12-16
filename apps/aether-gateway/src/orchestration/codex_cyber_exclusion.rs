//! Session-scoped account exclusion for Codex `cyber_policy` rejections.
//!
//! When routing policy enables `cyber_continue_failover`, a `cyber_policy`
//! rejection on one Codex key excludes only that key for the current client
//! session for 60 minutes without poisoning the key globally for other
//! sessions. Once any candidate succeeds for the session, the exclusions are
//! cleared immediately.

use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::{AppState, GatewayError};

pub(crate) const CODEX_CYBER_SESSION_HASH_REPORT_FIELD: &str = "codex_cyber_session_hash";

const CODEX_CYBER_EXCL_KEY_PREFIX: &str = "aether:codex:cyber-excl:v1";
const CODEX_CYBER_EXCL_INDEX_PREFIX: &str = "aether:codex:cyber-excl-keys:v1";
const CODEX_CYBER_EXCL_TTL_SECONDS: u64 = 60 * 60;
const CODEX_CYBER_EXCL_MAX_TRACKED_KEYS: usize = 64;

/// Computes a non-sensitive deterministic session digest for `cyber_policy` exclusions.
pub(crate) fn codex_cyber_session_hash_for_client_session(session_id: &str) -> Option<String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(b"aether-codex-cyber-session-v1\0");
    digest.update((trimmed.len() as u64).to_le_bytes());
    digest.update(trimmed.as_bytes());
    Some(format!("{:x}", digest.finalize()))
}

fn exclusion_kv_key(session_hash: &str, key_id: &str) -> String {
    format!("{CODEX_CYBER_EXCL_KEY_PREFIX}:{session_hash}:{key_id}")
}

fn exclusion_index_kv_key(session_hash: &str) -> String {
    format!("{CODEX_CYBER_EXCL_INDEX_PREFIX}:{session_hash}")
}

fn session_hash_from_report_context(report_context: Option<&Value>) -> Option<&str> {
    report_context
        .and_then(|ctx| ctx.get(CODEX_CYBER_SESSION_HASH_REPORT_FIELD))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) async fn record_codex_cyber_policy_session_exclusion(
    state: &AppState,
    report_context: Option<&Value>,
    key_id: &str,
) -> Result<bool, GatewayError> {
    let key_id = key_id.trim();
    if key_id.is_empty() {
        return Ok(false);
    }
    let Some(session_hash) = session_hash_from_report_context(report_context) else {
        return Ok(false);
    };

    let kv_key = exclusion_kv_key(session_hash, key_id);
    state
        .runtime_kv_setex(&kv_key, "1", CODEX_CYBER_EXCL_TTL_SECONDS)
        .await?;

    let index_key = exclusion_index_kv_key(session_hash);
    let mut tracked_keys: Vec<String> = state
        .runtime_kv_get(&index_key)
        .await?
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default();
    if !tracked_keys.iter().any(|existing| existing == key_id) {
        if tracked_keys.len() >= CODEX_CYBER_EXCL_MAX_TRACKED_KEYS {
            tracked_keys.remove(0);
        }
        tracked_keys.push(key_id.to_string());
    }
    if let Ok(serialized) = serde_json::to_string(&tracked_keys) {
        state
            .runtime_kv_setex(&index_key, &serialized, CODEX_CYBER_EXCL_TTL_SECONDS)
            .await?;
    }

    info!(
        event_name = "codex_cyber_policy_session_exclusion_recorded",
        log_type = "event",
        key_id,
        ttl_seconds = CODEX_CYBER_EXCL_TTL_SECONDS,
        "gateway excluded Codex key for current client session after cyber_policy rejection"
    );
    Ok(true)
}

pub(crate) async fn codex_cyber_policy_blocks_candidate(
    state: &AppState,
    provider_type: Option<&str>,
    key_id: Option<&str>,
    report_context: Option<&Value>,
) -> Result<bool, GatewayError> {
    if !provider_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("codex")) {
        return Ok(false);
    }
    let Some(key_id) = key_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(false);
    };
    let Some(session_hash) = session_hash_from_report_context(report_context) else {
        return Ok(false);
    };

    state
        .runtime_kv_exists(&exclusion_kv_key(session_hash, key_id))
        .await
}

pub(crate) async fn clear_codex_cyber_policy_session_exclusions(
    state: &AppState,
    report_context: Option<&Value>,
) -> Result<usize, GatewayError> {
    let Some(session_hash) = session_hash_from_report_context(report_context) else {
        return Ok(0);
    };
    let index_key = exclusion_index_kv_key(session_hash);
    let Some(raw) = state.runtime_kv_getdel(&index_key).await? else {
        return Ok(0);
    };
    let tracked_keys: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    let mut cleared = 0usize;
    for key_id in tracked_keys {
        if state
            .runtime_kv_del(&exclusion_kv_key(session_hash, key_id.as_str()))
            .await?
        {
            cleared += 1;
        }
    }
    Ok(cleared)
}

pub(crate) fn log_codex_cyber_policy_exclusion_error(action: &str, error: &GatewayError) {
    warn!(
        event_name = "codex_cyber_policy_session_exclusion_error",
        log_type = "ops",
        action,
        error = ?error,
        "gateway failed to access Codex cyber_policy session exclusion state; failing open"
    );
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn cyber_policy_exclusion_is_session_scoped_and_clears_on_success() {
        let state = AppState::new().expect("gateway state should build");
        let sess_a = codex_cyber_session_hash_for_client_session("session-alpha").unwrap();
        let sess_b = codex_cyber_session_hash_for_client_session("session-beta").unwrap();
        let ctx_a = json!({ CODEX_CYBER_SESSION_HASH_REPORT_FIELD: sess_a });
        let ctx_b = json!({ CODEX_CYBER_SESSION_HASH_REPORT_FIELD: sess_b });

        assert!(
            record_codex_cyber_policy_session_exclusion(&state, Some(&ctx_a), "key-1")
                .await
                .unwrap()
        );
        assert!(codex_cyber_policy_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-1"),
            Some(&ctx_a)
        )
        .await
        .unwrap());
        // Other keys in the same session and the same key in another session stay eligible.
        assert!(!codex_cyber_policy_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-2"),
            Some(&ctx_a)
        )
        .await
        .unwrap());
        assert!(!codex_cyber_policy_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-1"),
            Some(&ctx_b)
        )
        .await
        .unwrap());
        assert!(!codex_cyber_policy_blocks_candidate(
            &state,
            Some("openai"),
            Some("key-1"),
            Some(&ctx_a)
        )
        .await
        .unwrap());

        let cleared = clear_codex_cyber_policy_session_exclusions(&state, Some(&ctx_a))
            .await
            .unwrap();
        assert_eq!(cleared, 1);
        assert!(!codex_cyber_policy_blocks_candidate(
            &state,
            Some("codex"),
            Some("key-1"),
            Some(&ctx_a)
        )
        .await
        .unwrap());
    }
}

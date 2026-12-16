//! Runtime KV auto-freeze store and background probe recovery for pool error-protection rules.
//!
//! When an upstream error matches a provider's `pool_advanced.error_protection` rule, the affected
//! key is frozen in `runtime_kv` for the configured `cooldown_seconds` without permanently marking
//! the credential invalid or deleting it.  When `auto_probe_recovery` is enabled on the matched
//! rule, the periodic pool probe worker checks due frozen keys and unfreezes them as soon as a
//! quota/account probe succeeds.

use std::collections::BTreeMap;

use aether_provider_pool::{
    match_pool_error_protection, PoolErrorProtectionConfig, PoolErrorProtectionRule,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::admin_api::{
    provider_quota_refresh_endpoint_for_provider, provider_type_supports_quota_refresh,
    refresh_provider_pool_quota_locally, AdminAppState, QuotaRefreshSource,
};
use crate::clock::current_unix_secs;
use crate::{AppState, GatewayError};

const POOL_ERROR_FREEZE_KEY_PREFIX: &str = "aether:pool:error-freeze:v1";
const POOL_ERROR_FREEZE_INDEX_KEY: &str = "aether:pool:error-freeze-index:v1";
const POOL_ERROR_FREEZE_INDEX_TTL_SECS: u64 = 24 * 60 * 60;
const POOL_ERROR_FREEZE_INDEX_MAX_ENTRIES: usize = 500;
const POOL_ERROR_FREEZE_MIN_SETTLE_SECS: u64 = 30;
const POOL_ERROR_FREEZE_MAX_PROBES_PER_TICK: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PoolErrorFreezeRecord {
    pub(crate) provider_id: String,
    pub(crate) key_id: String,
    pub(crate) rule_id: String,
    pub(crate) rule_name: String,
    pub(crate) status_code: u16,
    pub(crate) frozen_at_unix_secs: u64,
    pub(crate) expires_at_unix_secs: u64,
    pub(crate) auto_probe_recovery: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FreezeIndexEntry {
    provider_id: String,
    key_id: String,
    frozen_at_unix_secs: u64,
    expires_at_unix_secs: u64,
}

fn freeze_kv_key(provider_id: &str, key_id: &str) -> Option<String> {
    let provider_id = provider_id.trim();
    let key_id = key_id.trim();
    if provider_id.is_empty() || key_id.is_empty() {
        return None;
    }
    Some(format!(
        "{POOL_ERROR_FREEZE_KEY_PREFIX}:{provider_id}:{key_id}"
    ))
}

fn index_entry_key(provider_id: &str, key_id: &str) -> String {
    format!("{provider_id}:{key_id}")
}

async fn load_freeze_index(
    state: &AppState,
    now_unix_secs: u64,
) -> Result<BTreeMap<String, FreezeIndexEntry>, GatewayError> {
    let Some(raw) = state.runtime_kv_get(POOL_ERROR_FREEZE_INDEX_KEY).await? else {
        return Ok(BTreeMap::new());
    };
    let mut map =
        serde_json::from_str::<BTreeMap<String, FreezeIndexEntry>>(&raw).unwrap_or_default();
    map.retain(|_, entry| entry.expires_at_unix_secs > now_unix_secs);
    Ok(map)
}

async fn save_freeze_index(
    state: &AppState,
    mut map: BTreeMap<String, FreezeIndexEntry>,
    now_unix_secs: u64,
) -> Result<(), GatewayError> {
    map.retain(|_, entry| entry.expires_at_unix_secs > now_unix_secs);
    if map.is_empty() {
        let _ = state.runtime_kv_del(POOL_ERROR_FREEZE_INDEX_KEY).await;
        return Ok(());
    }
    while map.len() > POOL_ERROR_FREEZE_INDEX_MAX_ENTRIES {
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, entry)| entry.frozen_at_unix_secs)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        } else {
            break;
        }
    }
    let payload = serde_json::to_string(&map).map_err(|err| {
        GatewayError::Internal(format!(
            "pool error freeze index serialization failed: {err}"
        ))
    })?;
    state
        .runtime_kv_setex(
            POOL_ERROR_FREEZE_INDEX_KEY,
            &payload,
            POOL_ERROR_FREEZE_INDEX_TTL_SECS,
        )
        .await
}

/// Evaluate provider error-protection rules and freeze the key in `runtime_kv` if matched.
/// Returns the matched rule when a freeze was installed.
pub(crate) async fn evaluate_and_freeze_pool_error_protection<'a>(
    state: &AppState,
    config: Option<&'a PoolErrorProtectionConfig>,
    provider_id: &str,
    key_id: &str,
    status_code: u16,
    response_text: Option<&str>,
) -> Result<Option<&'a PoolErrorProtectionRule>, GatewayError> {
    let Some(config) = config else {
        return Ok(None);
    };
    let Some(rule) = match_pool_error_protection(config, status_code, response_text) else {
        return Ok(None);
    };
    freeze_pool_key_for_error_protection(state, provider_id, key_id, rule, status_code).await?;
    Ok(Some(rule))
}

pub(crate) async fn freeze_pool_key_for_error_protection(
    state: &AppState,
    provider_id: &str,
    key_id: &str,
    rule: &PoolErrorProtectionRule,
    status_code: u16,
) -> Result<(), GatewayError> {
    let Some(kv_key) = freeze_kv_key(provider_id, key_id) else {
        return Ok(());
    };
    let now = current_unix_secs();
    let expires_at = now.saturating_add(rule.cooldown_seconds);
    let record = PoolErrorFreezeRecord {
        provider_id: provider_id.trim().to_string(),
        key_id: key_id.trim().to_string(),
        rule_id: rule.id.clone(),
        rule_name: rule.name.clone(),
        status_code,
        frozen_at_unix_secs: now,
        expires_at_unix_secs: expires_at,
        auto_probe_recovery: rule.auto_probe_recovery,
    };
    let payload = serde_json::to_string(&record).map_err(|err| {
        GatewayError::Internal(format!("pool error freeze serialization failed: {err}"))
    })?;
    state
        .runtime_kv_setex(&kv_key, &payload, rule.cooldown_seconds)
        .await?;

    if rule.auto_probe_recovery {
        let mut index = load_freeze_index(state, now).await.unwrap_or_default();
        index.insert(
            index_entry_key(record.provider_id.as_str(), record.key_id.as_str()),
            FreezeIndexEntry {
                provider_id: record.provider_id.clone(),
                key_id: record.key_id.clone(),
                frozen_at_unix_secs: now,
                expires_at_unix_secs: expires_at,
            },
        );
        save_freeze_index(state, index, now).await?;
    }

    info!(
        event_name = "pool_error_protection_frozen",
        log_type = "ops",
        provider_id = %record.provider_id,
        key_id = %record.key_id,
        rule_id = %record.rule_id,
        rule_name = %record.rule_name,
        status_code,
        cooldown_seconds = rule.cooldown_seconds,
        auto_probe_recovery = rule.auto_probe_recovery,
        "froze pool key after matching error protection rule"
    );
    Ok(())
}

pub(crate) async fn pool_error_freeze_blocks_candidate(
    state: &AppState,
    provider_id: Option<&str>,
    key_id: Option<&str>,
) -> Result<bool, GatewayError> {
    let (Some(provider_id), Some(key_id)) = (provider_id, key_id) else {
        return Ok(false);
    };
    let Some(kv_key) = freeze_kv_key(provider_id, key_id) else {
        return Ok(false);
    };
    state.runtime_kv_exists(&kv_key).await
}

pub(crate) async fn clear_pool_error_freeze(
    state: &AppState,
    provider_id: Option<&str>,
    key_id: Option<&str>,
) -> Result<(), GatewayError> {
    let (Some(provider_id), Some(key_id)) = (provider_id, key_id) else {
        return Ok(());
    };
    let Some(kv_key) = freeze_kv_key(provider_id, key_id) else {
        return Ok(());
    };
    let existed = state.runtime_kv_del(&kv_key).await?;
    if existed {
        let now = current_unix_secs();
        let mut index = load_freeze_index(state, now).await.unwrap_or_default();
        if index
            .remove(&index_entry_key(provider_id.trim(), key_id.trim()))
            .is_some()
        {
            let _ = save_freeze_index(state, index, now).await;
        }
    }
    Ok(())
}

fn probe_payload_indicates_healthy_key(key_id: &str, payload: Option<&Value>) -> bool {
    let Some(results) = payload
        .and_then(|value| value.get("results"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let Some(item) = results.iter().find(|item| {
        item.get("key_id")
            .and_then(Value::as_str)
            .is_some_and(|value| value == key_id)
    }) else {
        return false;
    };
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let auto_removed = item
        .get("auto_removed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exhausted = item
        .get("exhausted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    matches!(status.as_str(), "ok" | "success" | "refreshed") && !auto_removed && !exhausted
}

/// Probe due frozen keys (with `auto_probe_recovery = true`) using the existing quota/account
/// probe pipeline and unfreeze any key that succeeds.
pub(crate) async fn run_pool_error_freeze_recovery_once(state: &AppState) -> usize {
    let now = current_unix_secs();
    let mut index = match load_freeze_index(state, now).await {
        Ok(index) => index,
        Err(error) => {
            log_pool_error_protection_error("load_freeze_index", &error);
            return 0;
        }
    };
    if index.is_empty() {
        return 0;
    }

    let due_entries: Vec<FreezeIndexEntry> = index
        .values()
        .filter(|entry| {
            entry.expires_at_unix_secs > now
                && now.saturating_sub(entry.frozen_at_unix_secs)
                    >= POOL_ERROR_FREEZE_MIN_SETTLE_SECS
        })
        .take(POOL_ERROR_FREEZE_MAX_PROBES_PER_TICK)
        .cloned()
        .collect();
    if due_entries.is_empty() {
        return 0;
    }

    let provider_ids: Vec<String> = due_entries
        .iter()
        .map(|entry| entry.provider_id.clone())
        .collect();
    let key_ids: Vec<String> = due_entries
        .iter()
        .map(|entry| entry.key_id.clone())
        .collect();

    let providers = match state
        .read_provider_catalog_providers_by_ids(&provider_ids)
        .await
    {
        Ok(items) => items
            .into_iter()
            .map(|provider| (provider.id.clone(), provider))
            .collect::<BTreeMap<_, _>>(),
        Err(error) => {
            log_pool_error_protection_error("load_providers", &error);
            return 0;
        }
    };
    let keys = match state.read_provider_catalog_keys_by_ids(&key_ids).await {
        Ok(items) => items
            .into_iter()
            .map(|key| (key.id.clone(), key))
            .collect::<BTreeMap<_, _>>(),
        Err(error) => {
            log_pool_error_protection_error("load_keys", &error);
            return 0;
        }
    };

    let admin_state = AdminAppState::new(state);
    let mut recovered = 0usize;
    let mut index_changed = false;

    for entry in due_entries {
        let entry_key = index_entry_key(&entry.provider_id, &entry.key_id);
        let still_frozen = pool_error_freeze_blocks_candidate(
            state,
            Some(&entry.provider_id),
            Some(&entry.key_id),
        )
        .await
        .unwrap_or(false);
        if !still_frozen {
            index.remove(&entry_key);
            index_changed = true;
            continue;
        }

        let (Some(provider), Some(key)) =
            (providers.get(&entry.provider_id), keys.get(&entry.key_id))
        else {
            index.remove(&entry_key);
            index_changed = true;
            continue;
        };
        if !provider.is_active || !key.is_active {
            index.remove(&entry_key);
            index_changed = true;
            continue;
        }
        if !provider_type_supports_quota_refresh(&provider.provider_type) {
            continue;
        }

        let endpoints = match state
            .list_provider_catalog_endpoints_by_provider_ids(std::slice::from_ref(&provider.id))
            .await
        {
            Ok(endpoints) => endpoints,
            Err(_) => continue,
        };
        let Some(endpoint) = provider_quota_refresh_endpoint_for_provider(
            &provider.provider_type,
            &endpoints,
            false,
        ) else {
            continue;
        };

        let probe_result = refresh_provider_pool_quota_locally(
            &admin_state,
            provider,
            &endpoint,
            &provider.provider_type,
            vec![key.clone()],
            None,
            QuotaRefreshSource::AccountSelfCheck,
        )
        .await;

        if let Ok(payload) = probe_result {
            if probe_payload_indicates_healthy_key(&key.id, payload.as_ref()) {
                if let Err(err) =
                    clear_pool_error_freeze(state, Some(&provider.id), Some(&key.id)).await
                {
                    log_pool_error_protection_error("clear_recovered_freeze", &err);
                } else {
                    recovered += 1;
                    index.remove(&entry_key);
                    index_changed = true;
                    info!(
                        event_name = "pool_error_freeze_recovered",
                        log_type = "ops",
                        provider_id = %provider.id,
                        key_id = %key.id,
                        "unfroze pool key after successful background recovery probe"
                    );
                }
            }
        }
    }

    if index_changed {
        let _ = save_freeze_index(state, index, now).await;
    }

    recovered
}

pub(crate) fn log_pool_error_protection_error(action: &str, error: &GatewayError) {
    warn!(
        event_name = "pool_error_protection_kv_error",
        log_type = "ops",
        action,
        error = ?error,
        "gateway pool error protection runtime_kv operation failed"
    );
}

#[cfg(test)]
mod tests {
    use aether_provider_pool::validate_pool_error_protection_config;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn error_protection_freezes_blocks_and_clears_on_success() {
        let state = AppState::new().expect("gateway state should build");
        let cfg = validate_pool_error_protection_config(&json!({
            "enabled": true,
            "rules": [
                {
                    "id": "risk-403",
                    "name": "Risk 403",
                    "enabled": true,
                    "status_codes": [403],
                    "message_patterns": ["risk_hold"],
                    "cooldown_seconds": 300,
                    "auto_probe_recovery": true
                }
            ]
        }))
        .expect("valid config");

        let matched = evaluate_and_freeze_pool_error_protection(
            &state,
            Some(&cfg),
            "prov-1",
            "key-1",
            403,
            Some(r#"{"error":{"message":"temporary risk_hold"}}"#),
        )
        .await
        .expect("freeze evaluation");
        assert_eq!(matched.map(|r| r.id.as_str()), Some("risk-403"));
        assert!(
            pool_error_freeze_blocks_candidate(&state, Some("prov-1"), Some("key-1"))
                .await
                .unwrap()
        );
        assert!(
            !pool_error_freeze_blocks_candidate(&state, Some("prov-1"), Some("key-2"))
                .await
                .unwrap()
        );

        clear_pool_error_freeze(&state, Some("prov-1"), Some("key-1"))
            .await
            .unwrap();
        assert!(
            !pool_error_freeze_blocks_candidate(&state, Some("prov-1"), Some("key-1"))
                .await
                .unwrap()
        );
    }
}

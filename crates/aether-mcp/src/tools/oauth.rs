//! OAuth account pool specialist tools:
//! - `probe_oauth_pool`
//! - `import_and_rehome_oauth`
//! - `manage_codex_reset_credits`

use crate::admin_client::AdminClient;
use crate::domain::dedupe::{normalize_gmail_identity, verify_key_conservation};
use crate::domain::triage::{format_canonical_disable_note, KeyHealthVerdict};
use crate::error::McpError;
use crate::probe::oauth_antigravity::{
    classify_antigravity_account, fetch_available_models, probe_generate_content,
    AntigravityAccountClassification, AntigravityAccountStatus, AntigravityAvailableModelsResult,
    AntigravityGenerateProbeResult,
};
use crate::probe::{ProbeClient, ProbeConfig};
use crate::redact::{mask_secret, redact_json_secrets, sha256_prefix12};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{DryRunPlan, PlannedAction, StepReport, ToolOutput, VerifyEvidence};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::future::join_all;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

const DEFAULT_LIVENESS_MODEL: &str = "gemini-2.5-flash";
const DEFAULT_OAUTH_CONCURRENCY: usize = 6;
const AUTO_POOL_ACTIVE_KEY_THRESHOLD: usize = 3;

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ProbeOAuthPoolTool);
    registry.register(ImportAndRehomeOAuthTool);
    registry.register(ManageCodexResetCreditsTool);
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn req_str(args: &Value, key: &str) -> Result<String, McpError> {
    opt_str(args, key)
        .ok_or_else(|| McpError::InvalidParams(format!("missing required parameter '{key}'")))
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn opt_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|v| v as usize)
}

fn opt_string_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn build_probe_client(ctx: &ToolContext, args: &Value) -> Result<ProbeClient, McpError> {
    let proxy_url = opt_str(args, "proxy_url").or_else(|| ctx.default_upstream_proxy.clone());
    ProbeClient::new(ProbeConfig {
        proxy_url,
        timeout: Duration::from_secs(30),
        ..ProbeConfig::default()
    })
}

fn extract_str_from(val: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = val
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_key_id(key: &Value) -> Option<String> {
    extract_str_from(key, &["id", "key_id"])
}

fn extract_key_name(key: &Value) -> String {
    extract_str_from(key, &["name", "key_name", "email"])
        .unwrap_or_else(|| extract_key_id(key).unwrap_or_else(|| "unnamed".to_string()))
}

fn extract_key_is_active(key: &Value) -> bool {
    key.get("is_active")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn extract_key_note(key: &Value) -> Option<String> {
    extract_str_from(key, &["note", "notes"])
}

fn extract_key_allowed_models(key: &Value) -> Vec<String> {
    key.get("allowed_models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn provider_has_pool_advanced_configured(summary: &Value) -> bool {
    let provider = summary.get("provider").unwrap_or(summary);
    if let Some(pa) = provider.get("pool_advanced") {
        if pa.is_object() {
            return true;
        }
    }
    if let Some(pa) = provider.get("config").and_then(|c| c.get("pool_advanced")) {
        if pa.is_object() {
            return true;
        }
    }
    false
}

async fn ensure_pool_advanced_if_needed(
    admin: &AdminClient,
    provider_id: &str,
    active_count: usize,
    dry_run: bool,
) -> Result<StepReport, McpError> {
    if active_count <= AUTO_POOL_ACTIVE_KEY_THRESHOLD {
        return Ok(StepReport::skipped(
            "auto_enable_pool_advanced",
            format!(
                "provider '{provider_id}' active_keys={active_count} <= {AUTO_POOL_ACTIVE_KEY_THRESHOLD}; no change needed"
            ),
        ));
    }
    let summary = admin.get_provider_summary(provider_id).await?;
    if provider_has_pool_advanced_configured(&summary) {
        return Ok(StepReport::skipped(
            "auto_enable_pool_advanced",
            format!(
                "provider '{provider_id}' active_keys={active_count} > {AUTO_POOL_ACTIVE_KEY_THRESHOLD}, pool_advanced already configured"
            ),
        ));
    }
    if dry_run {
        return Ok(StepReport::ok(
            "auto_enable_pool_advanced",
            Some(format!(
                "[dry_run] would PATCH pool_advanced: {{}} on provider '{provider_id}' (active_keys={active_count})"
            )),
            Some(json!({ "provider_id": provider_id, "active_keys": active_count })),
        ));
    }
    admin
        .update_provider(provider_id, json!({ "pool_advanced": {} }))
        .await?;
    Ok(StepReport::ok(
        "auto_enable_pool_advanced",
        Some(format!(
            "auto-enabled pool_advanced: {{}} on provider '{provider_id}' (active_keys={active_count})"
        )),
        Some(json!({
            "provider_id": provider_id,
            "active_keys": active_count,
            "pool_advanced": {},
        })),
    ))
}

#[derive(Clone)]
struct ExportedOAuthCreds {
    access_token: Option<String>,
    refresh_token: Option<String>,
    project_id: Option<String>,
    email: Option<String>,
    account_id: Option<String>,
    expires_at: Option<Value>,
    provider_type: Option<String>,
}

impl std::fmt::Debug for ExportedOAuthCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedOAuthCreds")
            .field("has_access_token", &self.access_token.is_some())
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("project_id", &self.project_id)
            .field("email", &self.email)
            .field("account_id", &self.account_id)
            .field("provider_type", &self.provider_type)
            .finish()
    }
}

impl ExportedOAuthCreds {
    fn rt_hash(&self) -> Option<String> {
        self.refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sha256_prefix12)
    }

    fn masked_rt(&self) -> Option<String> {
        self.refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(mask_secret)
    }
}

fn extract_exported_credentials(exported: &Value, key_obj: Option<&Value>) -> ExportedOAuthCreds {
    let nested_auth = exported
        .get("auth_config")
        .or_else(|| exported.get("credentials"));

    let pick = |keys: &[&str]| -> Option<String> {
        extract_str_from(exported, keys)
            .or_else(|| nested_auth.and_then(|v| extract_str_from(v, keys)))
    };

    let access_token = pick(&["access_token", "accessToken", "token"]);
    let refresh_token = pick(&["refresh_token", "refreshToken"]);
    let mut project_id = pick(&[
        "project_id",
        "projectId",
        "cloudaicompanion_project",
        "project",
    ]);
    if project_id.is_none() {
        project_id = key_obj.and_then(|k| {
            k.pointer("/upstream_metadata/antigravity/project_id")
                .or_else(|| k.pointer("/upstream_metadata/project_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    }
    let mut email = pick(&["email", "account_email", "user_email"]);
    if email.is_none() {
        email = key_obj.and_then(|k| {
            extract_str_from(k, &["email", "account_email"]).or_else(|| {
                k.pointer("/upstream_metadata/email")
                    .or_else(|| k.pointer("/upstream_metadata/codex/email"))
                    .or_else(|| k.pointer("/upstream_metadata/antigravity/email"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        });
    }
    let mut account_id = pick(&["account_id", "accountId", "chatgpt_account_id"]);
    if account_id.is_none() {
        account_id = key_obj.and_then(|k| {
            k.pointer("/upstream_metadata/account_id")
                .or_else(|| k.pointer("/upstream_metadata/codex/account_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    }
    let expires_at = exported
        .get("expires_at")
        .or_else(|| exported.get("expiresAt"))
        .or_else(|| nested_auth.and_then(|v| v.get("expires_at").or_else(|| v.get("expiresAt"))))
        .cloned()
        .filter(|v| !v.is_null());
    let provider_type = pick(&["provider_type", "providerType", "provider"]);

    ExportedOAuthCreds {
        access_token,
        refresh_token,
        project_id,
        email,
        account_id,
        expires_at,
        provider_type,
    }
}

/// Checks if `model_id` matches a prefix/family name (exact or prefix followed by delimiter).
fn model_matches_prefix(model_id: &str, prefix: &str) -> bool {
    let m = model_id.trim().to_ascii_lowercase();
    let p = prefix.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    if m == p {
        return true;
    }
    if let Some(rest) = m.strip_prefix(&p) {
        return rest.starts_with('-') || rest.starts_with('_') || rest.starts_with('/');
    }
    m.contains(&p)
}

/// Rank candidate model variants for a target prefix:
/// prefer `-medium` > `-high` > `-low` > exact > non-thinking > thinking.
fn model_tier_rank(model_id: &str, prefix: &str) -> (u8, usize, String) {
    let lower = model_id.trim().to_ascii_lowercase();
    let p = prefix.trim().to_ascii_lowercase();
    let is_thinking = lower.contains("-thinking") || lower.ends_with("thinking");
    let tier = if lower.ends_with("-medium") {
        if is_thinking {
            3
        } else {
            0
        }
    } else if lower.ends_with("-high") {
        if is_thinking {
            4
        } else {
            1
        }
    } else if lower.ends_with("-low") {
        if is_thinking {
            5
        } else {
            2
        }
    } else if lower == p {
        6
    } else if !is_thinking {
        7
    } else {
        8
    };
    (tier, lower.len(), lower)
}

/// Selects the best real model ID from `available_models` matching `target_model_prefix`,
/// preferring `-medium` > `-high` > `-low` and avoiding thinking models when non-thinking variants exist.
pub(crate) fn select_target_model(
    available_models: &[String],
    target_model_prefix: &str,
) -> Option<String> {
    let mut matches: Vec<&String> = available_models
        .iter()
        .filter(|m| model_matches_prefix(m, target_model_prefix))
        .collect();
    if matches.is_empty() {
        return None;
    }
    matches.sort_by_key(|m| model_tier_rank(m, target_model_prefix));
    matches.first().map(|s| (*s).clone())
}

fn model_family_key(model_id: &str) -> String {
    let mut current = model_id.trim().to_ascii_lowercase();
    for suffix in [
        "-thinking-medium",
        "-thinking-high",
        "-thinking-low",
        "-medium",
        "-high",
        "-low",
        "-thinking",
        "-minimal",
        "-fast",
    ] {
        if let Some(stripped) = current.strip_suffix(suffix) {
            if !stripped.is_empty() {
                current = stripped.to_string();
                break;
            }
        }
    }
    current
}

fn pick_family_representatives(available_models: &[String]) -> BTreeMap<String, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in available_models {
        let fam = model_family_key(m);
        grouped.entry(fam).or_default().push(m.clone());
    }
    let mut reps = BTreeMap::new();
    for (fam, mut variants) in grouped {
        variants.sort_by_key(|m| model_tier_rank(m, &fam));
        if let Some(best) = variants.into_iter().next() {
            reps.insert(fam, best);
        }
    }
    reps
}

/// Read-modify-write builder for `PUT /api/admin/endpoints/keys/{kid}` that preserves
/// existing key fields (and never modifies `name`).
fn build_key_update_payload(
    existing_key: &Value,
    is_active: Option<bool>,
    note: Option<String>,
    allowed_models: Option<Vec<String>>,
) -> Value {
    let mut body = Map::new();
    for field in [
        "name",
        "is_active",
        "priority",
        "weight",
        "note",
        "allowed_models",
        "api_formats",
        "proxy_node_id",
        "auto_fetch_models",
    ] {
        if let Some(v) = existing_key.get(field) {
            if !v.is_null() {
                body.insert(field.to_string(), v.clone());
            }
        }
    }
    if let Some(active) = is_active {
        body.insert("is_active".to_string(), Value::Bool(active));
    }
    if let Some(n) = note {
        body.insert("note".to_string(), Value::String(n));
    }
    if let Some(models) = allowed_models {
        body.insert("allowed_models".to_string(), json!(models));
    }
    Value::Object(body)
}

fn synthetic_probe_result(
    model: &str,
    http_status: u16,
    error_detail: Option<String>,
) -> AntigravityGenerateProbeResult {
    AntigravityGenerateProbeResult {
        model: model.to_string(),
        http_status,
        has_candidates: false,
        text_preview: None,
        retried_with_thinking_budget: false,
        latency_ms: 0,
        reset_in: None,
        error_detail,
    }
}

fn key_metadata_models(key: &Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    for m in extract_key_allowed_models(key) {
        out.insert(m);
    }
    for ptr in [
        "/upstream_metadata/available_models",
        "/upstream_metadata/models",
        "/upstream_metadata/antigravity/available_models",
        "/upstream_metadata/antigravity/models",
    ] {
        if let Some(val) = key.pointer(ptr) {
            match val {
                Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str().map(str::trim).filter(|v| !v.is_empty()) {
                            out.insert(s.to_string());
                        }
                    }
                }
                Value::Object(map) => {
                    for (k, v) in map {
                        let disabled = v.get("disabled").and_then(Value::as_bool).unwrap_or(false)
                            || k.to_ascii_lowercase().ends_with("-disabled");
                        if !disabled && !k.trim().is_empty() {
                            out.insert(k.trim().to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out.into_iter().collect()
}

fn extract_gmail_identity_if_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.contains('@') {
        return None;
    }
    let normalized = normalize_gmail_identity(trimmed);
    if normalized.contains('@') {
        Some(normalized)
    } else {
        None
    }
}

struct ImportRefreshTokenSpec<'a> {
    refresh_token: &'a str,
    name: &'a str,
    email: Option<&'a str>,
    project_id: Option<&'a str>,
    access_token: Option<&'a str>,
    expires_at: Option<&'a Value>,
    provider: Option<&'a str>,
    account_id: Option<&'a str>,
    proxy_node_id: Option<&'a str>,
}

fn build_import_refresh_token_body(spec: ImportRefreshTokenSpec<'_>) -> Value {
    let mut body = Map::new();
    body.insert(
        "refresh_token".to_string(),
        Value::String(spec.refresh_token.to_string()),
    );
    body.insert("name".to_string(), Value::String(spec.name.to_string()));
    if let Some(v) = spec.email.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("email".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = spec.project_id.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("project_id".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = spec.access_token.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("access_token".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = spec.expires_at.filter(|v| !v.is_null()) {
        body.insert("expires_at".to_string(), v.clone());
    }
    if let Some(v) = spec.provider.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("provider".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = spec.account_id.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("account_id".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = spec.proxy_node_id.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("proxy_node_id".to_string(), Value::String(v.to_string()));
    }
    Value::Object(body)
}

fn test_model_response_succeeded(resp: &Value) -> bool {
    if resp.get("success").and_then(Value::as_bool) == Some(false)
        || resp.get("ok").and_then(Value::as_bool) == Some(false)
    {
        return false;
    }
    if resp.get("success").and_then(Value::as_bool) == Some(true)
        || resp.get("ok").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if let Some(status) = resp.get("status").and_then(Value::as_str) {
        let lower = status.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "ok" | "success" | "passed") {
            return true;
        }
        if matches!(lower.as_str(), "error" | "failed" | "fail") {
            return false;
        }
    }
    if let Some(code) = resp
        .get("status_code")
        .or_else(|| resp.get("http_status"))
        .and_then(Value::as_u64)
    {
        return (200..300).contains(&code);
    }
    resp.get("error").is_none()
}

// ---------------------------------------------------------------------------
// Tool 1: probe_oauth_pool
// ---------------------------------------------------------------------------

pub struct ProbeOAuthPoolTool;

#[derive(Debug, Clone)]
struct ProbedOAuthAccount {
    key_id: String,
    key_name: String,
    email: Option<String>,
    project_id: Option<String>,
    masked_refresh_token: Option<String>,
    rt_sha256_prefix12: Option<String>,
    oauth_refreshed: bool,
    available_models: Vec<String>,
    ignored_disabled_models: Vec<String>,
    resolved_target_model: String,
    liveness_probe: AntigravityGenerateProbeResult,
    target_probe: AntigravityGenerateProbeResult,
    classification: AntigravityAccountClassification,
    capability_matrix: Option<BTreeMap<String, Value>>,
    existing_key: Value,
}

#[async_trait]
impl McpTool for ProbeOAuthPoolTool {
    fn name(&self) -> &'static str {
        "probe_oauth_pool"
    }

    fn description(&self) -> &'static str {
        "Probe an OAuth account pool (Antigravity/Codex/Gemini CLI/Claude Code) in memory via exported tokens: refreshes expired 401 tokens before classifying, runs dual-model liveness + target entitlement checks, separates ToS bans from verify-required accounts, optionally disables ToS-banned keys (preserving credentials for appeal) or prunes unentitled models, and invalidates routing cache."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["provider_id"],
            "properties": {
                "provider_id": {
                    "type": "string",
                    "description": "Target OAuth provider ID to probe."
                },
                "target_model_prefix": {
                    "type": "string",
                    "description": "Target model prefix/family (e.g. 'gemini-3.8-flash' or 'claude-opus-5-5'); prefers -medium > -high > -low variants to avoid mis-selecting thinking models."
                },
                "liveness_model": {
                    "type": "string",
                    "description": "Liveness baseline model ID (default: 'gemini-2.5-flash')."
                },
                "max_concurrency": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 32,
                    "description": "Maximum concurrent account probes (default: 6)."
                },
                "key_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional subset of key IDs to probe (defaults to all active keys)."
                },
                "antigravity_base_url": {
                    "type": "string",
                    "description": "Optional Antigravity upstream base URL override for testing or custom gateways."
                },
                "refresh_expired": {
                    "type": "boolean",
                    "description": "When true (default), refresh OAuth token via Aether on HTTP 401 and re-probe before classifying."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to true: classify accounts and return planned actions without mutating Aether."
                },
                "disable_tos_banned": {
                    "type": "boolean",
                    "description": "When true (default) with dry_run=false, disable ToS-banned keys with canonical note while preserving credentials for appeal (never deletes)."
                },
                "delete_verify_required": {
                    "type": "boolean",
                    "description": "Defaults to false: verify_required accounts are only counted and reported unless explicitly set to true with dry_run=false."
                },
                "prune_unentitled_models": {
                    "type": "boolean",
                    "description": "Defaults to false: when true with dry_run=false, tighten allowed_models on model_not_entitled keys without disabling the account."
                },
                "include_capability_matrix": {
                    "type": "boolean",
                    "description": "Defaults to false: when true, sample-probe one tier per available model family on live accounts to produce an account x model capability matrix."
                },
                "proxy_url": {
                    "type": "string",
                    "description": "Optional upstream HTTP/SOCKS proxy URL for direct OAuth probes."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let provider_id = req_str(&args, "provider_id")?;
        let target_model_prefix = opt_str(&args, "target_model_prefix");
        let liveness_model =
            opt_str(&args, "liveness_model").unwrap_or_else(|| DEFAULT_LIVENESS_MODEL.to_string());
        let max_concurrency = opt_usize(&args, "max_concurrency")
            .unwrap_or(DEFAULT_OAUTH_CONCURRENCY)
            .clamp(1, 32);
        let scoped_key_ids: BTreeSet<String> =
            opt_string_list(&args, "key_ids").into_iter().collect();
        let base_url_override = opt_str(&args, "antigravity_base_url");
        let refresh_expired = opt_bool(&args, "refresh_expired").unwrap_or(true);
        let dry_run = opt_bool(&args, "dry_run").unwrap_or(true);
        let disable_tos_banned = opt_bool(&args, "disable_tos_banned").unwrap_or(true);
        let delete_verify_required = opt_bool(&args, "delete_verify_required").unwrap_or(false);
        let prune_unentitled_models = opt_bool(&args, "prune_unentitled_models").unwrap_or(false);
        let include_capability_matrix =
            opt_bool(&args, "include_capability_matrix").unwrap_or(false);

        let probe_client = Arc::new(build_probe_client(ctx, &args)?);
        let today_ymd = Utc::now().format("%Y-%m-%d").to_string();

        // 1. Read provider summary and all paginated keys
        let summary = ctx.admin.get_provider_summary(&provider_id).await?;
        let all_keys = ctx.admin.list_provider_keys(&provider_id).await?;
        let provider_name = summary
            .get("name")
            .or_else(|| summary.pointer("/provider/name"))
            .and_then(Value::as_str)
            .unwrap_or(&provider_id)
            .to_string();

        let target_keys: Vec<Value> = all_keys
            .iter()
            .filter(|k| {
                let Some(kid) = extract_key_id(k) else {
                    return false;
                };
                if !scoped_key_ids.is_empty() {
                    scoped_key_ids.contains(&kid)
                } else {
                    extract_key_is_active(k)
                }
            })
            .cloned()
            .collect();

        // 2 & 3. Bounded concurrent export + fetchAvailableModels + 401 refresh + dual generateContent probe
        let semaphore = Arc::new(Semaphore::new(max_concurrency));
        let futs = target_keys.into_iter().map(|key_obj| {
            let sem = semaphore.clone();
            let admin = ctx.admin.clone();
            let client = probe_client.clone();
            let target_prefix = target_model_prefix.clone();
            let liveness = liveness_model.clone();
            let base_override = base_url_override.clone();

            async move {
                let _permit = sem.acquire().await.expect("probe semaphore open");
                let kid = extract_key_id(&key_obj).unwrap_or_default();
                let key_name = extract_key_name(&key_obj);

                let exported = match admin.export_key(&kid).await {
                    Ok(v) => v,
                    Err(err) => {
                        let synth = synthetic_probe_result(
                            &liveness,
                            0,
                            Some(format!("export_key failed: {err}")),
                        );
                        return ProbedOAuthAccount {
                            key_id: kid,
                            key_name,
                            email: None,
                            project_id: None,
                            masked_refresh_token: None,
                            rt_sha256_prefix12: None,
                            oauth_refreshed: false,
                            available_models: Vec::new(),
                            ignored_disabled_models: Vec::new(),
                            resolved_target_model: target_prefix
                                .clone()
                                .unwrap_or_else(|| liveness.clone()),
                            liveness_probe: synth.clone(),
                            target_probe: synth,
                            classification: AntigravityAccountClassification {
                                status: AntigravityAccountStatus::UnknownError,
                                recommended_action: "inspect_export_error".to_string(),
                                disable_account: false,
                                restrict_allowed_models: false,
                                reset_in: None,
                                detail: format!("failed to export OAuth credentials: {err}"),
                            },
                            capability_matrix: None,
                            existing_key: key_obj,
                        };
                    }
                };

                let mut creds = extract_exported_credentials(&exported, Some(&key_obj));
                let mut oauth_refreshed = false;

                // If access_token is missing and refresh_expired is true, refresh first.
                if creds.access_token.is_none() && refresh_expired {
                    if let Ok(refresh_resp) = admin.refresh_key_oauth(&kid, None).await {
                        oauth_refreshed = true;
                        if let Ok(re_exported) = admin.export_key(&kid).await {
                            creds = extract_exported_credentials(&re_exported, Some(&key_obj));
                        }
                        if creds.access_token.is_none() {
                            if let Some(at) = extract_str_from(
                                &refresh_resp,
                                &["access_token", "accessToken", "token"],
                            ) {
                                creds.access_token = Some(at);
                            }
                        }
                    }
                }

                let mut attempt = 0u8;
                let (models_res, resolved_target, liveness_probe, target_probe) = loop {
                    let Some(at) = creds.access_token.as_deref() else {
                        let synth = synthetic_probe_result(
                            &liveness,
                            401,
                            Some("missing access_token after export/refresh".to_string()),
                        );
                        break (
                            AntigravityAvailableModelsResult {
                                http_status: 401,
                                latency_ms: 0,
                                models: Vec::new(),
                                ignored_disabled_models: Vec::new(),
                                quota_by_model: BTreeMap::new(),
                                error_detail: Some("missing access_token".to_string()),
                            },
                            target_prefix.clone().unwrap_or_else(|| liveness.clone()),
                            synth.clone(),
                            synth,
                        );
                    };
                    let project = creds.project_id.as_deref().unwrap_or("");
                    let models_res = match fetch_available_models(
                        &client,
                        at,
                        project,
                        base_override.as_deref(),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(err) => AntigravityAvailableModelsResult {
                            http_status: 0,
                            latency_ms: 0,
                            models: Vec::new(),
                            ignored_disabled_models: Vec::new(),
                            quota_by_model: BTreeMap::new(),
                            error_detail: Some(err.to_string()),
                        },
                    };

                    if models_res.http_status == 401
                        && refresh_expired
                        && !oauth_refreshed
                        && attempt == 0
                    {
                        attempt += 1;
                        if let Ok(refresh_resp) = admin.refresh_key_oauth(&kid, None).await {
                            oauth_refreshed = true;
                            if let Ok(re_exported) = admin.export_key(&kid).await {
                                creds = extract_exported_credentials(&re_exported, Some(&key_obj));
                            }
                            if let Some(new_at) = extract_str_from(
                                &refresh_resp,
                                &["access_token", "accessToken", "token"],
                            ) {
                                creds.access_token = Some(new_at);
                            }
                            continue;
                        }
                    }

                    let resolved_target = if let Some(prefix) = target_prefix.as_deref() {
                        select_target_model(&models_res.models, prefix)
                            .unwrap_or_else(|| prefix.to_string())
                    } else {
                        models_res
                            .models
                            .first()
                            .cloned()
                            .unwrap_or_else(|| liveness.clone())
                    };

                    let liveness_probe = match probe_generate_content(
                        &client,
                        at,
                        project,
                        &liveness,
                        base_override.as_deref(),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(err) => synthetic_probe_result(&liveness, 0, Some(err.to_string())),
                    };

                    let target_probe = if resolved_target == liveness {
                        liveness_probe.clone()
                    } else {
                        match probe_generate_content(
                            &client,
                            at,
                            project,
                            &resolved_target,
                            base_override.as_deref(),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(err) => {
                                synthetic_probe_result(&resolved_target, 0, Some(err.to_string()))
                            }
                        }
                    };

                    if (liveness_probe.http_status == 401 || target_probe.http_status == 401)
                        && refresh_expired
                        && !oauth_refreshed
                        && attempt == 0
                    {
                        attempt += 1;
                        if let Ok(refresh_resp) = admin.refresh_key_oauth(&kid, None).await {
                            oauth_refreshed = true;
                            if let Ok(re_exported) = admin.export_key(&kid).await {
                                creds = extract_exported_credentials(&re_exported, Some(&key_obj));
                            }
                            if let Some(new_at) = extract_str_from(
                                &refresh_resp,
                                &["access_token", "accessToken", "token"],
                            ) {
                                creds.access_token = Some(new_at);
                            }
                            continue;
                        }
                    }

                    break (models_res, resolved_target, liveness_probe, target_probe);
                };

                let classification = classify_antigravity_account(&target_probe, &liveness_probe);

                // Optional capability matrix on surviving accounts
                let capability_matrix = if include_capability_matrix
                    && matches!(
                        classification.status,
                        AntigravityAccountStatus::Healthy
                            | AntigravityAccountStatus::ModelNotEntitled
                            | AntigravityAccountStatus::QuotaExhausted
                    ) {
                    if let Some(at) = creds.access_token.as_deref() {
                        let project = creds.project_id.as_deref().unwrap_or("");
                        let reps = pick_family_representatives(&models_res.models);
                        let mut matrix = BTreeMap::new();
                        for (family, model_id) in reps {
                            let res = if model_id == liveness_probe.model {
                                liveness_probe.clone()
                            } else if model_id == target_probe.model {
                                target_probe.clone()
                            } else {
                                match probe_generate_content(
                                    &client,
                                    at,
                                    project,
                                    &model_id,
                                    base_override.as_deref(),
                                )
                                .await
                                {
                                    Ok(r) => r,
                                    Err(err) => {
                                        synthetic_probe_result(&model_id, 0, Some(err.to_string()))
                                    }
                                }
                            };
                            matrix.insert(
                                family,
                                json!({
                                    "model": model_id,
                                    "http_status": res.http_status,
                                    "has_candidates": res.has_candidates,
                                    "reset_in": res.reset_in,
                                    "error_detail": res.error_detail,
                                }),
                            );
                        }
                        Some(matrix)
                    } else {
                        None
                    }
                } else {
                    None
                };

                ProbedOAuthAccount {
                    key_id: kid,
                    key_name,
                    email: creds.email.clone(),
                    project_id: creds.project_id.clone(),
                    masked_refresh_token: creds.masked_rt(),
                    rt_sha256_prefix12: creds.rt_hash(),
                    oauth_refreshed,
                    available_models: models_res.models,
                    ignored_disabled_models: models_res.ignored_disabled_models,
                    resolved_target_model: resolved_target,
                    liveness_probe,
                    target_probe,
                    classification,
                    capability_matrix,
                    existing_key: key_obj,
                }
            }
        });

        let results: Vec<ProbedOAuthAccount> = join_all(futs).await;

        // Aggregate exact counts (separating tos_banned vs verify_required)
        let mut healthy = 0usize;
        let mut tos_banned = 0usize;
        let mut verify_required = 0usize;
        let mut model_not_entitled = 0usize;
        let mut quota_exhausted = 0usize;
        let mut upstream_no_capacity = 0usize;
        let mut token_invalid = 0usize;
        let mut unknown_error = 0usize;

        let mut planned_actions = Vec::new();
        let mut disable_plan: Vec<(String, Value, String)> = Vec::new();
        let mut verify_delete_ids: Vec<String> = Vec::new();
        let mut prune_plan: Vec<(String, Value, Vec<String>)> = Vec::new();

        for acc in &results {
            match acc.classification.status {
                AntigravityAccountStatus::Healthy => healthy += 1,
                AntigravityAccountStatus::TosBanned => {
                    tos_banned += 1;
                    if disable_tos_banned {
                        let note = format_canonical_disable_note(
                            extract_key_note(&acc.existing_key).as_deref(),
                            KeyHealthVerdict::DeadAuth,
                            &today_ymd,
                            &format!("tos_banned: {}", acc.classification.detail),
                        );
                        let payload = build_key_update_payload(
                            &acc.existing_key,
                            Some(false),
                            Some(note.clone()),
                            None,
                        );
                        planned_actions.push(PlannedAction {
                            action: "disable_tos_banned_key_preserve_for_appeal".to_string(),
                            target: acc.key_id.clone(),
                            method: Some("PUT".to_string()),
                            path: Some(format!("/api/admin/endpoints/keys/{}", acc.key_id)),
                            details: Some(json!({
                                "key_name": acc.key_name,
                                "is_active": false,
                                "note": note,
                                "deleted": false,
                            })),
                            reversible: true,
                        });
                        disable_plan.push((acc.key_id.clone(), payload, note));
                    }
                }
                AntigravityAccountStatus::VerifyRequired => {
                    verify_required += 1;
                    if delete_verify_required {
                        verify_delete_ids.push(acc.key_id.clone());
                        planned_actions.push(PlannedAction {
                            action: "delete_verify_required_key".to_string(),
                            target: acc.key_id.clone(),
                            method: Some("POST".to_string()),
                            path: Some("/api/admin/endpoints/keys/batch-delete".to_string()),
                            details: Some(json!({
                                "key_name": acc.key_name,
                                "reason": acc.classification.detail,
                            })),
                            reversible: false,
                        });
                    }
                }
                AntigravityAccountStatus::ModelNotEntitled => {
                    model_not_entitled += 1;
                    if prune_unentitled_models {
                        let existing_allowed = extract_key_allowed_models(&acc.existing_key);
                        let base_list = if !existing_allowed.is_empty() {
                            existing_allowed
                        } else if !acc.available_models.is_empty() {
                            acc.available_models.clone()
                        } else {
                            vec![liveness_model.clone()]
                        };
                        let pruned: Vec<String> = base_list
                            .into_iter()
                            .filter(|m| {
                                m != &acc.resolved_target_model
                                    && target_model_prefix
                                        .as_deref()
                                        .is_none_or(|p| !model_matches_prefix(m, p))
                            })
                            .collect();
                        let payload = build_key_update_payload(
                            &acc.existing_key,
                            None,
                            None,
                            Some(pruned.clone()),
                        );
                        planned_actions.push(PlannedAction {
                            action: "prune_unentitled_models_keep_active".to_string(),
                            target: acc.key_id.clone(),
                            method: Some("PUT".to_string()),
                            path: Some(format!("/api/admin/endpoints/keys/{}", acc.key_id)),
                            details: Some(json!({
                                "key_name": acc.key_name,
                                "is_active_unchanged": true,
                                "pruned_model": acc.resolved_target_model,
                                "new_allowed_models": pruned,
                            })),
                            reversible: true,
                        });
                        prune_plan.push((acc.key_id.clone(), payload, pruned));
                    }
                }
                AntigravityAccountStatus::QuotaExhausted => quota_exhausted += 1,
                AntigravityAccountStatus::UpstreamNoCapacity => upstream_no_capacity += 1,
                AntigravityAccountStatus::TokenExpiredOrInvalid => token_invalid += 1,
                AntigravityAccountStatus::UnknownError => unknown_error += 1,
            }
        }

        let counts = json!({
            "total_probed": results.len(),
            "healthy": healthy,
            "tos_banned": tos_banned,
            "verify_required": verify_required,
            "model_not_entitled": model_not_entitled,
            "quota_exhausted": quota_exhausted,
            "upstream_no_capacity": upstream_no_capacity,
            "token_invalid": token_invalid,
            "unknown_error": unknown_error,
        });

        let account_reports: Vec<Value> = results
            .iter()
            .map(|acc| {
                let mut item = json!({
                    "key_id": acc.key_id,
                    "key_name": acc.key_name,
                    "email": acc.email,
                    "project_id": acc.project_id,
                    "masked_refresh_token": acc.masked_refresh_token,
                    "rt_sha256_prefix12": acc.rt_sha256_prefix12,
                    "oauth_refreshed": acc.oauth_refreshed,
                    "available_models_count": acc.available_models.len(),
                    "available_models": acc.available_models,
                    "ignored_disabled_models": acc.ignored_disabled_models,
                    "resolved_target_model": acc.resolved_target_model,
                    "liveness_probe": {
                        "model": acc.liveness_probe.model,
                        "http_status": acc.liveness_probe.http_status,
                        "has_candidates": acc.liveness_probe.has_candidates,
                        "latency_ms": acc.liveness_probe.latency_ms,
                        "reset_in": acc.liveness_probe.reset_in,
                        "error_detail": acc.liveness_probe.error_detail,
                    },
                    "target_probe": {
                        "model": acc.target_probe.model,
                        "http_status": acc.target_probe.http_status,
                        "has_candidates": acc.target_probe.has_candidates,
                        "latency_ms": acc.target_probe.latency_ms,
                        "reset_in": acc.target_probe.reset_in,
                        "error_detail": acc.target_probe.error_detail,
                    },
                    "status": acc.classification.status,
                    "recommended_action": acc.classification.recommended_action,
                    "reset_in": acc.classification.reset_in,
                    "detail": acc.classification.detail,
                });
                if let Some(matrix) = &acc.capability_matrix {
                    item["capability_matrix"] = json!(matrix);
                }
                item
            })
            .collect();

        let mut steps = Vec::new();
        let mut verification = None;

        if !dry_run
            && (!disable_plan.is_empty() || !verify_delete_ids.is_empty() || !prune_plan.is_empty())
        {
            let mut disabled_ids = Vec::new();
            let mut disabled_errors = Vec::new();
            for (kid, payload, _note) in &disable_plan {
                match ctx.admin.update_key(kid, payload.clone()).await {
                    Ok(_) => disabled_ids.push(kid.clone()),
                    Err(err) => {
                        disabled_errors.push(json!({ "key_id": kid, "error": err.to_string() }))
                    }
                }
            }
            if !disable_plan.is_empty() {
                steps.push(StepReport::ok(
                    "disable_tos_banned_keys",
                    Some(format!(
                        "disabled {} ToS-banned keys (preserved for appeal), failed={}",
                        disabled_ids.len(),
                        disabled_errors.len()
                    )),
                    Some(json!({
                        "disabled_key_ids": disabled_ids,
                        "errors": disabled_errors,
                    })),
                ));
            }

            let mut deleted_verify_resp = None;
            if !verify_delete_ids.is_empty() {
                match ctx.admin.batch_delete_keys(&verify_delete_ids).await {
                    Ok(resp) => {
                        deleted_verify_resp = Some(resp.clone());
                        steps.push(StepReport::ok(
                            "delete_verify_required_keys",
                            Some(format!(
                                "deleted {} verify_required keys",
                                verify_delete_ids.len()
                            )),
                            Some(resp),
                        ));
                    }
                    Err(err) => {
                        steps.push(StepReport::failed(
                            "delete_verify_required_keys",
                            err.to_string(),
                        ));
                    }
                }
            }

            let mut pruned_ids = Vec::new();
            let mut prune_errors = Vec::new();
            for (kid, payload, _models) in &prune_plan {
                match ctx.admin.update_key(kid, payload.clone()).await {
                    Ok(_) => pruned_ids.push(kid.clone()),
                    Err(err) => {
                        prune_errors.push(json!({ "key_id": kid, "error": err.to_string() }))
                    }
                }
            }
            if !prune_plan.is_empty() {
                steps.push(StepReport::ok(
                    "prune_unentitled_models",
                    Some(format!(
                        "pruned allowed_models on {} keys without disabling accounts, failed={}",
                        pruned_ids.len(),
                        prune_errors.len()
                    )),
                    Some(json!({
                        "pruned_key_ids": pruned_ids,
                        "errors": prune_errors,
                    })),
                ));
            }

            // G2 cache invalidation + readback verification
            match ctx.admin.invalidate_routing_cache().await {
                Ok(resp) => steps.push(StepReport::ok(
                    "invalidate_routing_cache",
                    Some("routing cache invalidated".to_string()),
                    Some(resp),
                )),
                Err(err) => steps.push(StepReport::failed(
                    "invalidate_routing_cache",
                    err.to_string(),
                )),
            }

            let after_keys = ctx.admin.list_provider_keys(&provider_id).await?;
            let after_by_id: BTreeMap<String, &Value> = after_keys
                .iter()
                .filter_map(|k| extract_key_id(k).map(|id| (id, k)))
                .collect();

            let disabled_verified = disabled_ids.iter().all(|id| {
                after_by_id
                    .get(id)
                    .is_some_and(|k| !extract_key_is_active(k))
            });
            let deleted_verified = verify_delete_ids
                .iter()
                .all(|id| !after_by_id.contains_key(id));
            let pruned_verified = pruned_ids.iter().all(|id| {
                after_by_id
                    .get(id)
                    .is_some_and(|k| extract_key_is_active(k))
            });

            verification = Some(VerifyEvidence {
                verified: disabled_verified
                    && deleted_verified
                    && pruned_verified
                    && disabled_errors.is_empty()
                    && prune_errors.is_empty(),
                check: "post_probe_readback_verification".to_string(),
                status_code: Some(200),
                latency_ms: None,
                detail: Some(format!(
                    "disabled_verified={disabled_verified}, deleted_verified={deleted_verified}, pruned_verified={pruned_verified}"
                )),
                sample: Some(json!({
                    "total_keys_after": after_keys.len(),
                    "active_keys_after": after_keys.iter().filter(|k| extract_key_is_active(k)).count(),
                    "deleted_verify_response": deleted_verify_resp,
                })),
            });
        }

        let summary_text = format!(
            "probe_oauth_pool({provider_id}, dry_run={dry_run}): probed={}, healthy={healthy}, tos_banned={tos_banned}, verify_required={verify_required}, model_not_entitled={model_not_entitled}, quota_exhausted={quota_exhausted}, token_invalid={token_invalid}",
            results.len()
        );

        let mut payload = json!({
            "provider_id": provider_id,
            "provider_name": provider_name,
            "dry_run": dry_run,
            "liveness_model": liveness_model,
            "target_model_prefix": target_model_prefix,
            "counts": counts,
            "accounts": account_reports,
        });
        if dry_run {
            payload["plan"] =
                serde_json::to_value(DryRunPlan::new(summary_text.clone(), planned_actions))?;
        } else {
            payload["steps"] = serde_json::to_value(&steps)?;
            payload["verification"] = serde_json::to_value(&verification)?;
        }

        Ok(ToolOutput::ok_with_summary(
            summary_text,
            redact_json_secrets(&payload),
        ))
    }
}

// ---------------------------------------------------------------------------
// Tool 2: import_and_rehome_oauth
// ---------------------------------------------------------------------------

pub struct ImportAndRehomeOAuthTool;

#[derive(Clone)]
struct IncomingOAuthAccount {
    email: Option<String>,
    account_id: Option<String>,
    refresh_token: String,
    access_token: Option<String>,
    expires_at: Option<Value>,
    project_id: Option<String>,
    provider: Option<String>,
    proxy_node_id: Option<String>,
}

#[async_trait]
impl McpTool for ImportAndRehomeOAuthTool {
    fn name(&self) -> &'static str {
        "import_and_rehome_oauth"
    }

    fn description(&self) -> &'static str {
        "Import external OAuth credential JSON batches with real-time liveness probing, Gmail dot-insensitive + refresh-token SHA-256 deduplication, entitlement-based standard/premium pool routing, and post-import readback against 401 auto_removed drops; OR safely rehome OAuth credentials across providers via export -> canary verify -> bulk re-import -> strict RT SHA-256 conservation check -> chunked source deletion -> empty source model cleanup."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["mode", "target_provider_id"],
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["import_json", "rehome"],
                    "description": "Operation mode: 'import_json' to import external OAuth accounts, or 'rehome' to migrate OAuth keys across providers."
                },
                "accounts": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "email": { "type": "string" },
                            "name": { "type": "string" },
                            "refresh_token": { "type": "string" },
                            "access_token": { "type": "string" },
                            "expires_at": {},
                            "project_id": { "type": "string" },
                            "provider": { "type": "string" },
                            "account_id": { "type": "string" },
                            "proxy_node_id": { "type": "string" }
                        }
                    },
                    "description": "Required when mode='import_json': array of OAuth account objects."
                },
                "source_provider_id": {
                    "type": "string",
                    "description": "Required when mode='rehome': source provider ID."
                },
                "target_provider_id": {
                    "type": "string",
                    "description": "Target/default provider ID."
                },
                "premium_provider_id": {
                    "type": "string",
                    "description": "Optional premium pool provider ID for mode='import_json' entitlement-based auto-routing."
                },
                "premium_model_family": {
                    "type": "string",
                    "description": "Model family prefix (e.g. 'claude-opus-5-5' or 'gemini-4-argon') that qualifies an account for premium_provider_id."
                },
                "probe_liveness": {
                    "type": "boolean",
                    "description": "For mode='import_json' (default: true): live-probe fetchAvailableModels + liveness_model instead of trusting historical status."
                },
                "liveness_model": {
                    "type": "string",
                    "description": "Liveness baseline model ID (default: 'gemini-2.5-flash')."
                },
                "antigravity_base_url": {
                    "type": "string",
                    "description": "Optional Antigravity upstream base URL override."
                },
                "filter_model": {
                    "type": "string",
                    "description": "For mode='rehome': optional model family filter; only keys supporting this model family are rehomed."
                },
                "key_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "For mode='rehome': optional subset of source key IDs."
                },
                "cleanup_empty_source_models": {
                    "type": "boolean",
                    "description": "For mode='rehome' (default: true): delete matching shell model rows from source provider when no active source keys still support filter_model."
                },
                "verify_first_with_test_model": {
                    "type": "string",
                    "description": "For mode='rehome': optional model ID to verify via test-model on the first imported canary key before bulk importing the rest."
                },
                "max_concurrency": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 32,
                    "description": "Max concurrency for probing (default: 6)."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to true: inspect/probe and return planned actions without mutating Aether."
                },
                "proxy_url": {
                    "type": "string",
                    "description": "Optional upstream HTTP/SOCKS proxy URL."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let mode = req_str(&args, "mode")?;
        match mode.as_str() {
            "import_json" => run_import_json_mode(ctx, &args).await,
            "rehome" => run_rehome_mode(ctx, &args).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported mode '{other}': expected 'import_json' or 'rehome'"
            ))),
        }
    }
}

async fn collect_pool_dedupe_sets(
    admin: &AdminClient,
    provider_ids: &[&str],
) -> Result<(BTreeSet<String>, BTreeSet<String>), McpError> {
    let mut gmail_set = BTreeSet::new();
    let mut rt_hash_set = BTreeSet::new();

    for pid in provider_ids {
        let keys = admin.list_provider_keys(pid).await?;
        for k in &keys {
            for candidate in [
                extract_str_from(k, &["email", "account_email", "name"]),
                k.pointer("/upstream_metadata/email")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                k.pointer("/upstream_metadata/codex/email")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                k.pointer("/upstream_metadata/antigravity/email")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(norm) = extract_gmail_identity_if_email(&candidate) {
                    gmail_set.insert(norm);
                }
            }
            if let Some(kid) = extract_key_id(k) {
                if let Ok(exported) = admin.export_key(&kid).await {
                    let creds = extract_exported_credentials(&exported, Some(k));
                    if let Some(h) = creds.rt_hash() {
                        rt_hash_set.insert(h);
                    }
                    if let Some(em) = creds
                        .email
                        .as_deref()
                        .and_then(extract_gmail_identity_if_email)
                    {
                        gmail_set.insert(em);
                    }
                }
            }
        }
    }

    Ok((gmail_set, rt_hash_set))
}

async fn run_import_json_mode(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let target_provider_id = req_str(args, "target_provider_id")?;
    let premium_provider_id = opt_str(args, "premium_provider_id");
    let premium_model_family = opt_str(args, "premium_model_family");
    let probe_liveness = opt_bool(args, "probe_liveness").unwrap_or(true);
    let liveness_model =
        opt_str(args, "liveness_model").unwrap_or_else(|| DEFAULT_LIVENESS_MODEL.to_string());
    let base_url_override = opt_str(args, "antigravity_base_url");
    let max_concurrency = opt_usize(args, "max_concurrency")
        .unwrap_or(DEFAULT_OAUTH_CONCURRENCY)
        .clamp(1, 32);
    let dry_run = opt_bool(args, "dry_run").unwrap_or(true);
    let probe_client = Arc::new(build_probe_client(ctx, args)?);

    let raw_accounts = args
        .get("accounts")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            McpError::InvalidParams("mode='import_json' requires an 'accounts' array".to_string())
        })?;

    // 1. Collect existing dedupe sets across both target and optional premium pools
    let mut pools_to_scan: Vec<&str> = vec![target_provider_id.as_str()];
    if let Some(prem) = premium_provider_id.as_deref() {
        if prem != target_provider_id.as_str() {
            pools_to_scan.push(prem);
        }
    }
    let (existing_gmail, existing_rt_hashes) =
        collect_pool_dedupe_sets(&ctx.admin, &pools_to_scan).await?;

    // 2. Parse, uniquely name, and deduplicate incoming accounts (never trusting input status)
    #[derive(Clone)]
    struct DedupeAccepted {
        index: usize,
        canonical_name: String,
        rt_hash: String,
        masked_rt: String,
        account: IncomingOAuthAccount,
    }

    let mut seen_batch_gmail = BTreeSet::new();
    let mut seen_batch_rt = BTreeSet::new();
    let mut accepted_for_probe: Vec<DedupeAccepted> = Vec::new();
    let mut dispositions: Vec<Value> = Vec::new();
    let mut already_in_pool_count = 0usize;
    let mut invalid_count = 0usize;

    for (idx, item) in raw_accounts.iter().enumerate() {
        let Some(rt) = extract_str_from(item, &["refresh_token", "refreshToken"]) else {
            invalid_count += 1;
            dispositions.push(json!({
                "index": idx,
                "disposition": "invalid_missing_refresh_token",
            }));
            continue;
        };
        let rt_hash = sha256_prefix12(rt.trim());
        let masked_rt = mask_secret(rt.trim());
        let email = extract_str_from(item, &["email", "account_email"]);
        let name = extract_str_from(item, &["name"]);
        let account_id = extract_str_from(item, &["account_id", "accountId"]);

        // Unique naming fallback prevents collisions and silent skips
        let canonical_name = email
            .clone()
            .or_else(|| name.clone())
            .or_else(|| account_id.clone())
            .unwrap_or_else(|| format!("unknown-{}", &rt_hash[..10]));

        let norm_gmail = email
            .as_deref()
            .and_then(extract_gmail_identity_if_email)
            .or_else(|| name.as_deref().and_then(extract_gmail_identity_if_email));

        let dup_by_rt = existing_rt_hashes.contains(&rt_hash) || seen_batch_rt.contains(&rt_hash);
        let dup_by_gmail = norm_gmail
            .as_ref()
            .is_some_and(|g| existing_gmail.contains(g) || seen_batch_gmail.contains(g));

        if dup_by_rt || dup_by_gmail {
            already_in_pool_count += 1;
            let reason = if dup_by_rt && dup_by_gmail {
                "rt_hash_and_gmail_identity"
            } else if dup_by_rt {
                "rt_sha256_prefix12"
            } else {
                "normalized_gmail_identity"
            };
            dispositions.push(json!({
                "index": idx,
                "name": canonical_name,
                "email": email,
                "masked_refresh_token": masked_rt,
                "rt_sha256_prefix12": rt_hash,
                "disposition": "already_in_pool",
                "dedupe_reason": reason,
            }));
            continue;
        }

        seen_batch_rt.insert(rt_hash.clone());
        if let Some(g) = norm_gmail {
            seen_batch_gmail.insert(g);
        }

        accepted_for_probe.push(DedupeAccepted {
            index: idx,
            canonical_name,
            rt_hash,
            masked_rt,
            account: IncomingOAuthAccount {
                email,
                account_id,
                refresh_token: rt,
                access_token: extract_str_from(item, &["access_token", "accessToken", "token"]),
                expires_at: item
                    .get("expires_at")
                    .or_else(|| item.get("expiresAt"))
                    .cloned()
                    .filter(|v| !v.is_null()),
                project_id: extract_str_from(
                    item,
                    &["project_id", "projectId", "cloudaicompanion_project"],
                ),
                provider: extract_str_from(item, &["provider", "provider_type"]),
                proxy_node_id: extract_str_from(item, &["proxy_node_id"]),
            },
        });
    }

    // 3. Real-time liveness & entitlement probing
    #[derive(Clone)]
    struct EvaluatedImport {
        item: DedupeAccepted,
        eligible: bool,
        disposition: String,
        destination_provider_id: Option<String>,
        classification_status: Option<AntigravityAccountStatus>,
        premium_entitled: bool,
        available_models: Vec<String>,
        detail: String,
    }

    let semaphore = Arc::new(Semaphore::new(max_concurrency));
    let eval_futs =
        accepted_for_probe.into_iter().map(|item| {
            let sem = semaphore.clone();
            let client = probe_client.clone();
            let target_pid = target_provider_id.clone();
            let premium_pid = premium_provider_id.clone();
            let premium_family = premium_model_family.clone();
            let liveness = liveness_model.clone();
            let base_override = base_url_override.clone();

            async move {
                let _permit = sem.acquire().await.expect("import probe semaphore open");
                if !probe_liveness {
                    return EvaluatedImport {
                        item,
                        eligible: true,
                        disposition: "ready_to_import".to_string(),
                        destination_provider_id: Some(target_pid),
                        classification_status: None,
                        premium_entitled: false,
                        available_models: Vec::new(),
                        detail: "probe_liveness=false; assigned to default target pool".to_string(),
                    };
                }

                let Some(at) = item.account.access_token.as_deref() else {
                    return EvaluatedImport {
                        item,
                        eligible: true,
                        disposition: "ready_to_import_no_access_token_probe".to_string(),
                        destination_provider_id: Some(target_pid),
                        classification_status: None,
                        premium_entitled: false,
                        available_models: Vec::new(),
                        detail:
                            "no access_token supplied; will exchange refresh_token during import"
                                .to_string(),
                    };
                };

                let project = item.account.project_id.as_deref().unwrap_or("");
                let models_res =
                    match fetch_available_models(&client, at, project, base_override.as_deref())
                        .await
                    {
                        Ok(r) => r,
                        Err(err) => AntigravityAvailableModelsResult {
                            http_status: 0,
                            latency_ms: 0,
                            models: Vec::new(),
                            ignored_disabled_models: Vec::new(),
                            quota_by_model: BTreeMap::new(),
                            error_detail: Some(err.to_string()),
                        },
                    };

                let liveness_probe = match probe_generate_content(
                    &client,
                    at,
                    project,
                    &liveness,
                    base_override.as_deref(),
                )
                .await
                {
                    Ok(r) => r,
                    Err(err) => synthetic_probe_result(&liveness, 0, Some(err.to_string())),
                };

                // Determine premium entitlement by live probe when configured
                let matched_premium_model = premium_family
                    .as_deref()
                    .and_then(|fam| select_target_model(&models_res.models, fam));

                let (target_probe, premium_entitled) = if let Some(prem_model) =
                    matched_premium_model.as_deref()
                {
                    let prem_probe = match probe_generate_content(
                        &client,
                        at,
                        project,
                        prem_model,
                        base_override.as_deref(),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(err) => synthetic_probe_result(prem_model, 0, Some(err.to_string())),
                    };
                    let ok_for_premium = matches!(prem_probe.http_status, 200 | 429)
                        && (prem_probe.http_status != 200 || prem_probe.has_candidates);
                    (prem_probe, ok_for_premium)
                } else {
                    (liveness_probe.clone(), false)
                };

                let cls = classify_antigravity_account(&target_probe, &liveness_probe);
                match cls.status {
                    AntigravityAccountStatus::TosBanned => EvaluatedImport {
                        item,
                        eligible: false,
                        disposition: "filtered_tos_banned".to_string(),
                        destination_provider_id: None,
                        classification_status: Some(cls.status),
                        premium_entitled: false,
                        available_models: models_res.models,
                        detail: cls.detail,
                    },
                    AntigravityAccountStatus::VerifyRequired => EvaluatedImport {
                        item,
                        eligible: false,
                        disposition: "filtered_verify_required".to_string(),
                        destination_provider_id: None,
                        classification_status: Some(cls.status),
                        premium_entitled: false,
                        available_models: models_res.models,
                        detail: cls.detail,
                    },
                    _ => {
                        let dest = if premium_entitled {
                            premium_pid.unwrap_or(target_pid)
                        } else {
                            target_pid
                        };
                        EvaluatedImport {
                            item,
                            eligible: true,
                            disposition: if premium_entitled {
                                "ready_to_import_premium".to_string()
                            } else {
                                "ready_to_import_standard".to_string()
                            },
                            destination_provider_id: Some(dest),
                            classification_status: Some(cls.status),
                            premium_entitled,
                            available_models: models_res.models,
                            detail: cls.detail,
                        }
                    }
                }
            }
        });

    let evaluated: Vec<EvaluatedImport> = join_all(eval_futs).await;

    let mut filtered_tos_count = 0usize;
    let mut filtered_verify_count = 0usize;
    let mut to_import: Vec<EvaluatedImport> = Vec::new();
    let mut planned_actions = Vec::new();

    for ev in evaluated {
        if !ev.eligible {
            match ev.classification_status {
                Some(AntigravityAccountStatus::TosBanned) => filtered_tos_count += 1,
                Some(AntigravityAccountStatus::VerifyRequired) => filtered_verify_count += 1,
                _ => {}
            }
            dispositions.push(json!({
                "index": ev.item.index,
                "name": ev.item.canonical_name,
                "email": ev.item.account.email,
                "masked_refresh_token": ev.item.masked_rt,
                "rt_sha256_prefix12": ev.item.rt_hash,
                "disposition": ev.disposition,
                "status": ev.classification_status,
                "detail": ev.detail,
            }));
            continue;
        }
        let dest = ev
            .destination_provider_id
            .clone()
            .unwrap_or_else(|| target_provider_id.clone());
        planned_actions.push(PlannedAction {
            action: "import_refresh_token".to_string(),
            target: format!("{dest}:{}", ev.item.canonical_name),
            method: Some("POST".to_string()),
            path: Some(format!(
                "/api/admin/provider-oauth/providers/{dest}/import-refresh-token"
            )),
            details: Some(json!({
                "name": ev.item.canonical_name,
                "email": ev.item.account.email,
                "rt_sha256_prefix12": ev.item.rt_hash,
                "premium_entitled": ev.premium_entitled,
            })),
            reversible: true,
        });
        dispositions.push(json!({
            "index": ev.item.index,
            "name": ev.item.canonical_name,
            "email": ev.item.account.email,
            "masked_refresh_token": ev.item.masked_rt,
            "rt_sha256_prefix12": ev.item.rt_hash,
            "disposition": ev.disposition,
            "destination_provider_id": dest,
            "premium_entitled": ev.premium_entitled,
            "status": ev.classification_status,
            "available_models_count": ev.available_models.len(),
            "detail": ev.detail,
        }));
        to_import.push(ev);
    }

    let counts = json!({
        "input_total": raw_accounts.len(),
        "already_in_pool": already_in_pool_count,
        "invalid_input": invalid_count,
        "filtered_tos_banned": filtered_tos_count,
        "filtered_verify_required": filtered_verify_count,
        "eligible_to_import": to_import.len(),
        "routed_to_premium": to_import.iter().filter(|e| e.premium_entitled).count(),
        "routed_to_standard": to_import.iter().filter(|e| !e.premium_entitled).count(),
    });

    if dry_run {
        let summary_text = format!(
            "import_and_rehome_oauth(import_json, dry_run=true): input={}, eligible={}, already_in_pool={already_in_pool_count}, filtered_tos={filtered_tos_count}, filtered_verify={filtered_verify_count}",
            raw_accounts.len(),
            to_import.len()
        );
        let payload = json!({
            "mode": "import_json",
            "dry_run": true,
            "target_provider_id": target_provider_id,
            "premium_provider_id": premium_provider_id,
            "premium_model_family": premium_model_family,
            "counts": counts,
            "accounts": dispositions,
            "plan": DryRunPlan::new(summary_text.clone(), planned_actions),
        });
        return Ok(ToolOutput::ok_with_summary(
            summary_text,
            redact_json_secrets(&payload),
        ));
    }

    // 4. Execute imports per destination pool
    let mut steps = Vec::new();
    let mut imported_records: Vec<(String, Option<String>, String, String)> = Vec::new(); // (dest_pid, key_id, name, rt_hash)
    let mut import_errors = Vec::new();
    let mut touched_providers = BTreeSet::new();

    for ev in &to_import {
        let dest = ev
            .destination_provider_id
            .as_deref()
            .unwrap_or(&target_provider_id);
        touched_providers.insert(dest.to_string());
        let body = build_import_refresh_token_body(ImportRefreshTokenSpec {
            refresh_token: &ev.item.account.refresh_token,
            name: &ev.item.canonical_name,
            email: ev.item.account.email.as_deref(),
            project_id: ev.item.account.project_id.as_deref(),
            access_token: ev.item.account.access_token.as_deref(),
            expires_at: ev.item.account.expires_at.as_ref(),
            provider: ev.item.account.provider.as_deref(),
            account_id: ev.item.account.account_id.as_deref(),
            proxy_node_id: ev.item.account.proxy_node_id.as_deref(),
        });
        match ctx.admin.import_refresh_token(dest, body).await {
            Ok(resp) => {
                let key_id = extract_str_from(&resp, &["key_id", "id"]);
                imported_records.push((
                    dest.to_string(),
                    key_id,
                    ev.item.canonical_name.clone(),
                    ev.item.rt_hash.clone(),
                ));
            }
            Err(err) => {
                import_errors.push(json!({
                    "destination_provider_id": dest,
                    "name": ev.item.canonical_name,
                    "rt_sha256_prefix12": ev.item.rt_hash,
                    "error": err.to_string(),
                }));
            }
        }
    }

    steps.push(StepReport::ok(
        "import_refresh_tokens",
        Some(format!(
            "imported={}, failed={}",
            imported_records.len(),
            import_errors.len()
        )),
        Some(json!({
            "imported_count": imported_records.len(),
            "failed_count": import_errors.len(),
            "errors": import_errors,
        })),
    ));

    // 5. Mandatory readback to catch silent 401 auto_removed=true drops + auto pool_advanced
    let mut auto_removed_or_missing = Vec::new();
    let mut pool_readback = Map::new();

    for pid in &touched_providers {
        let keys_after = ctx.admin.list_provider_keys(pid).await?;
        let active_count = keys_after
            .iter()
            .filter(|k| extract_key_is_active(k))
            .count();
        let present_ids: BTreeSet<String> = keys_after.iter().filter_map(extract_key_id).collect();

        // Also export present keys to confirm RT persistence when key_id was absent or to double-check
        let mut present_rt_hashes = BTreeSet::new();
        for k in &keys_after {
            if let Some(kid) = extract_key_id(k) {
                if let Ok(exp) = ctx.admin.export_key(&kid).await {
                    let creds = extract_exported_credentials(&exp, Some(k));
                    if let Some(h) = creds.rt_hash() {
                        present_rt_hashes.insert(h);
                    }
                }
            }
        }

        for (dest, kid_opt, name, rt_hash) in
            imported_records.iter().filter(|(d, _, _, _)| d == pid)
        {
            let id_present = kid_opt.as_ref().is_some_and(|id| present_ids.contains(id));
            let rt_present = present_rt_hashes.contains(rt_hash);
            let persisted = if kid_opt.is_some() {
                // If gateway returned key_id, it must still exist in pool keys AND not have been auto_removed
                id_present && (present_rt_hashes.is_empty() || rt_present)
            } else {
                rt_present
            };
            if !persisted {
                auto_removed_or_missing.push(json!({
                    "provider_id": dest,
                    "key_id": kid_opt,
                    "name": name,
                    "rt_sha256_prefix12": rt_hash,
                    "reason": "missing_on_post_import_readback_possible_401_auto_removed",
                }));
            }
        }

        pool_readback.insert(
            pid.clone(),
            json!({
                "total_keys_after": keys_after.len(),
                "active_keys_after": active_count,
            }),
        );

        let pa_step = ensure_pool_advanced_if_needed(&ctx.admin, pid, active_count, false).await?;
        steps.push(pa_step);
    }

    if !touched_providers.is_empty() {
        match ctx.admin.invalidate_routing_cache().await {
            Ok(resp) => steps.push(StepReport::ok(
                "invalidate_routing_cache",
                Some("routing cache invalidated".to_string()),
                Some(resp),
            )),
            Err(err) => steps.push(StepReport::failed(
                "invalidate_routing_cache",
                err.to_string(),
            )),
        }
    }

    let verification = VerifyEvidence {
        verified: import_errors.is_empty() && auto_removed_or_missing.is_empty(),
        check: "post_import_readback_no_auto_removed".to_string(),
        status_code: Some(200),
        latency_ms: None,
        detail: Some(format!(
            "imported={}, missing_or_auto_removed={}, import_errors={}",
            imported_records.len(),
            auto_removed_or_missing.len(),
            import_errors.len()
        )),
        sample: Some(json!({
            "pools": pool_readback,
            "auto_removed_or_missing": auto_removed_or_missing,
        })),
    };

    let summary_text = format!(
        "import_and_rehome_oauth(import_json): imported={}, missing_or_auto_removed={}, already_in_pool={already_in_pool_count}, filtered_tos={filtered_tos_count}, filtered_verify={filtered_verify_count}",
        imported_records.len(),
        auto_removed_or_missing.len()
    );

    let payload = json!({
        "mode": "import_json",
        "dry_run": false,
        "target_provider_id": target_provider_id,
        "premium_provider_id": premium_provider_id,
        "premium_model_family": premium_model_family,
        "counts": counts,
        "accounts": dispositions,
        "auto_removed_or_missing": auto_removed_or_missing,
        "steps": steps,
        "verification": verification,
    });

    Ok(ToolOutput::ok_with_summary(
        summary_text,
        redact_json_secrets(&payload),
    ))
}

async fn run_rehome_mode(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let source_provider_id = req_str(args, "source_provider_id")?;
    let target_provider_id = req_str(args, "target_provider_id")?;
    if source_provider_id == target_provider_id {
        return Err(McpError::InvalidParams(
            "source_provider_id and target_provider_id must differ".to_string(),
        ));
    }
    let filter_model = opt_str(args, "filter_model");
    let scoped_key_ids: BTreeSet<String> = opt_string_list(args, "key_ids").into_iter().collect();
    let cleanup_empty_source_models = opt_bool(args, "cleanup_empty_source_models").unwrap_or(true);
    let verify_first_with_test_model = opt_str(args, "verify_first_with_test_model");
    let base_url_override = opt_str(args, "antigravity_base_url");
    let dry_run = opt_bool(args, "dry_run").unwrap_or(true);
    let probe_client = build_probe_client(ctx, args)?;

    // 1. Read source & target keys
    let source_keys = ctx.admin.list_provider_keys(&source_provider_id).await?;
    let target_keys = ctx.admin.list_provider_keys(&target_provider_id).await?;

    // Collect existing target RT hashes
    let mut target_before_rt_hashes = BTreeSet::new();
    for tk in &target_keys {
        if let Some(kid) = extract_key_id(tk) {
            if let Ok(exp) = ctx.admin.export_key(&kid).await {
                let creds = extract_exported_credentials(&exp, Some(tk));
                if let Some(h) = creds.rt_hash() {
                    target_before_rt_hashes.insert(h);
                }
            }
        }
    }

    #[derive(Clone)]
    struct RehomeCandidate {
        source_key_id: String,
        name: String,
        creds: ExportedOAuthCreds,
        rt_hash: String,
        already_in_target: bool,
        proxy_node_id: Option<String>,
    }

    let mut selected_for_rehome: Vec<RehomeCandidate> = Vec::new();
    let mut remaining_source_supports_filter = false;
    let mut skipped_keys = Vec::new();

    for sk in &source_keys {
        let Some(kid) = extract_key_id(sk) else {
            continue;
        };
        let key_name = extract_key_name(sk);
        let is_active = extract_key_is_active(sk);

        if !scoped_key_ids.is_empty() && !scoped_key_ids.contains(&kid) {
            // Check if this unselected active source key still supports filter_model
            if is_active {
                if let Some(fm) = filter_model.as_deref() {
                    let meta_models = key_metadata_models(sk);
                    if meta_models.iter().any(|m| model_matches_prefix(m, fm)) {
                        remaining_source_supports_filter = true;
                    }
                }
            }
            continue;
        }

        if scoped_key_ids.is_empty() && !is_active {
            skipped_keys.push(json!({
                "key_id": kid,
                "name": key_name,
                "reason": "inactive_source_key",
            }));
            continue;
        }

        let exported = match ctx.admin.export_key(&kid).await {
            Ok(v) => v,
            Err(err) => {
                skipped_keys.push(json!({
                    "key_id": kid,
                    "name": key_name,
                    "reason": format!("export_failed: {err}"),
                }));
                continue;
            }
        };
        let creds = extract_exported_credentials(&exported, Some(sk));
        let Some(rt_hash) = creds.rt_hash() else {
            skipped_keys.push(json!({
                "key_id": kid,
                "name": key_name,
                "reason": "missing_refresh_token",
            }));
            continue;
        };

        // Optional filter_model check
        if let Some(fm) = filter_model.as_deref() {
            let meta_models = key_metadata_models(sk);
            let matched = if !meta_models.is_empty() {
                meta_models.iter().any(|m| model_matches_prefix(m, fm))
            } else if let Some(at) = creds.access_token.as_deref() {
                let proj = creds.project_id.as_deref().unwrap_or("");
                match fetch_available_models(&probe_client, at, proj, base_url_override.as_deref())
                    .await
                {
                    Ok(res) => res.models.iter().any(|m| model_matches_prefix(m, fm)),
                    Err(_) => false,
                }
            } else {
                false
            };
            if !matched {
                skipped_keys.push(json!({
                    "key_id": kid,
                    "name": key_name,
                    "reason": format!("does_not_match_filter_model:{fm}"),
                }));
                continue;
            }
        }

        let canonical_name = creds
            .email
            .clone()
            .or_else(|| Some(key_name.clone()).filter(|n| !n.trim().is_empty()))
            .or_else(|| creds.account_id.clone())
            .unwrap_or_else(|| format!("unknown-{}", &rt_hash[..10]));

        let already_in_target = target_before_rt_hashes.contains(&rt_hash);
        selected_for_rehome.push(RehomeCandidate {
            source_key_id: kid,
            name: canonical_name,
            creds,
            rt_hash,
            already_in_target,
            proxy_node_id: extract_str_from(sk, &["proxy_node_id"]),
        });
    }

    let to_import: Vec<&RehomeCandidate> = selected_for_rehome
        .iter()
        .filter(|c| !c.already_in_target)
        .collect();
    let already_in_target_count = selected_for_rehome.len().saturating_sub(to_import.len());

    // Preview source model cleanup candidates if requested
    let source_models_to_cleanup: Vec<(String, String)> = if cleanup_empty_source_models
        && !remaining_source_supports_filter
    {
        if let Some(fm) = filter_model.as_deref() {
            ctx.admin
                .list_provider_models(&source_provider_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|m| {
                    let row_id = extract_str_from(&m, &["id", "model_id"])?;
                    let model_name = extract_str_from(
                        &m,
                        &["model_id", "upstream_model_id", "global_model_id", "name"],
                    )
                    .unwrap_or_else(|| row_id.clone());
                    if model_matches_prefix(&model_name, fm) || model_matches_prefix(&row_id, fm) {
                        Some((row_id, model_name))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    if dry_run {
        let mut actions = Vec::new();
        for c in &to_import {
            actions.push(PlannedAction {
                action: "rehome_import_to_target".to_string(),
                target: format!("{target_provider_id}:{}", c.name),
                method: Some("POST".to_string()),
                path: Some(format!(
                    "/api/admin/provider-oauth/providers/{target_provider_id}/import-refresh-token"
                )),
                details: Some(json!({
                    "source_key_id": c.source_key_id,
                    "rt_sha256_prefix12": c.rt_hash,
                })),
                reversible: true,
            });
        }
        if !selected_for_rehome.is_empty() {
            actions.push(PlannedAction {
                action: "verify_key_conservation_then_delete_source_keys".to_string(),
                target: source_provider_id.clone(),
                method: Some("POST".to_string()),
                path: Some("/api/admin/endpoints/keys/batch-delete".to_string()),
                details: Some(json!({
                    "source_key_ids": selected_for_rehome.iter().map(|c| &c.source_key_id).collect::<Vec<_>>(),
                    "guarded_by": "verify_key_conservation(rt_sha256_prefix12)",
                })),
                reversible: false,
            });
        }
        for (mid, mname) in &source_models_to_cleanup {
            actions.push(PlannedAction {
                action: "delete_empty_source_model".to_string(),
                target: format!("{source_provider_id}:{mid}"),
                method: Some("DELETE".to_string()),
                path: Some(format!(
                    "/api/admin/providers/{source_provider_id}/models/{mid}"
                )),
                details: Some(json!({ "model_name": mname })),
                reversible: true,
            });
        }
        let summary_text = format!(
            "import_and_rehome_oauth(rehome, dry_run=true): source={source_provider_id} -> target={target_provider_id}, selected={}, to_import={}, already_in_target={already_in_target_count}, source_models_to_cleanup={}",
            selected_for_rehome.len(),
            to_import.len(),
            source_models_to_cleanup.len()
        );
        let payload = json!({
            "mode": "rehome",
            "dry_run": true,
            "source_provider_id": source_provider_id,
            "target_provider_id": target_provider_id,
            "filter_model": filter_model,
            "selected_count": selected_for_rehome.len(),
            "to_import_count": to_import.len(),
            "already_in_target_count": already_in_target_count,
            "skipped_keys": skipped_keys,
            "source_models_to_cleanup": source_models_to_cleanup.iter().map(|(id, name)| json!({ "id": id, "model": name })).collect::<Vec<_>>(),
            "plan": DryRunPlan::new(summary_text.clone(), actions),
        });
        return Ok(ToolOutput::ok_with_summary(
            summary_text,
            redact_json_secrets(&payload),
        ));
    }

    // 2. Execute: canary import first + optional test-model gate
    let mut steps = Vec::new();
    let mut imported_count = 0usize;
    let mut import_failures = Vec::new();

    if let Some((canary, rest)) = to_import.split_first() {
        let canary_body = build_import_refresh_token_body(ImportRefreshTokenSpec {
            refresh_token: canary.creds.refresh_token.as_deref().unwrap_or_default(),
            name: &canary.name,
            email: canary.creds.email.as_deref(),
            project_id: canary.creds.project_id.as_deref(),
            access_token: canary.creds.access_token.as_deref(),
            expires_at: canary.creds.expires_at.as_ref(),
            provider: canary.creds.provider_type.as_deref(),
            account_id: canary.creds.account_id.as_deref(),
            proxy_node_id: canary.proxy_node_id.as_deref(),
        });
        match ctx
            .admin
            .import_refresh_token(&target_provider_id, canary_body)
            .await
        {
            Ok(canary_resp) => {
                imported_count += 1;
                let canary_key_id = extract_str_from(&canary_resp, &["key_id", "id"]);
                steps.push(StepReport::ok(
                    "canary_import_first_key",
                    Some(format!(
                        "imported canary '{}' into '{target_provider_id}'",
                        canary.name
                    )),
                    Some(json!({
                        "source_key_id": canary.source_key_id,
                        "target_key_id": canary_key_id,
                        "rt_sha256_prefix12": canary.rt_hash,
                    })),
                ));

                if let Some(test_model) = verify_first_with_test_model.as_deref() {
                    let mut test_body = json!({
                        "provider_id": target_provider_id,
                        "model_id": test_model,
                    });
                    if let Some(kid) = &canary_key_id {
                        test_body["key_id"] = Value::String(kid.clone());
                    }
                    let test_ok = match ctx.admin.test_provider_model(test_body).await {
                        Ok(resp) => {
                            let ok = test_model_response_succeeded(&resp);
                            if ok {
                                steps.push(StepReport::ok(
                                    "canary_test_model_verify",
                                    Some(format!(
                                        "canary test-model '{test_model}' succeeded on target '{target_provider_id}'"
                                    )),
                                    Some(resp),
                                ));
                            } else {
                                steps.push(StepReport::failed(
                                    "canary_test_model_verify",
                                    format!("canary test-model '{test_model}' failed: {resp}"),
                                ));
                            }
                            ok
                        }
                        Err(err) => {
                            steps.push(StepReport::failed(
                                "canary_test_model_verify",
                                err.to_string(),
                            ));
                            false
                        }
                    };
                    if !test_ok {
                        let summary_text = format!(
                            "import_and_rehome_oauth(rehome): ABORTED after canary test-model '{test_model}' failed; 0 source keys deleted"
                        );
                        let payload = json!({
                            "mode": "rehome",
                            "dry_run": false,
                            "aborted_at": "canary_test_model_verify",
                            "source_deletion_blocked": true,
                            "source_provider_id": source_provider_id,
                            "target_provider_id": target_provider_id,
                            "steps": steps,
                        });
                        return Ok(ToolOutput::ok_with_summary(
                            summary_text,
                            redact_json_secrets(&payload),
                        ));
                    }
                }

                // Import remaining keys
                for c in rest {
                    let body = build_import_refresh_token_body(ImportRefreshTokenSpec {
                        refresh_token: c.creds.refresh_token.as_deref().unwrap_or_default(),
                        name: &c.name,
                        email: c.creds.email.as_deref(),
                        project_id: c.creds.project_id.as_deref(),
                        access_token: c.creds.access_token.as_deref(),
                        expires_at: c.creds.expires_at.as_ref(),
                        provider: c.creds.provider_type.as_deref(),
                        account_id: c.creds.account_id.as_deref(),
                        proxy_node_id: c.proxy_node_id.as_deref(),
                    });
                    match ctx
                        .admin
                        .import_refresh_token(&target_provider_id, body)
                        .await
                    {
                        Ok(_) => imported_count += 1,
                        Err(err) => import_failures.push(json!({
                            "source_key_id": c.source_key_id,
                            "name": c.name,
                            "rt_sha256_prefix12": c.rt_hash,
                            "error": err.to_string(),
                        })),
                    }
                }
                if !rest.is_empty() {
                    steps.push(StepReport::ok(
                        "bulk_import_remaining_keys",
                        Some(format!(
                            "imported {} additional keys, failed={}",
                            imported_count.saturating_sub(1),
                            import_failures.len()
                        )),
                        Some(json!({ "errors": import_failures })),
                    ));
                }
            }
            Err(err) => {
                import_failures.push(json!({
                    "source_key_id": canary.source_key_id,
                    "name": canary.name,
                    "rt_sha256_prefix12": canary.rt_hash,
                    "error": err.to_string(),
                }));
                steps.push(StepReport::failed(
                    "canary_import_first_key",
                    err.to_string(),
                ));
            }
        }
    }

    // 3. Mandatory readback of target provider keys + verify_key_conservation by RT sha256[:12]
    let target_after_keys = ctx.admin.list_provider_keys(&target_provider_id).await?;
    let mut target_after_rt_hashes = BTreeSet::new();
    for tk in &target_after_keys {
        if let Some(kid) = extract_key_id(tk) {
            if let Ok(exp) = ctx.admin.export_key(&kid).await {
                let creds = extract_exported_credentials(&exp, Some(tk));
                if let Some(h) = creds.rt_hash() {
                    target_after_rt_hashes.insert(h);
                }
            }
        }
    }

    let migrated_rt_hashes: BTreeSet<String> = selected_for_rehome
        .iter()
        .map(|c| c.rt_hash.clone())
        .collect();
    let conservation = verify_key_conservation(
        &target_before_rt_hashes,
        &migrated_rt_hashes,
        &BTreeSet::new(),
        &target_after_rt_hashes,
    );

    steps.push(if conservation.conserved {
        StepReport::ok(
            "verify_key_conservation",
            Some(format!(
                "100% conserved ({}/{} RT hashes verified in target '{target_provider_id}')",
                conservation.present_in_survivor_count, conservation.expected_count
            )),
            Some(serde_json::to_value(&conservation)?),
        )
    } else {
        StepReport::failed(
            "verify_key_conservation",
            format!(
                "key conservation FAILED: missing {} RT hashes in target '{target_provider_id}'; blocking source deletion",
                conservation.missing_hashes.len()
            ),
        )
    });

    // 4. Delete source keys ONLY when conservation is 100% true and zero import failures
    let mut source_deletion_blocked = false;
    let mut deleted_source_count = 0usize;
    let mut deleted_source_models = Vec::new();

    if conservation.conserved && import_failures.is_empty() {
        let source_ids: Vec<String> = selected_for_rehome
            .iter()
            .map(|c| c.source_key_id.clone())
            .collect();
        if !source_ids.is_empty() {
            let del_resp = ctx.admin.batch_delete_keys(&source_ids).await?;
            deleted_source_count = del_resp
                .get("success_count")
                .and_then(Value::as_u64)
                .unwrap_or(source_ids.len() as u64) as usize;
            steps.push(StepReport::ok(
                "batch_delete_source_keys",
                Some(format!(
                    "deleted {deleted_source_count} migrated keys from source '{source_provider_id}'"
                )),
                Some(del_resp),
            ));
        }

        // 5. Cleanup empty shell model rows on source provider if filter_model given & no remaining keys support it
        if cleanup_empty_source_models
            && !remaining_source_supports_filter
            && !source_models_to_cleanup.is_empty()
        {
            let mut cleanup_errors = Vec::new();
            for (mid, mname) in &source_models_to_cleanup {
                match ctx
                    .admin
                    .delete_provider_model(&source_provider_id, mid)
                    .await
                {
                    Ok(_) => deleted_source_models.push(json!({ "id": mid, "model": mname })),
                    Err(err) => cleanup_errors
                        .push(json!({ "id": mid, "model": mname, "error": err.to_string() })),
                }
            }
            steps.push(StepReport::ok(
                "cleanup_empty_source_models",
                Some(format!(
                    "deleted {} empty shell model rows from source '{source_provider_id}', failed={}",
                    deleted_source_models.len(),
                    cleanup_errors.len()
                )),
                Some(json!({
                    "deleted": deleted_source_models,
                    "errors": cleanup_errors,
                })),
            ));
        }
    } else {
        source_deletion_blocked = true;
    }

    // 6. Auto pool_advanced on target (> 3 active keys) + G2 cache invalidation + final readback
    let target_active_count = target_after_keys
        .iter()
        .filter(|k| extract_key_is_active(k))
        .count();
    let pa_step =
        ensure_pool_advanced_if_needed(&ctx.admin, &target_provider_id, target_active_count, false)
            .await?;
    steps.push(pa_step);

    match ctx.admin.invalidate_routing_cache().await {
        Ok(resp) => steps.push(StepReport::ok(
            "invalidate_routing_cache",
            Some("routing cache invalidated".to_string()),
            Some(resp),
        )),
        Err(err) => steps.push(StepReport::failed(
            "invalidate_routing_cache",
            err.to_string(),
        )),
    }

    let source_after_keys = ctx.admin.list_provider_keys(&source_provider_id).await?;

    let verification = VerifyEvidence {
        verified: conservation.conserved && import_failures.is_empty() && !source_deletion_blocked,
        check: "rehome_conservation_and_reconciliation".to_string(),
        status_code: Some(200),
        latency_ms: None,
        detail: Some(format!(
            "conserved={}, imported={imported_count}, deleted_source={deleted_source_count}, source_deletion_blocked={source_deletion_blocked}",
            conservation.conserved
        )),
        sample: Some(json!({
            "source_keys_after": source_after_keys.len(),
            "target_keys_after": target_after_keys.len(),
            "target_active_keys_after": target_active_count,
            "deleted_source_models_count": deleted_source_models.len(),
        })),
    };

    let summary_text = format!(
        "import_and_rehome_oauth(rehome): {source_provider_id} -> {target_provider_id}, imported={imported_count}, conserved={}, deleted_source={deleted_source_count}, source_deletion_blocked={source_deletion_blocked}",
        conservation.conserved
    );

    let payload = json!({
        "mode": "rehome",
        "dry_run": false,
        "source_provider_id": source_provider_id,
        "target_provider_id": target_provider_id,
        "filter_model": filter_model,
        "imported_count": imported_count,
        "already_in_target_count": already_in_target_count,
        "deleted_source_count": deleted_source_count,
        "deleted_source_models": deleted_source_models,
        "source_deletion_blocked": source_deletion_blocked,
        "conservation": conservation,
        "import_failures": import_failures,
        "skipped_keys": skipped_keys,
        "steps": steps,
        "verification": verification,
    });

    Ok(ToolOutput::ok_with_summary(
        summary_text,
        redact_json_secrets(&payload),
    ))
}

// ---------------------------------------------------------------------------
// Tool 3: manage_codex_reset_credits
// ---------------------------------------------------------------------------

pub struct ManageCodexResetCreditsTool;

#[derive(Debug, Clone)]
struct CodexKeyResetStatus {
    key_id: String,
    key_name: String,
    is_active: bool,
    available_count: u64,
    credits: Value,
    updated_at: Option<Value>,
    last_consumed_at: Option<Value>,
    detail_source: Option<String>,
    detail_status: Option<String>,
    detail_error: Option<String>,
    credential_generation: Option<String>,
    primary_used_percent: Option<f64>,
    primary_reset_at: Option<Value>,
    secondary_used_percent: Option<f64>,
    secondary_reset_at: Option<Value>,
    account_quota_reset_pending: bool,
    cooldown_until: Option<Value>,
    in_cooldown: bool,
    health_score: Option<f64>,
    consumable: bool,
}

fn coerce_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn parse_codex_key_reset_status(
    key: &Value,
    pool_entry: Option<&Value>,
) -> Option<CodexKeyResetStatus> {
    let key_id = extract_key_id(key)?;
    let key_name = extract_key_name(key);
    let is_active = extract_key_is_active(key);

    let codex_meta = key
        .pointer("/upstream_metadata/codex")
        .or_else(|| key.get("upstream_metadata"))
        .or_else(|| pool_entry.and_then(|p| p.get("quota")));

    let reset_credits = codex_meta
        .and_then(|m| m.get("reset_credits"))
        .or_else(|| key.pointer("/quota/reset_credits"))
        .or_else(|| pool_entry.and_then(|p| p.pointer("/quota/reset_credits")))
        .or_else(|| pool_entry.and_then(|p| p.get("reset_credits")));

    let credits = reset_credits
        .and_then(|rc| rc.get("credits"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    let available_count = reset_credits
        .and_then(|rc| rc.get("available_count"))
        .and_then(coerce_u64)
        .unwrap_or_else(|| credits.as_array().map(|a| a.len() as u64).unwrap_or(0));

    let updated_at = reset_credits
        .and_then(|rc| rc.get("updated_at"))
        .cloned()
        .filter(|v| !v.is_null());

    let last_consumed_at = reset_credits
        .and_then(|rc| {
            rc.get("last_consumed_at")
                .or_else(|| rc.get("consumed_at"))
                .or_else(|| {
                    if rc.get("detail_source").and_then(Value::as_str) == Some("local_consume") {
                        rc.get("updated_at")
                    } else {
                        None
                    }
                })
        })
        .cloned()
        .filter(|v| !v.is_null());

    let detail_source = reset_credits.and_then(|rc| extract_str_from(rc, &["detail_source"]));
    let detail_status = reset_credits.and_then(|rc| extract_str_from(rc, &["detail_status"]));
    let detail_error = reset_credits.and_then(|rc| extract_str_from(rc, &["detail_error"]));

    let credential_generation = codex_meta
        .and_then(|m| extract_str_from(m, &["credential_generation"]))
        .or_else(|| {
            key.pointer("/upstream_metadata/codex/credential_generation")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let primary_used_percent = codex_meta
        .and_then(|m| m.get("primary_used_percent"))
        .and_then(Value::as_f64);
    let primary_reset_at = codex_meta
        .and_then(|m| m.get("primary_reset_at"))
        .cloned()
        .filter(|v| !v.is_null());
    let secondary_used_percent = codex_meta
        .and_then(|m| m.get("secondary_used_percent"))
        .and_then(Value::as_f64);
    let secondary_reset_at = codex_meta
        .and_then(|m| m.get("secondary_reset_at"))
        .cloned()
        .filter(|v| !v.is_null());
    let account_quota_reset_pending = codex_meta
        .and_then(|m| m.get("account_quota_reset_pending"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let cooldown_until = key
        .get("cooldown_until")
        .or_else(|| pool_entry.and_then(|p| p.get("cooldown_until")))
        .cloned()
        .filter(|v| !v.is_null());
    let in_cooldown = key
        .get("in_cooldown")
        .and_then(Value::as_bool)
        .or_else(|| {
            pool_entry
                .and_then(|p| p.get("in_cooldown"))
                .and_then(Value::as_bool)
        })
        .unwrap_or_else(|| cooldown_until.is_some());

    let health_score = key.get("health_score").and_then(Value::as_f64).or_else(|| {
        pool_entry
            .and_then(|p| p.get("health_score"))
            .and_then(Value::as_f64)
    });

    let consumable = is_active && available_count > 0 && !account_quota_reset_pending;

    Some(CodexKeyResetStatus {
        key_id,
        key_name,
        is_active,
        available_count,
        credits,
        updated_at,
        last_consumed_at,
        detail_source,
        detail_status,
        detail_error,
        credential_generation,
        primary_used_percent,
        primary_reset_at,
        secondary_used_percent,
        secondary_reset_at,
        account_quota_reset_pending,
        cooldown_until,
        in_cooldown,
        health_score,
        consumable,
    })
}

impl CodexKeyResetStatus {
    fn to_json(&self) -> Value {
        json!({
            "key_id": self.key_id,
            "key_name": self.key_name,
            "is_active": self.is_active,
            "consumable": self.consumable,
            "reset_credits": {
                "available_count": self.available_count,
                "credits": self.credits,
                "updated_at": self.updated_at,
                "last_consumed_at": self.last_consumed_at,
                "detail_source": self.detail_source,
                "detail_status": self.detail_status,
                "detail_error": self.detail_error,
            },
            "quota_windows": {
                "primary_used_percent": self.primary_used_percent,
                "primary_reset_at": self.primary_reset_at,
                "secondary_used_percent": self.secondary_used_percent,
                "secondary_reset_at": self.secondary_reset_at,
                "account_quota_reset_pending": self.account_quota_reset_pending,
            },
            "cooldown": {
                "in_cooldown": self.in_cooldown,
                "cooldown_until": self.cooldown_until,
            },
            "health_score": self.health_score,
            "credential_generation": self.credential_generation,
        })
    }
}

fn index_pool_status_by_key_id(pool_status: &Value) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    for field in ["keys", "items", "accounts", "data"] {
        if let Some(arr) = pool_status.get(field).and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = extract_str_from(item, &["key_id", "id"]) {
                    map.insert(id, item.clone());
                }
            }
        }
    }
    map
}

#[async_trait]
impl McpTool for ManageCodexResetCreditsTool {
    fn name(&self) -> &'static str {
        "manage_codex_reset_credits"
    }

    fn description(&self) -> &'static str {
        "Inspect Codex OAuth pool reset credits (available count, quota windows, cooldown state, last consumed timestamp) and optionally consume reset credits with explicit credential generation fencing, post-consume readback confirmation, and routing cache invalidation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["provider_id"],
            "properties": {
                "provider_id": {
                    "type": "string",
                    "description": "Target Codex OAuth provider ID."
                },
                "action": {
                    "type": "string",
                    "enum": ["inspect", "consume"],
                    "description": "Action to perform (default: 'inspect')."
                },
                "key_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional subset of key IDs to inspect or consume."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to true for action='consume': previews which keys would consume a reset credit without calling consume."
                },
                "idempotency_key_prefix": {
                    "type": "string",
                    "description": "Optional idempotency key prefix for consume requests (auto-generated UUID prefix if omitted)."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let provider_id = req_str(&args, "provider_id")?;
        let action = opt_str(&args, "action").unwrap_or_else(|| "inspect".to_string());
        if !matches!(action.as_str(), "inspect" | "consume") {
            return Err(McpError::InvalidParams(format!(
                "unsupported action '{action}': expected 'inspect' or 'consume'"
            )));
        }
        let scoped_key_ids: BTreeSet<String> =
            opt_string_list(&args, "key_ids").into_iter().collect();
        let dry_run = opt_bool(&args, "dry_run").unwrap_or(true);
        let idempotency_prefix = opt_str(&args, "idempotency_key_prefix")
            .unwrap_or_else(|| format!("mcp-codex-reset-{}", Uuid::new_v4().simple()));

        // 1. Read provider summary, full paginated keys, and pool-status
        let summary = ctx.admin.get_provider_summary(&provider_id).await?;
        let keys = ctx.admin.list_provider_keys(&provider_id).await?;
        let pool_status = ctx
            .admin
            .get_provider_pool_status(&provider_id)
            .await
            .unwrap_or_else(|_| json!({}));
        let pool_by_id = index_pool_status_by_key_id(&pool_status);

        let statuses: Vec<CodexKeyResetStatus> = keys
            .iter()
            .filter_map(|k| {
                let kid = extract_key_id(k)?;
                if !scoped_key_ids.is_empty() && !scoped_key_ids.contains(&kid) {
                    return None;
                }
                parse_codex_key_reset_status(k, pool_by_id.get(&kid))
            })
            .collect();

        let keys_with_credits = statuses.iter().filter(|s| s.available_count > 0).count();
        let total_available_credits: u64 = statuses.iter().map(|s| s.available_count).sum();
        let consumable_count = statuses.iter().filter(|s| s.consumable).count();
        let in_cooldown_count = statuses.iter().filter(|s| s.in_cooldown).count();
        let pending_reset_count = statuses
            .iter()
            .filter(|s| s.account_quota_reset_pending)
            .count();

        let pool_summary = json!({
            "provider_id": provider_id,
            "provider_name": summary
                .get("name")
                .or_else(|| summary.pointer("/provider/name"))
                .and_then(Value::as_str)
                .unwrap_or(&provider_id),
            "provider_type": summary
                .get("provider_type")
                .or_else(|| summary.pointer("/provider/provider_type")),
            "inspected_keys": statuses.len(),
            "active_keys": statuses.iter().filter(|s| s.is_active).count(),
            "keys_with_reset_credits": keys_with_credits,
            "total_available_credits": total_available_credits,
            "consumable_keys": consumable_count,
            "in_cooldown_keys": in_cooldown_count,
            "pending_reset_keys": pending_reset_count,
        });

        if action == "inspect" {
            let summary_text = format!(
                "manage_codex_reset_credits(inspect, {provider_id}): keys={}, with_credits={keys_with_credits}, total_credits={total_available_credits}, consumable={consumable_count}",
                statuses.len()
            );
            let payload = json!({
                "action": "inspect",
                "summary": pool_summary,
                "keys": statuses.iter().map(CodexKeyResetStatus::to_json).collect::<Vec<_>>(),
            });
            return Ok(ToolOutput::ok_with_summary(
                summary_text,
                redact_json_secrets(&payload),
            ));
        }

        // action == "consume"
        let mut to_consume = Vec::new();
        let mut skipped = Vec::new();
        for st in &statuses {
            if st.consumable {
                to_consume.push(st.clone());
            } else {
                let reason = if !st.is_active {
                    "key_inactive"
                } else if st.account_quota_reset_pending {
                    "reset_already_pending"
                } else {
                    "no_available_reset_credits"
                };
                skipped.push(json!({
                    "key_id": st.key_id,
                    "key_name": st.key_name,
                    "available_count": st.available_count,
                    "reason": reason,
                }));
            }
        }

        if dry_run {
            let actions: Vec<PlannedAction> = to_consume
                .iter()
                .map(|st| PlannedAction {
                    action: "consume_codex_reset_credit".to_string(),
                    target: st.key_id.clone(),
                    method: Some("POST".to_string()),
                    path: Some(format!(
                        "/api/admin/endpoints/keys/{}/codex-reset-credit/consume",
                        st.key_id
                    )),
                    details: Some(json!({
                        "key_name": st.key_name,
                        "available_count_before": st.available_count,
                        "expected_credential_generation": st.credential_generation,
                    })),
                    reversible: false,
                })
                .collect();
            let summary_text = format!(
                "manage_codex_reset_credits(consume, dry_run=true, {provider_id}): would_consume={}, skipped={}",
                to_consume.len(),
                skipped.len()
            );
            let payload = json!({
                "action": "consume",
                "dry_run": true,
                "summary": pool_summary,
                "skipped": skipped,
                "plan": DryRunPlan::new(summary_text.clone(), actions),
            });
            return Ok(ToolOutput::ok_with_summary(
                summary_text,
                redact_json_secrets(&payload),
            ));
        }

        // Execute consume with explicit idempotency_key + expected_credential_generation
        let mut steps = Vec::new();
        let mut consume_results = Vec::new();
        let mut consume_errors = Vec::new();

        for st in &to_consume {
            let mut idempotency_key = format!("{idempotency_prefix}-{}", st.key_id);
            if idempotency_key.len() > 256 {
                idempotency_key.truncate(256);
            }
            let expected_gen = match &st.credential_generation {
                Some(gen_str) => Value::String(gen_str.clone()),
                None => Value::Null,
            };
            let body = json!({
                "idempotency_key": idempotency_key,
                "expected_credential_generation": expected_gen,
            });
            match ctx
                .admin
                .consume_codex_reset_credit(&st.key_id, Some(body))
                .await
            {
                Ok(resp) => {
                    consume_results.push(json!({
                        "key_id": st.key_id,
                        "key_name": st.key_name,
                        "available_count_before": st.available_count,
                        "response": resp,
                    }));
                }
                Err(err) => {
                    consume_errors.push(json!({
                        "key_id": st.key_id,
                        "key_name": st.key_name,
                        "error": err.to_string(),
                    }));
                }
            }
        }

        steps.push(StepReport::ok(
            "consume_codex_reset_credits",
            Some(format!(
                "consumed={}, failed={}",
                consume_results.len(),
                consume_errors.len()
            )),
            Some(json!({
                "results": consume_results,
                "errors": consume_errors,
            })),
        ));

        // Read back keys to confirm updated state + invalidate routing cache
        let after_keys = ctx.admin.list_provider_keys(&provider_id).await?;
        let after_pool = ctx
            .admin
            .get_provider_pool_status(&provider_id)
            .await
            .unwrap_or_else(|_| json!({}));
        let after_pool_by_id = index_pool_status_by_key_id(&after_pool);

        let after_by_id: BTreeMap<String, CodexKeyResetStatus> = after_keys
            .iter()
            .filter_map(|k| {
                let kid = extract_key_id(k)?;
                parse_codex_key_reset_status(k, after_pool_by_id.get(&kid)).map(|s| (kid, s))
            })
            .collect();

        let mut readback_comparisons = Vec::new();
        let mut all_readbacks_confirmed = true;
        for st in &to_consume {
            if let Some(after) = after_by_id.get(&st.key_id) {
                let changed = after.available_count < st.available_count
                    || after.primary_used_percent != st.primary_used_percent
                    || after.updated_at != st.updated_at
                    || after.last_consumed_at != st.last_consumed_at;
                if !changed {
                    all_readbacks_confirmed = false;
                }
                readback_comparisons.push(json!({
                    "key_id": st.key_id,
                    "key_name": st.key_name,
                    "available_count_before": st.available_count,
                    "available_count_after": after.available_count,
                    "primary_used_percent_before": st.primary_used_percent,
                    "primary_used_percent_after": after.primary_used_percent,
                    "updated_at_after": after.updated_at,
                    "last_consumed_at_after": after.last_consumed_at,
                    "state_updated": changed,
                }));
            } else {
                all_readbacks_confirmed = false;
            }
        }

        if !consume_results.is_empty() {
            match ctx.admin.invalidate_routing_cache().await {
                Ok(resp) => steps.push(StepReport::ok(
                    "invalidate_routing_cache",
                    Some("routing cache invalidated".to_string()),
                    Some(resp),
                )),
                Err(err) => steps.push(StepReport::failed(
                    "invalidate_routing_cache",
                    err.to_string(),
                )),
            }
        }

        let verification = VerifyEvidence {
            verified: consume_errors.is_empty() && all_readbacks_confirmed,
            check: "post_consume_readback_confirmation".to_string(),
            status_code: Some(200),
            latency_ms: None,
            detail: Some(format!(
                "consumed={}, errors={}, all_readbacks_confirmed={all_readbacks_confirmed}",
                consume_results.len(),
                consume_errors.len()
            )),
            sample: Some(json!({ "comparisons": readback_comparisons })),
        };

        let summary_text = format!(
            "manage_codex_reset_credits(consume, {provider_id}): consumed={}, failed={}, readback_confirmed={all_readbacks_confirmed}",
            consume_results.len(),
            consume_errors.len()
        );

        let payload = json!({
            "action": "consume",
            "dry_run": false,
            "summary": pool_summary,
            "consumed": consume_results,
            "errors": consume_errors,
            "skipped": skipped,
            "readback": readback_comparisons,
            "steps": steps,
            "verification": verification,
        });

        Ok(ToolOutput::ok_with_summary(
            summary_text,
            redact_json_secrets(&payload),
        ))
    }
}

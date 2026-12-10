//! Provider onboarding, upstream matrix probing, batch key upsert, and endpoint repair tools.

use crate::admin_client::AdminClient;
use crate::error::McpError;
use crate::probe::engine::{
    probe_site_and_matrix, MatrixProbeOptions, ProbeKeyInput, UpstreamMatrixReport,
    DEFAULT_FAST_PROBE_TIMEOUT, DEFAULT_SLOW_PROBE_TIMEOUT,
};
use crate::probe::formats::{
    ensure_gemini_v1beta_base_url, is_forbidden_auto_format, strip_known_version_suffix,
    RecommendedHeaderRule, FMT_CLAUDE_MESSAGES, FMT_GEMINI_GENERATE_CONTENT, FMT_OPENAI_CHAT,
};
use crate::probe::vendors::{detect_official_vendor_profile, is_fixed_template_provider_type};
use crate::redact::{mask_secret, redact_json_secrets, sha256_prefix12};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{DryRunPlan, PlannedAction, StepReport, ToolOutput, VerifyEvidence};
use async_trait::async_trait;
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const DEFAULT_STREAM_FIRST_BYTE_TIMEOUT: f64 = 30.0;
const DEFAULT_REQUEST_TIMEOUT: f64 = 90.0;
const AUTO_POOL_ACTIVE_KEY_THRESHOLD: usize = 3;
const DEFAULT_UPSERT_CONCURRENCY: usize = 6;

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ProbeUpstreamMatrixTool);
    registry.register(OnboardProviderTool);
    registry.register(UpsertProviderKeysTool);
    registry.register(RepairProviderEndpointsTool);
}

// ============================================================================
// Shared input & helper types
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
struct KeySpecInput {
    #[serde(default)]
    name: Option<String>,
    api_key: String,
    #[serde(default)]
    api_formats: Option<Vec<String>>,
    #[serde(default)]
    auth_type: Option<String>,
    #[serde(default)]
    auth_type_by_format: Option<Value>,
    #[serde(default)]
    allow_auth_channel_mismatch_formats: Option<Vec<String>>,
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
    #[serde(default)]
    model_include_patterns: Option<Vec<String>>,
    #[serde(default)]
    model_exclude_patterns: Option<Vec<String>>,
    #[serde(default)]
    auto_fetch_models: Option<bool>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    internal_priority: Option<i32>,
    #[serde(default)]
    rpm_limit: Option<u32>,
    #[serde(default)]
    concurrent_limit: Option<i32>,
}

fn parse_key_inputs(keys: Option<Vec<KeySpecInput>>, keys_text: Option<&str>) -> Vec<KeySpecInput> {
    let mut out = keys.unwrap_or_default();
    if let Some(raw_text) = keys_text {
        let mut line_idx = out.len();
        for line in raw_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            line_idx += 1;
            let (name, api_key) = if let Some((left, right)) = trimmed.split_once("----") {
                let n = left.trim();
                let k = right.trim();
                (
                    if n.is_empty() {
                        format!("key-{line_idx}")
                    } else {
                        n.to_string()
                    },
                    k.to_string(),
                )
            } else {
                (format!("key-{line_idx}"), trimmed.to_string())
            };
            if api_key.is_empty() {
                continue;
            }
            out.push(KeySpecInput {
                name: Some(name),
                api_key,
                api_formats: None,
                auth_type: None,
                auth_type_by_format: None,
                allow_auth_channel_mismatch_formats: None,
                allowed_models: None,
                model_include_patterns: None,
                model_exclude_patterns: None,
                auto_fetch_models: None,
                note: None,
                is_active: None,
                internal_priority: None,
                rpm_limit: None,
                concurrent_limit: None,
            });
        }
    }
    for (idx, item) in out.iter_mut().enumerate() {
        item.api_key = item.api_key.trim().to_string();
        if item
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            item.name = Some(format!("key-{}", idx + 1));
        }
    }
    out.retain(|k| !k.api_key.is_empty());
    out
}

fn extract_str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn extract_string_vec(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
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

fn extract_provider_obj(summary: &Value) -> &Value {
    summary.get("provider").unwrap_or(summary)
}

fn key_is_active(key_obj: &Value) -> bool {
    key_obj
        .get("is_active")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn provider_has_pool_advanced_configured(summary: &Value) -> bool {
    let provider = extract_provider_obj(summary);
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

fn filter_mismatch_formats(
    mismatch: Option<Vec<String>>,
    api_formats: &[String],
) -> Option<Vec<String>> {
    let allowed: HashSet<&str> = api_formats.iter().map(String::as_str).collect();
    mismatch.map(|items| {
        items
            .into_iter()
            .filter(|fmt| allowed.contains(fmt.as_str()))
            .collect()
    })
}

fn build_read_modify_write_key_payload(
    existing: &Value,
    new_api_formats: Option<Vec<String>>,
    patch: Option<&KeySpecInput>,
) -> Value {
    let mut body = Map::new();

    // Preserve existing mutable / advanced fields from stored key object.
    for field in [
        "name",
        "auth_type",
        "auth_type_by_format",
        "rate_multipliers",
        "internal_priority",
        "global_priority_by_format",
        "rpm_limit",
        "concurrent_limit",
        "allowed_models",
        "capabilities",
        "cache_ttl_minutes",
        "max_probe_interval_minutes",
        "weekly_quota_reserve_percent",
        "is_active",
        "note",
        "auto_fetch_models",
        "locked_models",
        "model_include_patterns",
        "model_exclude_patterns",
        "proxy",
        "fingerprint",
    ] {
        if let Some(val) = existing.get(field) {
            if !val.is_null() {
                body.insert(field.to_string(), val.clone());
            }
        }
    }

    let mut final_formats =
        new_api_formats.unwrap_or_else(|| extract_string_vec(existing, "api_formats"));
    final_formats.retain(|f| !is_forbidden_auto_format(f));

    if let Some(spec) = patch {
        if let Some(name) = spec
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("name".to_string(), json!(name));
        }
        if let Some(formats) = &spec.api_formats {
            let mut merged: Vec<String> = final_formats.clone();
            for fmt in formats {
                let t = fmt.trim();
                if !t.is_empty() && !is_forbidden_auto_format(t) && !merged.iter().any(|x| x == t) {
                    merged.push(t.to_string());
                }
            }
            final_formats = merged;
        }
        if let Some(auth_type) = &spec.auth_type {
            body.insert("auth_type".to_string(), json!(auth_type));
        }
        if let Some(auth_map) = &spec.auth_type_by_format {
            body.insert("auth_type_by_format".to_string(), auth_map.clone());
        }
        if let Some(allowed) = &spec.allowed_models {
            body.insert("allowed_models".to_string(), json!(allowed));
        }
        if let Some(inc) = &spec.model_include_patterns {
            body.insert("model_include_patterns".to_string(), json!(inc));
        }
        if let Some(exc) = &spec.model_exclude_patterns {
            body.insert("model_exclude_patterns".to_string(), json!(exc));
        }
        if let Some(auto_fetch) = spec.auto_fetch_models {
            body.insert("auto_fetch_models".to_string(), json!(auto_fetch));
        }
        if let Some(note) = &spec.note {
            body.insert("note".to_string(), json!(note));
        }
        if let Some(is_active) = spec.is_active {
            body.insert("is_active".to_string(), json!(is_active));
        }
        if let Some(prio) = spec.internal_priority {
            body.insert("internal_priority".to_string(), json!(prio));
        }
        if let Some(rpm) = spec.rpm_limit {
            body.insert("rpm_limit".to_string(), json!(rpm));
        }
        if let Some(conc) = spec.concurrent_limit {
            body.insert("concurrent_limit".to_string(), json!(conc));
        }
    }

    if !final_formats.is_empty() {
        body.insert("api_formats".to_string(), json!(final_formats));
    }

    // Automatically filter `allow_auth_channel_mismatch_formats` to be a subset of `api_formats`.
    let raw_mismatch = patch
        .and_then(|s| s.allow_auth_channel_mismatch_formats.clone())
        .or_else(|| {
            existing
                .get("allow_auth_channel_mismatch_formats")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
        });
    if let Some(filtered) = filter_mismatch_formats(raw_mismatch, &final_formats) {
        body.insert(
            "allow_auth_channel_mismatch_formats".to_string(),
            json!(filtered),
        );
    }

    Value::Object(body)
}

#[derive(Debug, Clone)]
struct RevealedExistingKey {
    id: String,
    key_obj: Value,
}

async fn reveal_existing_provider_keys(
    admin: &AdminClient,
    existing_keys: &[Value],
) -> (
    Vec<RevealedExistingKey>,
    HashMap<String, RevealedExistingKey>,
) {
    let mut revealed_list = Vec::new();
    let mut by_hash = HashMap::new();

    for key_obj in existing_keys {
        let Some(key_id) = extract_str_field(key_obj, &["id", "key_id"]) else {
            continue;
        };
        let auth_type = extract_str_field(key_obj, &["auth_type"])
            .unwrap_or("api_key")
            .to_ascii_lowercase();
        if auth_type == "oauth" || auth_type == "service_account" {
            continue;
        }
        let Ok(revealed) = admin.reveal_key(key_id).await else {
            continue;
        };
        let Some(secret) = extract_str_field(&revealed, &["api_key", "secret", "key"]) else {
            continue;
        };
        let hash = sha256_prefix12(secret);
        let entry = RevealedExistingKey {
            id: key_id.to_string(),
            key_obj: key_obj.clone(),
        };
        by_hash.insert(hash, entry.clone());
        revealed_list.push(entry);
    }

    (revealed_list, by_hash)
}

async fn reveal_active_probe_keys(
    admin: &AdminClient,
    existing_keys: &[Value],
) -> Vec<ProbeKeyInput> {
    let mut out = Vec::new();
    for (idx, key_obj) in existing_keys.iter().enumerate() {
        if !key_is_active(key_obj) {
            continue;
        }
        let Some(key_id) = extract_str_field(key_obj, &["id", "key_id"]) else {
            continue;
        };
        let auth_type = extract_str_field(key_obj, &["auth_type"])
            .unwrap_or("api_key")
            .to_ascii_lowercase();
        if auth_type == "oauth" || auth_type == "service_account" {
            continue;
        }
        let Ok(revealed) = admin.reveal_key(key_id).await else {
            continue;
        };
        let Some(secret) = extract_str_field(&revealed, &["api_key", "secret", "key"]) else {
            continue;
        };
        let label = extract_str_field(key_obj, &["name"])
            .map(str::to_string)
            .unwrap_or_else(|| format!("key-{}", idx + 1));
        out.push(ProbeKeyInput::new(label, secret).with_id(key_id));
    }
    out
}

enum CreateKeyOutcome {
    Created { key_id: Option<String> },
    CreatedReconciledAfter500 { key_id: Option<String> },
    DuplicateSkipped,
    Failed(String),
}

async fn create_key_with_reconcile(
    admin: &AdminClient,
    provider_id: &str,
    payload: Value,
    plaintext_hash: &str,
    key_name: &str,
    auto_fetch_models: bool,
    pre_existing_ids: &HashSet<String>,
) -> CreateKeyOutcome {
    match admin.create_provider_key(provider_id, payload).await {
        Ok(resp) => {
            let key_id = extract_str_field(&resp, &["id", "key_id"]).map(str::to_string);
            CreateKeyOutcome::Created { key_id }
        }
        Err(McpError::UpstreamHttp {
            status: 400 | 409,
            body,
            ..
        }) if is_duplicate_key_error(&body) => CreateKeyOutcome::DuplicateSkipped,
        Err(McpError::UpstreamHttp {
            status: 500, body, ..
        }) if auto_fetch_models => {
            // Mandatory read-back reconciliation: auto_fetch_models=true can persist the key
            // before model fetching fails with 500. Never blindly double-write.
            if let Ok(after_keys) = admin.list_provider_keys(provider_id).await {
                for key_obj in &after_keys {
                    let Some(kid) = extract_str_field(key_obj, &["id", "key_id"]) else {
                        continue;
                    };
                    if pre_existing_ids.contains(kid) {
                        continue;
                    }
                    if let Ok(revealed) = admin.reveal_key(kid).await {
                        if let Some(secret) = extract_str_field(&revealed, &["api_key", "secret"]) {
                            if sha256_prefix12(secret) == plaintext_hash {
                                return CreateKeyOutcome::CreatedReconciledAfter500 {
                                    key_id: Some(kid.to_string()),
                                };
                            }
                        }
                    }
                    if extract_str_field(key_obj, &["name"]) == Some(key_name) {
                        return CreateKeyOutcome::CreatedReconciledAfter500 {
                            key_id: Some(kid.to_string()),
                        };
                    }
                }
            }
            CreateKeyOutcome::Failed(format!(
                "HTTP 500 during create_key (auto_fetch_models=true) and key not found on read-back: {body}"
            ))
        }
        Err(err) => CreateKeyOutcome::Failed(err.to_string()),
    }
}

fn is_duplicate_key_error(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    body.contains("已存在") || lower.contains("already exists") || lower.contains("duplicate")
}

/// Hard auto-pool rule: if active keys > 3 and `pool_advanced` is null/absent, automatically
/// PATCH `pool_advanced: {}` while preserving any existing `pool_advanced` object untouched.
async fn ensure_auto_pool_if_needed(
    admin: &AdminClient,
    provider_id: &str,
) -> Result<(bool, StepReport), McpError> {
    let started = Instant::now();
    let keys = admin.list_provider_keys(provider_id).await?;
    let active_count = keys.iter().filter(|k| key_is_active(k)).count();

    if active_count <= AUTO_POOL_ACTIVE_KEY_THRESHOLD {
        return Ok((
            false,
            StepReport::skipped(
                "enable_auto_pool",
                format!(
                    "active_keys={active_count} <= {AUTO_POOL_ACTIVE_KEY_THRESHOLD}; auto-pool not triggered"
                ),
            )
            .with_elapsed_ms(started.elapsed().as_millis() as u64),
        ));
    }

    let summary = admin.get_provider_summary(provider_id).await?;
    if provider_has_pool_advanced_configured(&summary) {
        return Ok((
            false,
            StepReport::skipped(
                "enable_auto_pool",
                format!(
                    "active_keys={active_count} > {AUTO_POOL_ACTIVE_KEY_THRESHOLD}, but pool_advanced already configured (preserved)"
                ),
            )
            .with_elapsed_ms(started.elapsed().as_millis() as u64),
        ));
    }

    admin
        .update_provider(provider_id, json!({ "pool_advanced": {} }))
        .await?;
    Ok((
        true,
        StepReport::ok(
            "enable_auto_pool",
            Some(format!(
                "active_keys={active_count} > {AUTO_POOL_ACTIVE_KEY_THRESHOLD}; auto-enabled pool_advanced: {{}}"
            )),
            Some(json!({ "active_keys": active_count, "pool_advanced": {} })),
        )
        .with_elapsed_ms(started.elapsed().as_millis() as u64),
    ))
}

async fn sync_model_endpoint_bindings(
    admin: &AdminClient,
    provider_id: &str,
    endpoints: &[Value],
    report: &UpstreamMatrixReport,
) -> Result<(usize, StepReport), McpError> {
    let started = Instant::now();
    if report.model_format_compatibility.is_empty() || endpoints.is_empty() {
        return Ok((
            0,
            StepReport::skipped(
                "sync_endpoint_bindings",
                "no probed model compatibility matrix or endpoints available",
            )
            .with_elapsed_ms(started.elapsed().as_millis() as u64),
        ));
    }

    // Build format -> endpoint_id lookup for active endpoints.
    let mut endpoints_by_format: BTreeMap<String, String> = BTreeMap::new();
    for ep in endpoints {
        let is_active = ep.get("is_active").and_then(Value::as_bool).unwrap_or(true);
        if !is_active {
            continue;
        }
        if let (Some(fmt), Some(eid)) = (
            extract_str_field(ep, &["api_format"]),
            extract_str_field(ep, &["id", "endpoint_id"]),
        ) {
            endpoints_by_format.insert(fmt.to_string(), eid.to_string());
        }
    }

    if endpoints_by_format.is_empty() {
        return Ok((
            0,
            StepReport::skipped("sync_endpoint_bindings", "no active endpoints to bind")
                .with_elapsed_ms(started.elapsed().as_millis() as u64),
        ));
    }

    let provider_models = match admin.list_provider_models(provider_id).await {
        Ok(models) => models,
        Err(err) => {
            return Ok((
                0,
                StepReport::skipped(
                    "sync_endpoint_bindings",
                    format!("could not list provider models: {err}"),
                )
                .with_elapsed_ms(started.elapsed().as_millis() as u64),
            ));
        }
    };

    let mut updated_models = Vec::new();
    for model_row in &provider_models {
        let Some(model_row_id) = extract_str_field(model_row, &["id", "model_id"]) else {
            continue;
        };
        let model_name = extract_str_field(
            model_row,
            &[
                "provider_model_name",
                "model_name",
                "name",
                "global_model_id",
            ],
        );
        let Some(model_name) = model_name else {
            continue;
        };

        // Prefer restricted models explicitly, or any model whose probed compatibility narrows bindings.
        let Some(working_formats) = report
            .format_restricted_models
            .get(model_name)
            .or_else(|| report.model_format_compatibility.get(model_name))
        else {
            continue;
        };

        let working_set: HashSet<&str> = working_formats.iter().map(String::as_str).collect();
        let mut bindings = Vec::new();
        let mut active_bindings_count = 0usize;

        for (ep_format, ep_id) in &endpoints_by_format {
            let active = working_set.contains(ep_format.as_str());
            if active {
                active_bindings_count += 1;
            }
            bindings.push(json!({
                "endpoint_id": ep_id,
                "is_active": active,
            }));
        }

        // Only write bindings when at least one endpoint is active (Aether requires >= 1 active binding).
        if active_bindings_count == 0 {
            continue;
        }

        // Write bindings when restricted or explicitly narrowed.
        let is_restricted = report.format_restricted_models.contains_key(model_name)
            || active_bindings_count < endpoints_by_format.len();
        if !is_restricted {
            continue;
        }

        admin
            .update_provider_model(
                provider_id,
                model_row_id,
                json!({ "endpoint_bindings": bindings }),
            )
            .await?;
        updated_models.push(json!({
            "model_id": model_row_id,
            "model_name": model_name,
            "active_formats": working_formats,
        }));
    }

    let count = updated_models.len();
    let step = if count > 0 {
        StepReport::ok(
            "sync_endpoint_bindings",
            Some(format!(
                "updated endpoint_bindings for {count} provider model(s)"
            )),
            Some(json!({ "updated_models": updated_models })),
        )
    } else {
        StepReport::skipped(
            "sync_endpoint_bindings",
            "no provider model rows required narrowed endpoint_bindings",
        )
    };

    Ok((
        count,
        step.with_elapsed_ms(started.elapsed().as_millis() as u64),
    ))
}

async fn run_direct_model_verification(
    admin: &AdminClient,
    provider_id: &str,
    checks: &[(String, Option<String>)],
) -> Vec<VerifyEvidence> {
    let mut evidence = Vec::new();
    for (model, api_format) in checks {
        let mut payload = json!({
            "provider_id": provider_id,
            "model": model,
            "mode": "direct",
        });
        if let Some(fmt) = api_format {
            payload["api_format"] = json!(fmt);
        }

        let check_label = match api_format {
            Some(fmt) => format!("test-model direct {model} ({fmt})"),
            None => format!("test-model direct {model}"),
        };

        let started = Instant::now();
        match admin.test_provider_model(payload).await {
            Ok(resp) => {
                let elapsed = started.elapsed().as_millis() as u64;
                let verified = resp
                    .get("success")
                    .or_else(|| resp.get("ok"))
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| {
                        resp.get("status").and_then(Value::as_str).is_some_and(|s| {
                            s.eq_ignore_ascii_case("ok") || s.eq_ignore_ascii_case("success")
                        })
                    });
                let status_code = resp
                    .get("status_code")
                    .and_then(Value::as_u64)
                    .map(|v| v as u16)
                    .or_else(|| verified.then_some(200));
                let latency_ms = resp
                    .get("latency_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(elapsed);
                let detail =
                    extract_str_field(&resp, &["message", "error", "detail"]).map(str::to_string);
                evidence.push(VerifyEvidence {
                    verified,
                    check: check_label,
                    status_code,
                    latency_ms: Some(latency_ms),
                    detail,
                    sample: Some(redact_json_secrets(&resp)),
                });
            }
            Err(err) => {
                evidence.push(VerifyEvidence {
                    verified: false,
                    check: check_label,
                    status_code: err.http_status(),
                    latency_ms: Some(started.elapsed().as_millis() as u64),
                    detail: Some(err.to_string()),
                    sample: None,
                });
            }
        }
    }
    evidence
}

fn select_verification_targets(
    report: Option<&UpstreamMatrixReport>,
    explicit_models: Option<&[String]>,
) -> Vec<(String, Option<String>)> {
    let mut targets: Vec<(String, Option<String>)> = Vec::new();
    let mut covered_formats: HashSet<String> = HashSet::new();

    if let Some(rep) = report {
        for cell in &rep.matrix {
            if cell.supported && !covered_formats.contains(&cell.api_format) {
                covered_formats.insert(cell.api_format.clone());
                targets.push((cell.model.clone(), Some(cell.api_format.clone())));
            }
        }
        if targets.is_empty() {
            if let Some(first_model) = rep
                .keys
                .iter()
                .flat_map(|k| k.available_models.iter())
                .next()
            {
                targets.push((first_model.clone(), None));
            }
        }
    }

    if targets.is_empty() {
        if let Some(models) = explicit_models {
            if let Some(first) = models.first() {
                targets.push((first.clone(), None));
            }
        }
    }

    targets
}

fn header_rules_to_json(rules: &[RecommendedHeaderRule]) -> Value {
    Value::Array(
        rules
            .iter()
            .map(|r| {
                json!({
                    "action": r.action,
                    "key": r.key,
                    "value": r.value,
                })
            })
            .collect(),
    )
}

fn merge_endpoint_header_rules(
    existing: Option<&Value>,
    recommended: &[RecommendedHeaderRule],
) -> (Value, bool) {
    let mut items: Vec<Value> = existing
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut changed = false;

    for rule in recommended {
        let matched = items.iter_mut().find(|item| {
            let same_action = item
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|a| a.eq_ignore_ascii_case(&rule.action));
            let same_key = item
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.eq_ignore_ascii_case(&rule.key));
            same_action && same_key
        });

        match matched {
            Some(existing_rule) => {
                if existing_rule.get("value").and_then(Value::as_str) != Some(rule.value.as_str()) {
                    existing_rule["value"] = json!(rule.value);
                    changed = true;
                }
            }
            None => {
                items.push(json!({
                    "action": rule.action,
                    "key": rule.key,
                    "value": rule.value,
                }));
                changed = true;
            }
        }
    }

    (Value::Array(items), changed)
}

fn derive_default_base_url_for_format(raw_base: &str, api_format: &str) -> String {
    let trimmed = raw_base.trim().trim_end_matches('/');
    match api_format {
        FMT_GEMINI_GENERATE_CONTENT => ensure_gemini_v1beta_base_url(trimmed),
        FMT_CLAUDE_MESSAGES => {
            if trimmed.ends_with("/v1")
                || trimmed.ends_with("/anthropic/v1")
                || trimmed.ends_with("/coding/v1")
                || trimmed.ends_with("/claude/v1")
                || trimmed.ends_with("/api/v1")
            {
                trimmed.to_string()
            } else {
                format!("{trimmed}/v1")
            }
        }
        _ => {
            let root = strip_known_version_suffix(trimmed);
            if trimmed.ends_with("/v1")
                || trimmed.ends_with("/v4")
                || trimmed.ends_with("/coding/v1")
            {
                trimmed.to_string()
            } else {
                format!("{root}/v1")
            }
        }
    }
}

fn pick_primary_base_url(endpoints: &[Value]) -> Option<String> {
    endpoints
        .iter()
        .find(|e| extract_str_field(e, &["api_format"]) == Some(FMT_OPENAI_CHAT))
        .or_else(|| endpoints.first())
        .and_then(|e| extract_str_field(e, &["base_url"]))
        .map(str::to_string)
}

// ============================================================================
// Tool 1: probe_upstream_matrix
// ============================================================================

pub struct ProbeUpstreamMatrixTool;

#[derive(Debug, Deserialize)]
struct ProbeUpstreamMatrixArgs {
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    keys: Option<Vec<KeySpecInput>>,
    #[serde(default)]
    keys_text: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    max_models_per_family: Option<usize>,
    #[serde(default)]
    probe_formats: Option<Vec<String>>,
    #[serde(default)]
    fast_timeout_secs: Option<f64>,
    #[serde(default)]
    slow_timeout_secs: Option<f64>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
}

#[async_trait]
impl McpTool for ProbeUpstreamMatrixTool {
    fn name(&self) -> &'static str {
        "probe_upstream_matrix"
    }

    fn description(&self) -> &'static str {
        "Probe an upstream site (or existing provider_id) across API formats and models with strict JSON validation, UA client-gate detection, per-host rate limiting, and full key redaction."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "base_url": { "type": "string", "description": "Upstream base URL (required unless provider_id is supplied)." },
                "keys": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "api_key": { "type": "string" }
                        },
                        "required": ["api_key"]
                    }
                },
                "keys_text": { "type": "string", "description": "Optional newline-separated `name----api_key` or raw key lines." },
                "provider_id": { "type": "string", "description": "Existing provider ID to probe using its active keys in memory (never echoed)." },
                "models": { "type": "array", "items": { "type": "string" } },
                "max_models_per_family": { "type": "integer", "minimum": 1, "default": 1 },
                "probe_formats": { "type": "array", "items": { "type": "string" } },
                "fast_timeout_secs": { "type": "number", "default": 15 },
                "slow_timeout_secs": { "type": "number", "default": 60 },
                "proxy_url": { "type": "string" },
                "headers": { "type": "object", "additionalProperties": { "type": "string" } }
            }
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let parsed: ProbeUpstreamMatrixArgs = serde_json::from_value(args).map_err(|err| {
            McpError::InvalidParams(format!("invalid probe_upstream_matrix args: {err}"))
        })?;

        let (base_url, probe_keys) = if let Some(pid) = parsed
            .provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let endpoints = ctx.admin.list_provider_endpoints(pid).await?;
            let keys = ctx.admin.list_provider_keys(pid).await?;
            let resolved_base = parsed
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| pick_primary_base_url(&endpoints))
                .ok_or_else(|| {
                    McpError::InvalidParams(format!(
                        "provider '{pid}' has no endpoints and no base_url override was provided"
                    ))
                })?;

            let revealed = reveal_active_probe_keys(&ctx.admin, &keys).await;
            if revealed.is_empty() {
                return Err(McpError::InvalidParams(format!(
                    "provider '{pid}' has no active API keys available for probing"
                )));
            }
            (resolved_base, revealed)
        } else {
            let base = parsed
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    McpError::InvalidParams(
                        "either provider_id or base_url + keys must be provided".into(),
                    )
                })?
                .to_string();
            let raw_keys = parse_key_inputs(parsed.keys, parsed.keys_text.as_deref());
            if raw_keys.is_empty() {
                return Err(McpError::InvalidParams(
                    "at least one API key (keys or keys_text) is required when provider_id is omitted"
                        .into(),
                ));
            }
            let probe_keys = raw_keys
                .into_iter()
                .enumerate()
                .map(|(idx, k)| {
                    ProbeKeyInput::new(
                        k.name.unwrap_or_else(|| format!("key-{}", idx + 1)),
                        k.api_key,
                    )
                })
                .collect();
            (base, probe_keys)
        };

        let mut options = MatrixProbeOptions::new(base_url, probe_keys);
        options.models = parsed.models;
        options.max_models_per_family = parsed.max_models_per_family.unwrap_or(1).max(1);
        options.probe_formats = parsed.probe_formats;
        if let Some(secs) = parsed.fast_timeout_secs.filter(|v| *v > 0.0) {
            options.fast_timeout = Duration::from_secs_f64(secs);
        }
        if let Some(secs) = parsed.slow_timeout_secs.filter(|v| *v > 0.0) {
            options.slow_timeout = Duration::from_secs_f64(secs);
        }
        options.proxy_url = parsed
            .proxy_url
            .or_else(|| ctx.default_upstream_proxy.clone());
        if let Some(hdrs) = parsed.headers {
            options.extra_headers = hdrs;
        }

        let report = probe_site_and_matrix(options).await?;
        let data = redact_json_secrets(&serde_json::to_value(&report)?);
        let summary = format!(
            "Probed {} key(s) at {}: {} recommended endpoint(s), {} matrix cell(s)",
            report.keys.len(),
            report.normalized_base_url,
            report.recommended_endpoints.len(),
            report.matrix.len()
        );
        Ok(ToolOutput::ok_with_summary(summary, data))
    }
}

// ============================================================================
// Tool 2: onboard_provider
// ============================================================================

pub struct OnboardProviderTool;

#[derive(Debug, Deserialize)]
struct OnboardProviderArgs {
    name: String,
    #[serde(default)]
    provider_type: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    keys: Option<Vec<KeySpecInput>>,
    #[serde(default)]
    keys_text: Option<String>,
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    api_formats: Option<Vec<String>>,
    #[serde(default)]
    allow_existing: bool,
    #[serde(default = "default_true")]
    auto_probe: bool,
    #[serde(default)]
    auto_fetch_models: Option<bool>,
    #[serde(default)]
    stream_first_byte_timeout: Option<f64>,
    #[serde(default)]
    request_timeout: Option<f64>,
    #[serde(default)]
    provider_priority: Option<i32>,
    #[serde(default)]
    routing_group_id: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    website: Option<String>,
    #[serde(default)]
    billing_type: Option<String>,
    #[serde(default)]
    pool_advanced: Option<Value>,
    #[serde(default)]
    proxy: Option<Value>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default = "default_true")]
    verify: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    fast_timeout_secs: Option<f64>,
    #[serde(default)]
    slow_timeout_secs: Option<f64>,
}

fn default_true() -> bool {
    true
}

#[async_trait]
impl McpTool for OnboardProviderTool {
    fn name(&self) -> &'static str {
        "onboard_provider"
    }

    fn description(&self) -> &'static str {
        "End-to-end ordered provider onboarding: duplicate check, fixed-template detection, upstream probing, provider/endpoint/key creation with 500 read-back reconciliation, auto-pool (>3 active keys), exact endpoint_bindings sync, cache invalidation, and direct test-model verification."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "provider_type": { "type": "string" },
                "base_url": { "type": "string" },
                "keys": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["api_key"],
                        "properties": {
                            "name": { "type": "string" },
                            "api_key": { "type": "string" },
                            "api_formats": { "type": "array", "items": { "type": "string" } },
                            "auth_type": { "type": "string" },
                            "allowed_models": { "type": "array", "items": { "type": "string" } },
                            "model_exclude_patterns": { "type": "array", "items": { "type": "string" } },
                            "auto_fetch_models": { "type": "boolean" },
                            "note": { "type": "string" }
                        }
                    }
                },
                "keys_text": { "type": "string" },
                "models": { "type": "array", "items": { "type": "string" } },
                "api_formats": { "type": "array", "items": { "type": "string" } },
                "allow_existing": { "type": "boolean", "default": false },
                "auto_probe": { "type": "boolean", "default": true },
                "auto_fetch_models": { "type": "boolean", "default": false },
                "stream_first_byte_timeout": { "type": "number", "default": 30 },
                "request_timeout": { "type": "number", "default": 90 },
                "provider_priority": { "type": "integer" },
                "routing_group_id": { "type": "string" },
                "description": { "type": "string" },
                "website": { "type": "string" },
                "billing_type": { "type": "string" },
                "pool_advanced": { "type": "object" },
                "proxy": {},
                "proxy_url": { "type": "string" },
                "verify": { "type": "boolean", "default": true },
                "dry_run": { "type": "boolean", "default": false },
                "fast_timeout_secs": { "type": "number" },
                "slow_timeout_secs": { "type": "number" }
            }
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let parsed: OnboardProviderArgs = serde_json::from_value(args).map_err(|err| {
            McpError::InvalidParams(format!("invalid onboard_provider args: {err}"))
        })?;

        let provider_name = parsed.name.trim().to_string();
        if provider_name.is_empty() {
            return Err(McpError::InvalidParams("name must not be empty".into()));
        }

        let input_keys = parse_key_inputs(parsed.keys, parsed.keys_text.as_deref());
        let first_key_hint = input_keys.first().map(|k| k.api_key.as_str());
        let official_profile = parsed
            .base_url
            .as_deref()
            .and_then(|url| detect_official_vendor_profile(url, first_key_hint));

        let provider_type = parsed
            .provider_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| {
                official_profile
                    .as_ref()
                    .map(|p| p.suggested_provider_type.clone())
            })
            .unwrap_or_else(|| "custom".to_string());

        let is_fixed_template = is_fixed_template_provider_type(&provider_type);

        // Guard: reject raw `create_key` attempts with auth_type=oauth + api_key.
        for key in &input_keys {
            let auth_is_oauth = key
                .auth_type
                .as_deref()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("oauth"));
            if auth_is_oauth {
                return Err(McpError::InvalidParams(format!(
                    "cannot onboard key '{}' with auth_type=oauth via create_key; use OAuth import tools (import_refresh_token / batch_import_oauth) instead",
                    key.name.as_deref().unwrap_or("unnamed")
                )));
            }
        }
        if is_fixed_template && !input_keys.is_empty() {
            return Err(McpError::InvalidParams(format!(
                "provider_type '{provider_type}' is a fixed OAuth template; create the provider without raw api_key items and import credentials via OAuth tools"
            )));
        }

        let mut steps: Vec<StepReport> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();

        // Step 1: Duplicate provider check.
        let s1_start = Instant::now();
        let summary_items = ctx
            .admin
            .collect_paginated(
                "/api/admin/providers/summary",
                &[("search", provider_name.clone())],
                &["items", "providers", "data"],
                100,
            )
            .await?;

        let existing_provider = summary_items.iter().find(|item| {
            let obj = extract_provider_obj(item);
            extract_str_field(obj, &["name"])
                .is_some_and(|n| n.eq_ignore_ascii_case(&provider_name))
        });

        let existing_provider_id = existing_provider
            .and_then(|item| extract_str_field(extract_provider_obj(item), &["id", "provider_id"]))
            .map(str::to_string);

        if let Some(existing_id) = &existing_provider_id {
            if !parsed.allow_existing {
                return Err(McpError::InvalidParams(format!(
                    "provider '{provider_name}' already exists (id={existing_id}); pass allow_existing=true to reuse it"
                )));
            }
            steps.push(
                StepReport::ok(
                    "check_duplicate_provider",
                    Some(format!(
                        "reusing existing provider '{provider_name}' (id={existing_id})"
                    )),
                    Some(json!({ "provider_id": existing_id, "reused": true })),
                )
                .with_elapsed_ms(s1_start.elapsed().as_millis() as u64),
            );
        } else {
            steps.push(
                StepReport::ok(
                    "check_duplicate_provider",
                    Some(format!(
                        "no duplicate provider named '{provider_name}' found"
                    )),
                    Some(json!({ "reused": false })),
                )
                .with_elapsed_ms(s1_start.elapsed().as_millis() as u64),
            );
        }

        // Step 2: Upstream matrix probing (non-fixed templates only when auto_probe=true).
        let mut probe_report: Option<UpstreamMatrixReport> = None;
        if !is_fixed_template && parsed.auto_probe && !input_keys.is_empty() {
            if let Some(base_url) = parsed
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let s2_start = Instant::now();
                let probe_keys: Vec<ProbeKeyInput> = input_keys
                    .iter()
                    .enumerate()
                    .map(|(idx, k)| {
                        ProbeKeyInput::new(
                            k.name.clone().unwrap_or_else(|| format!("key-{}", idx + 1)),
                            k.api_key.clone(),
                        )
                    })
                    .collect();
                let mut opts = MatrixProbeOptions::new(base_url, probe_keys);
                opts.models = parsed.models.clone();
                opts.probe_formats = parsed.api_formats.clone();
                opts.proxy_url = parsed
                    .proxy_url
                    .clone()
                    .or_else(|| ctx.default_upstream_proxy.clone());
                if let Some(fast) = parsed.fast_timeout_secs.filter(|v| *v > 0.0) {
                    opts.fast_timeout = Duration::from_secs_f64(fast);
                }
                if let Some(slow) = parsed.slow_timeout_secs.filter(|v| *v > 0.0) {
                    opts.slow_timeout = Duration::from_secs_f64(slow);
                }

                let report = probe_site_and_matrix(opts).await?;
                warnings.extend(report.warnings.clone());
                steps.push(
                    StepReport::ok(
                        "probe_upstream",
                        Some(format!(
                            "probed {}: {} recommended endpoint(s), {} matrix cell(s)",
                            report.normalized_base_url,
                            report.recommended_endpoints.len(),
                            report.matrix.len()
                        )),
                        Some(json!({
                            "normalized_base_url": report.normalized_base_url,
                            "recommended_formats": report.recommended_endpoints.iter().map(|e| &e.api_format).collect::<Vec<_>>(),
                        })),
                    )
                    .with_elapsed_ms(s2_start.elapsed().as_millis() as u64),
                );
                probe_report = Some(report);
            } else {
                steps.push(StepReport::skipped(
                    "probe_upstream",
                    "base_url not supplied; skipped upstream probing",
                ));
            }
        } else if is_fixed_template {
            steps.push(StepReport::skipped(
                "probe_upstream",
                format!("fixed template '{provider_type}' uses backend-managed endpoints"),
            ));
        } else {
            steps.push(StepReport::skipped(
                "probe_upstream",
                "auto_probe disabled or no keys provided",
            ));
        }

        // Compute desired endpoints for non-fixed template.
        let desired_endpoints = if is_fixed_template {
            Vec::new()
        } else {
            compute_desired_endpoints(
                probe_report.as_ref(),
                official_profile.as_ref(),
                parsed.base_url.as_deref(),
                parsed.api_formats.as_deref(),
            )
        };

        let stream_first_byte_timeout = parsed
            .stream_first_byte_timeout
            .unwrap_or(DEFAULT_STREAM_FIRST_BYTE_TIMEOUT);
        let request_timeout = parsed.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);

        // Dry-run exit before any mutations.
        if parsed.dry_run {
            let mut actions = Vec::new();
            if let Some(existing_id) = &existing_provider_id {
                actions.push(PlannedAction {
                    action: "reuse_provider".to_string(),
                    target: existing_id.clone(),
                    method: None,
                    path: None,
                    details: Some(json!({ "name": provider_name, "provider_type": provider_type })),
                    reversible: true,
                });
            } else {
                actions.push(PlannedAction {
                    action: "create_provider".to_string(),
                    target: provider_name.clone(),
                    method: Some("POST".to_string()),
                    path: Some("/api/admin/providers".to_string()),
                    details: Some(json!({
                        "name": provider_name,
                        "provider_type": provider_type,
                        "stream_first_byte_timeout": stream_first_byte_timeout,
                        "request_timeout": request_timeout,
                    })),
                    reversible: true,
                });
            }

            if is_fixed_template {
                actions.push(PlannedAction {
                    action: "verify_auto_generated_endpoints".to_string(),
                    target: provider_name.clone(),
                    method: Some("GET".to_string()),
                    path: Some(
                        "/api/admin/endpoints/providers/{provider_id}/endpoints".to_string(),
                    ),
                    details: Some(json!({ "skip_manual_endpoint_post": true })),
                    reversible: true,
                });
            } else {
                for ep in &desired_endpoints {
                    actions.push(PlannedAction {
                        action: "create_endpoint".to_string(),
                        target: format!("{}:{}", ep.api_format, ep.base_url),
                        method: Some("POST".to_string()),
                        path: Some(
                            "/api/admin/endpoints/providers/{provider_id}/endpoints".to_string(),
                        ),
                        details: Some(json!({
                            "api_format": ep.api_format,
                            "base_url": ep.base_url,
                            "header_rules": ep.header_rules,
                        })),
                        reversible: true,
                    });
                }
            }

            for key in &input_keys {
                actions.push(PlannedAction {
                    action: "create_key".to_string(),
                    target: key.name.clone().unwrap_or_else(|| "unnamed".to_string()),
                    method: Some("POST".to_string()),
                    path: Some("/api/admin/endpoints/providers/{provider_id}/keys".to_string()),
                    details: Some(json!({
                        "masked_key": mask_secret(&key.api_key),
                        "sha256_prefix12": sha256_prefix12(&key.api_key),
                    })),
                    reversible: true,
                });
            }

            if input_keys.len() > AUTO_POOL_ACTIVE_KEY_THRESHOLD && parsed.pool_advanced.is_none() {
                actions.push(PlannedAction {
                    action: "enable_auto_pool".to_string(),
                    target: provider_name.clone(),
                    method: Some("PATCH".to_string()),
                    path: Some("/api/admin/providers/{provider_id}".to_string()),
                    details: Some(json!({ "pool_advanced": {} })),
                    reversible: true,
                });
            }

            if let Some(rep) = &probe_report {
                if !rep.format_restricted_models.is_empty() {
                    actions.push(PlannedAction {
                        action: "sync_endpoint_bindings".to_string(),
                        target: provider_name.clone(),
                        method: Some("PATCH".to_string()),
                        path: Some(
                            "/api/admin/providers/{provider_id}/models/{model_id}".to_string(),
                        ),
                        details: Some(
                            json!({ "format_restricted_models": rep.format_restricted_models }),
                        ),
                        reversible: true,
                    });
                }
            }

            actions.push(PlannedAction {
                action: "invalidate_routing_cache".to_string(),
                target: "gateway_routing_cache".to_string(),
                method: Some("POST".to_string()),
                path: Some("/api/admin/monitoring/cache/invalidate-routing".to_string()),
                details: None,
                reversible: true,
            });

            let plan = DryRunPlan::new(
                format!(
                    "Dry-run onboard plan for '{}' (type={}, endpoints={}, keys={})",
                    provider_name,
                    provider_type,
                    desired_endpoints.len(),
                    input_keys.len()
                ),
                actions,
            )
            .with_warnings(warnings);

            let data = redact_json_secrets(&json!({
                "plan": plan,
                "is_fixed_template": is_fixed_template,
                "official_vendor_profile": official_profile,
                "probe_report": probe_report,
            }));
            return Ok(ToolOutput::ok_with_summary(plan.summary.clone(), data));
        }

        // Step 3: Create or reuse Provider.
        let s3_start = Instant::now();
        let provider_id = if let Some(existing_id) = existing_provider_id {
            existing_id
        } else {
            let mut body = json!({
                "name": provider_name,
                "provider_type": provider_type,
                "stream_first_byte_timeout": stream_first_byte_timeout,
                "request_timeout": request_timeout,
            });
            if let Some(desc) = &parsed.description {
                body["description"] = json!(desc);
            }
            if let Some(web) = &parsed.website {
                body["website"] = json!(web);
            }
            if let Some(bt) = &parsed.billing_type {
                body["billing_type"] = json!(bt);
            }
            if let Some(prio) = parsed.provider_priority {
                body["provider_priority"] = json!(prio);
            }
            if let Some(rg) = &parsed.routing_group_id {
                body["routing_group_id"] = json!(rg);
            }
            if let Some(pa) = &parsed.pool_advanced {
                body["pool_advanced"] = pa.clone();
            }
            if let Some(proxy) = &parsed.proxy {
                body["proxy"] = proxy.clone();
            }

            let created = ctx.admin.create_provider(body).await?;
            let pid = extract_str_field(extract_provider_obj(&created), &["id", "provider_id"])
                .ok_or_else(|| {
                    McpError::Internal("create_provider response missing provider id".into())
                })?
                .to_string();

            steps.push(
                StepReport::ok(
                    "create_provider",
                    Some(format!(
                        "created provider '{provider_name}' (id={pid}, type={provider_type})"
                    )),
                    Some(json!({
                        "provider_id": pid,
                        "provider_type": provider_type,
                        "stream_first_byte_timeout": stream_first_byte_timeout,
                        "request_timeout": request_timeout,
                    })),
                )
                .with_elapsed_ms(s3_start.elapsed().as_millis() as u64),
            );
            pid
        };

        // Step 4: Endpoints handling.
        let s4_start = Instant::now();
        let mut current_endpoints = ctx.admin.list_provider_endpoints(&provider_id).await?;
        if is_fixed_template {
            if current_endpoints.is_empty() {
                warnings.push(format!(
                    "fixed-template provider '{provider_id}' currently has 0 auto-generated endpoints; verify gateway template provisioning"
                ));
            }
            steps.push(
                StepReport::ok(
                    "verify_fixed_template_endpoints",
                    Some(format!(
                        "skipped manual endpoint creation for fixed template '{provider_type}'; verified {} auto-generated endpoint(s)",
                        current_endpoints.len()
                    )),
                    Some(json!({
                        "endpoint_count": current_endpoints.len(),
                        "formats": current_endpoints.iter().filter_map(|e| extract_str_field(e, &["api_format"])).collect::<Vec<_>>(),
                    })),
                )
                .with_elapsed_ms(s4_start.elapsed().as_millis() as u64),
            );
        } else {
            let mut existing_formats: HashSet<String> = current_endpoints
                .iter()
                .filter_map(|e| extract_str_field(e, &["api_format"]).map(str::to_string))
                .collect();
            let mut created_endpoints = Vec::new();

            for desired in &desired_endpoints {
                if is_forbidden_auto_format(&desired.api_format)
                    || existing_formats.contains(&desired.api_format)
                {
                    continue;
                }
                let default_body_rules = ctx
                    .admin
                    .get_default_endpoint_body_rules(&desired.api_format)
                    .await
                    .ok()
                    .and_then(|v| {
                        v.get("body_rules")
                            .cloned()
                            .or_else(|| v.is_array().then_some(v))
                    });

                let mut ep_body = json!({
                    "provider_id": provider_id,
                    "api_format": desired.api_format,
                    "base_url": desired.base_url,
                });
                if !desired.header_rules.is_empty() {
                    ep_body["header_rules"] = header_rules_to_json(&desired.header_rules);
                }
                if let Some(br) = default_body_rules {
                    if !br.is_null() {
                        ep_body["body_rules"] = br;
                    }
                }
                let created_ep = ctx
                    .admin
                    .create_provider_endpoint(&provider_id, ep_body)
                    .await?;
                existing_formats.insert(desired.api_format.clone());
                created_endpoints.push(desired.api_format.clone());
                current_endpoints.push(created_ep);
            }

            steps.push(
                StepReport::ok(
                    "ensure_endpoints",
                    Some(format!(
                        "created {} endpoint(s), total {} endpoint(s)",
                        created_endpoints.len(),
                        current_endpoints.len()
                    )),
                    Some(json!({
                        "created_formats": created_endpoints,
                        "total_endpoints": current_endpoints.len(),
                    })),
                )
                .with_elapsed_ms(s4_start.elapsed().as_millis() as u64),
            );
        }

        // Step 5: Batch import Keys with plaintext dedup and 500 read-back reconciliation.
        let s5_start = Instant::now();
        let existing_keys = ctx.admin.list_provider_keys(&provider_id).await?;
        let mut known_key_ids: HashSet<String> = existing_keys
            .iter()
            .filter_map(|k| extract_str_field(k, &["id", "key_id"]).map(str::to_string))
            .collect();
        let (_, existing_by_hash) = reveal_existing_provider_keys(&ctx.admin, &existing_keys).await;
        let mut seen_hashes: HashSet<String> = existing_by_hash.keys().cloned().collect();

        let provider_endpoint_formats: Vec<String> = current_endpoints
            .iter()
            .filter_map(|e| extract_str_field(e, &["api_format"]).map(str::to_string))
            .filter(|f| !is_forbidden_auto_format(f))
            .collect();

        let mut created_count = 0usize;
        let mut reconciled_after_500_count = 0usize;
        let mut dup_skipped_count = 0usize;
        let mut failed_count = 0usize;
        let mut key_failures: Vec<Value> = Vec::new();

        for (idx, spec) in input_keys.iter().enumerate() {
            let hash = sha256_prefix12(&spec.api_key);
            if seen_hashes.contains(&hash) {
                dup_skipped_count += 1;
                continue;
            }

            let probed_key_summary = probe_report
                .as_ref()
                .and_then(|rep| rep.keys.iter().find(|k| k.key.sha256_prefix12 == hash));

            let mut key_formats = spec
                .api_formats
                .clone()
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    probed_key_summary
                        .map(|k| k.working_formats.clone())
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or_else(|| provider_endpoint_formats.clone());
            key_formats.retain(|f| !is_forbidden_auto_format(f));

            let auth_type = spec
                .auth_type
                .clone()
                .or_else(|| {
                    probe_report
                        .as_ref()
                        .map(|rep| rep.recommended_auth_type.clone())
                })
                .unwrap_or_else(|| "bearer".to_string());

            let auth_type_by_format = spec.auth_type_by_format.clone().or_else(|| {
                probed_key_summary
                    .filter(|k| !k.auth_type_by_format.is_empty())
                    .map(|k| json!(k.auth_type_by_format))
                    .or_else(|| {
                        probe_report
                            .as_ref()
                            .filter(|r| !r.auth_type_by_format.is_empty())
                            .map(|r| json!(r.auth_type_by_format))
                    })
            });

            let key_name = spec
                .name
                .clone()
                .unwrap_or_else(|| format!("key-{}", idx + 1));
            let auto_fetch = spec
                .auto_fetch_models
                .or(parsed.auto_fetch_models)
                .unwrap_or(false);

            let mut key_body = json!({
                "name": key_name,
                "api_key": spec.api_key,
                "auth_type": auth_type,
                "auto_fetch_models": auto_fetch,
            });
            if !key_formats.is_empty() {
                key_body["api_formats"] = json!(key_formats);
            }
            if let Some(atf) = auth_type_by_format {
                key_body["auth_type_by_format"] = atf;
            }
            if let Some(allowed) = &spec.allowed_models {
                key_body["allowed_models"] = json!(allowed);
            }
            if let Some(inc) = &spec.model_include_patterns {
                key_body["model_include_patterns"] = json!(inc);
            }
            if let Some(exc) = &spec.model_exclude_patterns {
                key_body["model_exclude_patterns"] = json!(exc);
            }
            if let Some(note) = &spec.note {
                key_body["note"] = json!(note);
            }
            if let Some(prio) = spec.internal_priority {
                key_body["internal_priority"] = json!(prio);
            }
            if let Some(rpm) = spec.rpm_limit {
                key_body["rpm_limit"] = json!(rpm);
            }
            if let Some(conc) = spec.concurrent_limit {
                key_body["concurrent_limit"] = json!(conc);
            }
            if let Some(filtered_mismatch) = filter_mismatch_formats(
                spec.allow_auth_channel_mismatch_formats.clone(),
                &key_formats,
            ) {
                key_body["allow_auth_channel_mismatch_formats"] = json!(filtered_mismatch);
            }

            match create_key_with_reconcile(
                &ctx.admin,
                &provider_id,
                key_body,
                &hash,
                &key_name,
                auto_fetch,
                &known_key_ids,
            )
            .await
            {
                CreateKeyOutcome::Created { key_id } => {
                    created_count += 1;
                    seen_hashes.insert(hash);
                    if let Some(kid) = key_id {
                        known_key_ids.insert(kid);
                    }
                }
                CreateKeyOutcome::CreatedReconciledAfter500 { key_id } => {
                    created_count += 1;
                    reconciled_after_500_count += 1;
                    seen_hashes.insert(hash);
                    if let Some(kid) = key_id {
                        known_key_ids.insert(kid);
                    }
                    warnings.push(format!(
                        "key '{}' returned HTTP 500 with auto_fetch_models=true, but read-back confirmed it was persisted (avoided duplicate write)",
                        key_name
                    ));
                }
                CreateKeyOutcome::DuplicateSkipped => {
                    dup_skipped_count += 1;
                    seen_hashes.insert(hash);
                }
                CreateKeyOutcome::Failed(reason) => {
                    failed_count += 1;
                    key_failures.push(json!({
                        "name": key_name,
                        "masked_key": mask_secret(&spec.api_key),
                        "sha256_prefix12": hash,
                        "error": reason,
                    }));
                }
            }
        }

        steps.push(
            StepReport::ok(
                "import_keys",
                Some(format!(
                    "total={}, created={} (reconciled_after_500={}), dup_skipped={}, failed={}",
                    input_keys.len(),
                    created_count,
                    reconciled_after_500_count,
                    dup_skipped_count,
                    failed_count
                )),
                Some(json!({
                    "total": input_keys.len(),
                    "created": created_count,
                    "reconciled_after_500": reconciled_after_500_count,
                    "dup_skipped": dup_skipped_count,
                    "failed": failed_count,
                    "failures": key_failures,
                })),
            )
            .with_elapsed_ms(s5_start.elapsed().as_millis() as u64),
        );

        // Step 6: Auto-enable pool_advanced: {} when active keys > 3.
        let (auto_pool_enabled, pool_step) =
            ensure_auto_pool_if_needed(&ctx.admin, &provider_id).await?;
        steps.push(pool_step);

        // Step 7: Sync exact model endpoint_bindings if probe discovered format restrictions.
        if let Some(rep) = &probe_report {
            let (_, binding_step) =
                sync_model_endpoint_bindings(&ctx.admin, &provider_id, &current_endpoints, rep)
                    .await?;
            steps.push(binding_step);
        } else {
            steps.push(StepReport::skipped(
                "sync_endpoint_bindings",
                "no upstream probe report available",
            ));
        }

        // Step 8: Invalidate routing cache (G2).
        let s8_start = Instant::now();
        let cache_resp = ctx.admin.invalidate_routing_cache().await?;
        steps.push(
            StepReport::ok(
                "invalidate_routing_cache",
                Some("routing cache invalidated".to_string()),
                Some(cache_resp),
            )
            .with_elapsed_ms(s8_start.elapsed().as_millis() as u64),
        );

        // Step 9: Direct test-model verification.
        let mut verify_evidence = Vec::new();
        if parsed.verify {
            let targets =
                select_verification_targets(probe_report.as_ref(), parsed.models.as_deref());
            if targets.is_empty() {
                steps.push(StepReport::skipped(
                    "verify_direct_model",
                    "no testable model identified for direct verification",
                ));
            } else {
                let s9_start = Instant::now();
                verify_evidence =
                    run_direct_model_verification(&ctx.admin, &provider_id, &targets).await;
                let passed = verify_evidence.iter().filter(|e| e.verified).count();
                steps.push(
                    StepReport::ok(
                        "verify_direct_model",
                        Some(format!(
                            "{passed}/{} direct verification check(s) passed",
                            verify_evidence.len()
                        )),
                        Some(json!({ "passed": passed, "total": verify_evidence.len() })),
                    )
                    .with_elapsed_ms(s9_start.elapsed().as_millis() as u64),
                );
            }
        } else {
            steps.push(StepReport::skipped("verify_direct_model", "verify=false"));
        }

        let payload = redact_json_secrets(&json!({
            "provider_id": provider_id,
            "provider_name": provider_name,
            "provider_type": provider_type,
            "is_fixed_template": is_fixed_template,
            "official_vendor_profile": official_profile,
            "auto_pool_enabled": auto_pool_enabled,
            "keys_summary": {
                "total": input_keys.len(),
                "created": created_count,
                "reconciled_after_500": reconciled_after_500_count,
                "dup_skipped": dup_skipped_count,
                "failed": failed_count,
            },
            "probe_report": probe_report,
            "steps": steps,
            "verify_evidence": verify_evidence,
            "warnings": warnings,
        }));

        let summary = format!(
            "Onboarded provider '{provider_name}' (id={provider_id}, type={provider_type}): created {created_count}/{} keys, auto_pool_enabled={auto_pool_enabled}",
            input_keys.len()
        );
        Ok(ToolOutput::ok_with_summary(summary, payload))
    }
}

#[derive(Debug, Clone)]
struct DesiredEndpointSpec {
    api_format: String,
    base_url: String,
    header_rules: Vec<RecommendedHeaderRule>,
}

fn compute_desired_endpoints(
    probe_report: Option<&UpstreamMatrixReport>,
    official_profile: Option<&crate::probe::vendors::OfficialVendorProfile>,
    base_url: Option<&str>,
    explicit_formats: Option<&[String]>,
) -> Vec<DesiredEndpointSpec> {
    let mut out: Vec<DesiredEndpointSpec> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(report) = probe_report {
        for rec in &report.recommended_endpoints {
            if is_forbidden_auto_format(&rec.api_format) || !seen.insert(rec.api_format.clone()) {
                continue;
            }
            out.push(DesiredEndpointSpec {
                api_format: rec.api_format.clone(),
                base_url: rec.base_url.clone(),
                header_rules: rec.header_rules.clone(),
            });
        }
    }

    if out.is_empty() {
        if let Some(profile) = official_profile {
            for ep in &profile.endpoints {
                if is_forbidden_auto_format(&ep.api_format) || !seen.insert(ep.api_format.clone()) {
                    continue;
                }
                out.push(DesiredEndpointSpec {
                    api_format: ep.api_format.clone(),
                    base_url: ep.base_url.clone(),
                    header_rules: Vec::new(),
                });
            }
        }
    }

    if out.is_empty() {
        if let Some(raw_base) = base_url.map(str::trim).filter(|s| !s.is_empty()) {
            let formats: Vec<String> = explicit_formats
                .filter(|f| !f.is_empty())
                .map(|f| f.to_vec())
                .unwrap_or_else(|| vec![FMT_OPENAI_CHAT.to_string()]);
            for fmt in formats {
                let norm = fmt.trim().to_string();
                if norm.is_empty() || is_forbidden_auto_format(&norm) || !seen.insert(norm.clone())
                {
                    continue;
                }
                out.push(DesiredEndpointSpec {
                    base_url: derive_default_base_url_for_format(raw_base, &norm),
                    api_format: norm,
                    header_rules: Vec::new(),
                });
            }
        }
    }

    out
}

// ============================================================================
// Tool 3: upsert_provider_keys
// ============================================================================

pub struct UpsertProviderKeysTool;

#[derive(Debug, Deserialize)]
struct UpsertProviderKeysArgs {
    provider_id: String,
    #[serde(default)]
    keys: Option<Vec<KeySpecInput>>,
    #[serde(default)]
    keys_text: Option<String>,
    #[serde(default)]
    default_api_formats: Option<Vec<String>>,
    #[serde(default)]
    default_auth_type: Option<String>,
    #[serde(default)]
    create_missing_endpoints: bool,
    #[serde(default)]
    base_url_by_format: Option<BTreeMap<String, String>>,
    #[serde(default)]
    concurrency: Option<usize>,
    #[serde(default)]
    verify: bool,
    #[serde(default)]
    verify_model: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[async_trait]
impl McpTool for UpsertProviderKeysTool {
    fn name(&self) -> &'static str {
        "upsert_provider_keys"
    }

    fn description(&self) -> &'static str {
        "Idempotently add or Read-Modify-Write update provider keys with plaintext deduplication, bounded concurrency, mismatch-format subset filtering, auto-pool (>3 active keys), and cache invalidation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["provider_id"],
            "properties": {
                "provider_id": { "type": "string" },
                "keys": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["api_key"],
                        "properties": {
                            "name": { "type": "string" },
                            "api_key": { "type": "string" },
                            "api_formats": { "type": "array", "items": { "type": "string" } },
                            "auth_type": { "type": "string" },
                            "auth_type_by_format": { "type": "object" },
                            "allow_auth_channel_mismatch_formats": { "type": "array", "items": { "type": "string" } },
                            "allowed_models": { "type": "array", "items": { "type": "string" } },
                            "model_include_patterns": { "type": "array", "items": { "type": "string" } },
                            "model_exclude_patterns": { "type": "array", "items": { "type": "string" } },
                            "auto_fetch_models": { "type": "boolean" },
                            "note": { "type": "string" },
                            "is_active": { "type": "boolean" }
                        }
                    }
                },
                "keys_text": { "type": "string", "description": "Newline-separated `name----api_key` or raw key lines." },
                "default_api_formats": { "type": "array", "items": { "type": "string" } },
                "default_auth_type": { "type": "string" },
                "create_missing_endpoints": { "type": "boolean", "default": false },
                "base_url_by_format": { "type": "object", "additionalProperties": { "type": "string" } },
                "concurrency": { "type": "integer", "minimum": 1, "maximum": 16, "default": 6 },
                "verify": { "type": "boolean", "default": false },
                "verify_model": { "type": "string" },
                "dry_run": { "type": "boolean", "default": false }
            }
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let parsed: UpsertProviderKeysArgs = serde_json::from_value(args).map_err(|err| {
            McpError::InvalidParams(format!("invalid upsert_provider_keys args: {err}"))
        })?;

        let provider_id = parsed.provider_id.trim().to_string();
        if provider_id.is_empty() {
            return Err(McpError::InvalidParams(
                "provider_id must not be empty".into(),
            ));
        }

        let incoming_keys = parse_key_inputs(parsed.keys, parsed.keys_text.as_deref());
        if incoming_keys.is_empty() {
            return Err(McpError::InvalidParams(
                "at least one key via `keys` or `keys_text` is required".into(),
            ));
        }

        for key in &incoming_keys {
            if key
                .auth_type
                .as_deref()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("oauth"))
            {
                return Err(McpError::InvalidParams(
                    "auth_type=oauth cannot be upserted via upsert_provider_keys; use OAuth import tools".into(),
                ));
            }
        }

        let summary = ctx.admin.get_provider_summary(&provider_id).await?;
        let provider_type = extract_str_field(extract_provider_obj(&summary), &["provider_type"])
            .unwrap_or("custom")
            .to_string();
        let is_fixed_template = is_fixed_template_provider_type(&provider_type);

        let mut endpoints = ctx.admin.list_provider_endpoints(&provider_id).await?;
        let existing_keys = ctx.admin.list_provider_keys(&provider_id).await?;
        let existing_key_ids: Arc<HashSet<String>> = Arc::new(
            existing_keys
                .iter()
                .filter_map(|k| extract_str_field(k, &["id", "key_id"]).map(str::to_string))
                .collect(),
        );
        let (_, existing_by_hash) = reveal_existing_provider_keys(&ctx.admin, &existing_keys).await;

        let mut existing_ep_formats: BTreeSet<String> = endpoints
            .iter()
            .filter_map(|e| extract_str_field(e, &["api_format"]).map(str::to_string))
            .collect();

        // Collect all formats requested by incoming keys.
        let mut requested_formats: BTreeSet<String> = BTreeSet::new();
        if let Some(def_fmts) = &parsed.default_api_formats {
            for f in def_fmts {
                let t = f.trim();
                if !t.is_empty() && !is_forbidden_auto_format(t) {
                    requested_formats.insert(t.to_string());
                }
            }
        }
        for key in &incoming_keys {
            if let Some(fmts) = &key.api_formats {
                for f in fmts {
                    let t = f.trim();
                    if !t.is_empty() && !is_forbidden_auto_format(t) {
                        requested_formats.insert(t.to_string());
                    }
                }
            }
        }

        let missing_formats: Vec<String> = if parsed.create_missing_endpoints && !is_fixed_template
        {
            requested_formats
                .iter()
                .filter(|f| !existing_ep_formats.contains(*f))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let fallback_base_url = pick_primary_base_url(&endpoints);

        // Classify incoming keys (also deduplicating duplicates within the same batch).
        enum KeyOp {
            Create(Box<KeySpecInput>, String),
            Update(String, Value, String),
            DupSkip,
        }

        let mut planned_ops: Vec<KeyOp> = Vec::with_capacity(incoming_keys.len());
        let mut seen_in_batch: HashSet<String> = HashSet::new();
        let default_formats_vec: Vec<String> = parsed
            .default_api_formats
            .clone()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                existing_ep_formats
                    .iter()
                    .filter(|f| !is_forbidden_auto_format(f))
                    .cloned()
                    .collect()
            });

        for spec in &incoming_keys {
            let hash = sha256_prefix12(&spec.api_key);
            if !seen_in_batch.insert(hash.clone()) {
                planned_ops.push(KeyOp::DupSkip);
                continue;
            }
            if let Some(existing) = existing_by_hash.get(&hash) {
                if key_patch_has_effective_changes(&existing.key_obj, spec) {
                    let merged =
                        build_read_modify_write_key_payload(&existing.key_obj, None, Some(spec));
                    planned_ops.push(KeyOp::Update(existing.id.clone(), merged, hash));
                } else {
                    planned_ops.push(KeyOp::DupSkip);
                }
            } else {
                planned_ops.push(KeyOp::Create(Box::new(spec.clone()), hash));
            }
        }

        if parsed.dry_run {
            let mut actions = Vec::new();
            for fmt in &missing_formats {
                let ep_url = parsed
                    .base_url_by_format
                    .as_ref()
                    .and_then(|m| m.get(fmt).cloned())
                    .or_else(|| {
                        fallback_base_url
                            .as_deref()
                            .map(|b| derive_default_base_url_for_format(b, fmt))
                    })
                    .unwrap_or_default();
                actions.push(PlannedAction {
                    action: "create_missing_endpoint".to_string(),
                    target: format!("{fmt}:{ep_url}"),
                    method: Some("POST".to_string()),
                    path: Some(format!(
                        "/api/admin/endpoints/providers/{provider_id}/endpoints"
                    )),
                    details: Some(json!({ "api_format": fmt, "base_url": ep_url })),
                    reversible: true,
                });
            }
            let (mut plan_create, mut plan_update, mut plan_skip) = (0usize, 0usize, 0usize);
            for op in &planned_ops {
                match op {
                    KeyOp::Create(spec, hash) => {
                        plan_create += 1;
                        actions.push(PlannedAction {
                            action: "create_key".to_string(),
                            target: spec.name.clone().unwrap_or_else(|| "unnamed".to_string()),
                            method: Some("POST".to_string()),
                            path: Some(format!(
                                "/api/admin/endpoints/providers/{provider_id}/keys"
                            )),
                            details: Some(json!({
                                "masked_key": mask_secret(&spec.api_key),
                                "sha256_prefix12": hash,
                            })),
                            reversible: true,
                        });
                    }
                    KeyOp::Update(kid, _, hash) => {
                        plan_update += 1;
                        actions.push(PlannedAction {
                            action: "update_key".to_string(),
                            target: kid.clone(),
                            method: Some("PUT".to_string()),
                            path: Some(format!("/api/admin/endpoints/keys/{kid}")),
                            details: Some(json!({ "sha256_prefix12": hash })),
                            reversible: true,
                        });
                    }
                    KeyOp::DupSkip => plan_skip += 1,
                }
            }
            let plan = DryRunPlan::new(
                format!(
                    "Dry-run upsert_provider_keys for '{provider_id}': create={plan_create}, update={plan_update}, dup_skipped={plan_skip}"
                ),
                actions,
            );
            return Ok(ToolOutput::ok_with_summary(
                plan.summary.clone(),
                serde_json::to_value(&plan)?,
            ));
        }

        let mut steps = Vec::new();
        let mut warnings = Vec::new();

        // Create missing endpoints first if requested.
        if !missing_formats.is_empty() {
            let ep_start = Instant::now();
            let mut created_eps = Vec::new();
            for fmt in &missing_formats {
                let ep_url = parsed
                    .base_url_by_format
                    .as_ref()
                    .and_then(|m| m.get(fmt).cloned())
                    .or_else(|| {
                        fallback_base_url
                            .as_deref()
                            .map(|b| derive_default_base_url_for_format(b, fmt))
                    })
                    .ok_or_else(|| {
                        McpError::InvalidParams(format!(
                            "cannot create missing endpoint for '{fmt}': no base_url_by_format or existing endpoint base_url"
                        ))
                    })?;
                let created = ctx
                    .admin
                    .create_provider_endpoint(
                        &provider_id,
                        json!({
                            "provider_id": provider_id,
                            "api_format": fmt,
                            "base_url": ep_url,
                        }),
                    )
                    .await?;
                existing_ep_formats.insert(fmt.clone());
                endpoints.push(created);
                created_eps.push(fmt.clone());
            }
            steps.push(
                StepReport::ok(
                    "create_missing_endpoints",
                    Some(format!("created {} missing endpoint(s)", created_eps.len())),
                    Some(json!({ "created_formats": created_eps })),
                )
                .with_elapsed_ms(ep_start.elapsed().as_millis() as u64),
            );
        }

        // Execute key creates & updates under bounded concurrency (default 6).
        let upsert_start = Instant::now();
        let concurrency = parsed
            .concurrency
            .unwrap_or(DEFAULT_UPSERT_CONCURRENCY)
            .clamp(1, 16);
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let default_auth_type = parsed
            .default_auth_type
            .unwrap_or_else(|| "bearer".to_string());

        enum OpResult {
            Created,
            CreatedReconciledAfter500(String),
            Updated,
            DupSkipped,
            Failed(Value),
        }

        let op_futs = planned_ops.into_iter().map(|op| {
            let sem = semaphore.clone();
            let admin = ctx.admin.clone();
            let pid = provider_id.clone();
            let def_formats = default_formats_vec.clone();
            let def_auth = default_auth_type.clone();
            let pre_ids = existing_key_ids.clone();

            async move {
                let _permit = sem.acquire().await.expect("upsert semaphore open");
                match op {
                    KeyOp::DupSkip => OpResult::DupSkipped,
                    KeyOp::Update(kid, body, hash) => match admin.update_key(&kid, body).await {
                        Ok(_) => OpResult::Updated,
                        Err(err) => OpResult::Failed(json!({
                            "key_id": kid,
                            "sha256_prefix12": hash,
                            "error": err.to_string(),
                        })),
                    },
                    KeyOp::Create(spec, hash) => {
                        let mut fmts = spec
                            .api_formats
                            .clone()
                            .filter(|v| !v.is_empty())
                            .unwrap_or_else(|| def_formats.clone());
                        fmts.retain(|f| !is_forbidden_auto_format(f));
                        let key_name = spec.name.clone().unwrap_or_else(|| "key".to_string());
                        let auto_fetch = spec.auto_fetch_models.unwrap_or(false);
                        let mut body = json!({
                            "name": key_name,
                            "api_key": spec.api_key,
                            "auth_type": spec.auth_type.clone().unwrap_or(def_auth),
                            "auto_fetch_models": auto_fetch,
                        });
                        if !fmts.is_empty() {
                            body["api_formats"] = json!(fmts);
                        }
                        if let Some(atf) = spec.auth_type_by_format {
                            body["auth_type_by_format"] = atf;
                        }
                        if let Some(allowed) = spec.allowed_models {
                            body["allowed_models"] = json!(allowed);
                        }
                        if let Some(inc) = spec.model_include_patterns {
                            body["model_include_patterns"] = json!(inc);
                        }
                        if let Some(exc) = spec.model_exclude_patterns {
                            body["model_exclude_patterns"] = json!(exc);
                        }
                        if let Some(note) = spec.note {
                            body["note"] = json!(note);
                        }
                        if let Some(filtered) =
                            filter_mismatch_formats(spec.allow_auth_channel_mismatch_formats, &fmts)
                        {
                            body["allow_auth_channel_mismatch_formats"] = json!(filtered);
                        }

                        match create_key_with_reconcile(
                            &admin, &pid, body, &hash, &key_name, auto_fetch, &pre_ids,
                        )
                        .await
                        {
                            CreateKeyOutcome::Created { .. } => OpResult::Created,
                            CreateKeyOutcome::CreatedReconciledAfter500 { .. } => {
                                OpResult::CreatedReconciledAfter500(key_name)
                            }
                            CreateKeyOutcome::DuplicateSkipped => OpResult::DupSkipped,
                            CreateKeyOutcome::Failed(reason) => OpResult::Failed(json!({
                                "name": key_name,
                                "masked_key": mask_secret(&spec.api_key),
                                "sha256_prefix12": hash,
                                "error": reason,
                            })),
                        }
                    }
                }
            }
        });

        let mut created = 0usize;
        let mut updated = 0usize;
        let mut dup_skipped = 0usize;
        let mut failed = 0usize;
        let mut reconciled_after_500 = 0usize;
        let mut failures = Vec::new();

        for res in join_all(op_futs).await {
            match res {
                OpResult::Created => created += 1,
                OpResult::CreatedReconciledAfter500(name) => {
                    created += 1;
                    reconciled_after_500 += 1;
                    warnings.push(format!(
                        "key '{name}' returned HTTP 500 with auto_fetch_models=true and was confirmed persisted on read-back"
                    ));
                }
                OpResult::Updated => updated += 1,
                OpResult::DupSkipped => dup_skipped += 1,
                OpResult::Failed(err) => {
                    failed += 1;
                    failures.push(err);
                }
            }
        }

        let total = incoming_keys.len();
        steps.push(
            StepReport::ok(
                "upsert_keys",
                Some(format!(
                    "total={total}, created={created}, updated={updated}, dup_skipped={dup_skipped}, failed={failed}"
                )),
                Some(json!({
                    "total": total,
                    "created": created,
                    "updated": updated,
                    "dup_skipped": dup_skipped,
                    "failed": failed,
                    "reconciled_after_500": reconciled_after_500,
                    "failures": failures,
                })),
            )
            .with_elapsed_ms(upsert_start.elapsed().as_millis() as u64),
        );

        // Auto-pool check (>3 active keys).
        let (auto_pool_enabled, pool_step) =
            ensure_auto_pool_if_needed(&ctx.admin, &provider_id).await?;
        steps.push(pool_step);

        // Invalidate routing cache (G2).
        let cache_start = Instant::now();
        let cache_resp = ctx.admin.invalidate_routing_cache().await?;
        steps.push(
            StepReport::ok(
                "invalidate_routing_cache",
                Some("routing cache invalidated".to_string()),
                Some(cache_resp),
            )
            .with_elapsed_ms(cache_start.elapsed().as_millis() as u64),
        );

        // Optional verification.
        let mut verify_evidence = Vec::new();
        if parsed.verify {
            let model = if let Some(m) = parsed
                .verify_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(m.to_string())
            } else {
                ctx.admin
                    .list_provider_models(&provider_id)
                    .await
                    .ok()
                    .and_then(|models| {
                        models.into_iter().find_map(|m| {
                            extract_str_field(&m, &["provider_model_name", "model_name", "name"])
                                .map(str::to_string)
                        })
                    })
            };

            if let Some(m) = model {
                verify_evidence =
                    run_direct_model_verification(&ctx.admin, &provider_id, &[(m, None)]).await;
            }
        }

        let data = redact_json_secrets(&json!({
            "provider_id": provider_id,
            "total": total,
            "created": created,
            "updated": updated,
            "dup_skipped": dup_skipped,
            "failed": failed,
            "reconciled_after_500": reconciled_after_500,
            "auto_pool_enabled": auto_pool_enabled,
            "steps": steps,
            "verify_evidence": verify_evidence,
            "warnings": warnings,
        }));
        let summary_text = format!(
            "Upserted keys for provider '{provider_id}': created={created}, updated={updated}, dup_skipped={dup_skipped}, failed={failed} (total={total})"
        );
        Ok(ToolOutput::ok_with_summary(summary_text, data))
    }
}

fn key_patch_has_effective_changes(existing: &Value, spec: &KeySpecInput) -> bool {
    if let Some(fmts) = &spec.api_formats {
        let cur: HashSet<String> = extract_string_vec(existing, "api_formats")
            .into_iter()
            .collect();
        if fmts
            .iter()
            .any(|f| !is_forbidden_auto_format(f) && !cur.contains(f.trim()))
        {
            return true;
        }
    }
    if spec.auth_type.is_some()
        || spec.auth_type_by_format.is_some()
        || spec.allow_auth_channel_mismatch_formats.is_some()
        || spec.allowed_models.is_some()
        || spec.model_include_patterns.is_some()
        || spec.model_exclude_patterns.is_some()
        || spec.auto_fetch_models.is_some()
        || spec.note.is_some()
        || spec.is_active.is_some()
        || spec.internal_priority.is_some()
        || spec.rpm_limit.is_some()
        || spec.concurrent_limit.is_some()
    {
        return true;
    }
    false
}

// ============================================================================
// Tool 4: repair_provider_endpoints
// ============================================================================

pub struct RepairProviderEndpointsTool;

#[derive(Debug, Deserialize)]
struct RepairProviderEndpointsArgs {
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    provider_ids: Option<Vec<String>>,
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    probe_formats: Option<Vec<String>>,
    #[serde(default = "default_true")]
    dry_run: bool,
    #[serde(default = "default_true")]
    verify: bool,
    #[serde(default)]
    fast_timeout_secs: Option<f64>,
    #[serde(default)]
    slow_timeout_secs: Option<f64>,
    #[serde(default)]
    proxy_url: Option<String>,
}

#[async_trait]
impl McpTool for RepairProviderEndpointsTool {
    fn name(&self) -> &'static str {
        "repair_provider_endpoints"
    }

    fn description(&self) -> &'static str {
        "Audit and repair provider endpoints (missing protocols, wrong base_url suffixes, missing UA header_rules), propagate new api_formats to active keys, write exact model endpoint_bindings, invalidate routing cache, and verify per format. Defaults to dry_run=true."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "provider_id": { "type": "string" },
                "provider_ids": { "type": "array", "items": { "type": "string" } },
                "models": { "type": "array", "items": { "type": "string" } },
                "probe_formats": { "type": "array", "items": { "type": "string" } },
                "dry_run": { "type": "boolean", "default": true },
                "verify": { "type": "boolean", "default": true },
                "fast_timeout_secs": { "type": "number" },
                "slow_timeout_secs": { "type": "number" },
                "proxy_url": { "type": "string" }
            }
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let parsed: RepairProviderEndpointsArgs = serde_json::from_value(args).map_err(|err| {
            McpError::InvalidParams(format!("invalid repair_provider_endpoints args: {err}"))
        })?;

        let mut target_ids: Vec<String> = Vec::new();
        if let Some(pid) = parsed
            .provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            target_ids.push(pid.to_string());
        }
        if let Some(pids) = parsed.provider_ids {
            for pid in pids {
                let t = pid.trim();
                if !t.is_empty() && !target_ids.iter().any(|x| x == t) {
                    target_ids.push(t.to_string());
                }
            }
        }
        if target_ids.is_empty() {
            return Err(McpError::InvalidParams(
                "provider_id or provider_ids must be provided".into(),
            ));
        }

        let mut provider_reports = Vec::new();
        let mut all_planned_actions = Vec::new();
        let mut all_warnings = Vec::new();

        for pid in &target_ids {
            let summary = ctx.admin.get_provider_summary(pid).await?;
            let provider_obj = extract_provider_obj(&summary);
            let provider_name = extract_str_field(provider_obj, &["name"])
                .unwrap_or(pid.as_str())
                .to_string();
            let provider_type = extract_str_field(provider_obj, &["provider_type"])
                .unwrap_or("custom")
                .to_string();

            if is_fixed_template_provider_type(&provider_type) {
                provider_reports.push(json!({
                    "provider_id": pid,
                    "provider_name": provider_name,
                    "provider_type": provider_type,
                    "skipped": true,
                    "reason": "fixed-template provider endpoints are backend-managed",
                }));
                continue;
            }

            let mut endpoints = ctx.admin.list_provider_endpoints(pid).await?;
            let keys = ctx.admin.list_provider_keys(pid).await?;
            let active_probe_keys = reveal_active_probe_keys(&ctx.admin, &keys).await;

            let Some(primary_base_url) = pick_primary_base_url(&endpoints) else {
                provider_reports.push(json!({
                    "provider_id": pid,
                    "provider_name": provider_name,
                    "skipped": true,
                    "reason": "provider has no endpoints to derive base_url",
                }));
                continue;
            };

            if active_probe_keys.is_empty() {
                provider_reports.push(json!({
                    "provider_id": pid,
                    "provider_name": provider_name,
                    "skipped": true,
                    "reason": "provider has no active API keys for probing",
                }));
                continue;
            }

            let mut opts = MatrixProbeOptions::new(primary_base_url, active_probe_keys);
            opts.models = parsed.models.clone();
            opts.probe_formats = parsed.probe_formats.clone();
            opts.proxy_url = parsed
                .proxy_url
                .clone()
                .or_else(|| ctx.default_upstream_proxy.clone());
            if let Some(fast) = parsed.fast_timeout_secs.filter(|v| *v > 0.0) {
                opts.fast_timeout = Duration::from_secs_f64(fast);
            }
            if let Some(slow) = parsed.slow_timeout_secs.filter(|v| *v > 0.0) {
                opts.slow_timeout = Duration::from_secs_f64(slow);
            }
            if opts.fast_timeout == DEFAULT_FAST_PROBE_TIMEOUT && parsed.fast_timeout_secs.is_none()
            {
                opts.fast_timeout = DEFAULT_FAST_PROBE_TIMEOUT;
            }
            if opts.slow_timeout == DEFAULT_SLOW_PROBE_TIMEOUT && parsed.slow_timeout_secs.is_none()
            {
                opts.slow_timeout = DEFAULT_SLOW_PROBE_TIMEOUT;
            }

            let probe_report = probe_site_and_matrix(opts).await?;
            all_warnings.extend(probe_report.warnings.clone());

            // Compute endpoint diff plan.
            let mut endpoints_by_format: HashMap<String, Value> = HashMap::new();
            for ep in &endpoints {
                if let Some(fmt) = extract_str_field(ep, &["api_format"]) {
                    endpoints_by_format.insert(fmt.to_string(), ep.clone());
                }
            }

            let mut to_create_endpoints = Vec::new();
            let mut to_update_endpoints: Vec<(String, String, Value)> = Vec::new();

            for rec in &probe_report.recommended_endpoints {
                if is_forbidden_auto_format(&rec.api_format) {
                    continue;
                }
                if let Some(existing_ep) = endpoints_by_format.get(&rec.api_format) {
                    let Some(eid) = extract_str_field(existing_ep, &["id", "endpoint_id"]) else {
                        continue;
                    };
                    let current_url = extract_str_field(existing_ep, &["base_url"])
                        .unwrap_or_default()
                        .trim_end_matches('/');
                    let desired_url = rec.base_url.trim_end_matches('/');
                    let url_changed = current_url != desired_url;

                    let (merged_rules, rules_changed) = if rec.header_rules.is_empty() {
                        (Value::Null, false)
                    } else {
                        merge_endpoint_header_rules(
                            existing_ep.get("header_rules"),
                            &rec.header_rules,
                        )
                    };

                    if url_changed || rules_changed {
                        let mut patch = Map::new();
                        if url_changed {
                            patch.insert("base_url".to_string(), json!(desired_url));
                        }
                        if rules_changed {
                            patch.insert("header_rules".to_string(), merged_rules);
                        }
                        to_update_endpoints.push((
                            eid.to_string(),
                            rec.api_format.clone(),
                            Value::Object(patch),
                        ));
                    }
                } else {
                    to_create_endpoints.push(rec.clone());
                }
            }

            let working_formats: Vec<String> = probe_report
                .recommended_endpoints
                .iter()
                .map(|r| r.api_format.clone())
                .filter(|f| !is_forbidden_auto_format(f))
                .collect();

            // Compute active keys needing new api_formats merged in.
            let mut keys_to_update: Vec<(String, Value)> = Vec::new();
            for key_obj in &keys {
                if !key_is_active(key_obj) {
                    continue;
                }
                let Some(kid) = extract_str_field(key_obj, &["id", "key_id"]) else {
                    continue;
                };
                let mut cur_formats = extract_string_vec(key_obj, "api_formats");
                let mut added = false;
                for fmt in &working_formats {
                    if !cur_formats.iter().any(|f| f == fmt) {
                        cur_formats.push(fmt.clone());
                        added = true;
                    }
                }
                if added {
                    let rmw_body =
                        build_read_modify_write_key_payload(key_obj, Some(cur_formats), None);
                    keys_to_update.push((kid.to_string(), rmw_body));
                }
            }

            if parsed.dry_run {
                for ep in &to_create_endpoints {
                    all_planned_actions.push(PlannedAction {
                        action: "create_endpoint".to_string(),
                        target: format!("{pid}:{}", ep.api_format),
                        method: Some("POST".to_string()),
                        path: Some(format!("/api/admin/endpoints/providers/{pid}/endpoints")),
                        details: Some(json!({
                            "api_format": ep.api_format,
                            "base_url": ep.base_url,
                            "header_rules": ep.header_rules,
                        })),
                        reversible: true,
                    });
                }
                for (eid, fmt, patch) in &to_update_endpoints {
                    all_planned_actions.push(PlannedAction {
                        action: "update_endpoint".to_string(),
                        target: format!("{pid}:{fmt} ({eid})"),
                        method: Some("PUT".to_string()),
                        path: Some(format!("/api/admin/endpoints/{eid}")),
                        details: Some(patch.clone()),
                        reversible: true,
                    });
                }
                for (kid, body) in &keys_to_update {
                    all_planned_actions.push(PlannedAction {
                        action: "merge_key_api_formats".to_string(),
                        target: format!("{pid}:{kid}"),
                        method: Some("PUT".to_string()),
                        path: Some(format!("/api/admin/endpoints/keys/{kid}")),
                        details: Some(json!({ "api_formats": body.get("api_formats") })),
                        reversible: true,
                    });
                }
                if !probe_report.format_restricted_models.is_empty() {
                    all_planned_actions.push(PlannedAction {
                        action: "sync_endpoint_bindings".to_string(),
                        target: pid.clone(),
                        method: Some("PATCH".to_string()),
                        path: Some(format!("/api/admin/providers/{pid}/models/{{model_id}}")),
                        details: Some(json!({
                            "format_restricted_models": probe_report.format_restricted_models
                        })),
                        reversible: true,
                    });
                }
                provider_reports.push(json!({
                    "provider_id": pid,
                    "provider_name": provider_name,
                    "endpoints_to_create": to_create_endpoints.len(),
                    "endpoints_to_update": to_update_endpoints.len(),
                    "keys_to_update": keys_to_update.len(),
                    "format_restricted_models": probe_report.format_restricted_models,
                    "probe_report": probe_report,
                }));
                continue;
            }

            // Execute 4-step repair closure for this provider.
            let mut steps = Vec::new();

            // Step 1: Create missing / update misconfigured endpoints.
            let s1_start = Instant::now();
            for ep in &to_create_endpoints {
                let mut body = json!({
                    "provider_id": pid,
                    "api_format": ep.api_format,
                    "base_url": ep.base_url,
                });
                if !ep.header_rules.is_empty() {
                    body["header_rules"] = header_rules_to_json(&ep.header_rules);
                }
                let created = ctx.admin.create_provider_endpoint(pid, body).await?;
                endpoints.push(created);
            }
            for (eid, _, patch) in &to_update_endpoints {
                let updated = ctx.admin.update_endpoint(eid, patch.clone()).await?;
                if let Some(slot) = endpoints
                    .iter_mut()
                    .find(|e| extract_str_field(e, &["id", "endpoint_id"]) == Some(eid.as_str()))
                {
                    *slot = updated;
                }
            }
            steps.push(
                StepReport::ok(
                    "repair_endpoints",
                    Some(format!(
                        "created {} endpoint(s), updated {} endpoint(s)",
                        to_create_endpoints.len(),
                        to_update_endpoints.len()
                    )),
                    Some(json!({
                        "created": to_create_endpoints.iter().map(|e| &e.api_format).collect::<Vec<_>>(),
                        "updated": to_update_endpoints.iter().map(|(_, f, _)| f).collect::<Vec<_>>(),
                    })),
                )
                .with_elapsed_ms(s1_start.elapsed().as_millis() as u64),
            );

            // Step 2: Merge new api_formats into all active keys of the provider.
            let s2_start = Instant::now();
            for (kid, body) in &keys_to_update {
                ctx.admin.update_key(kid, body.clone()).await?;
            }
            steps.push(
                StepReport::ok(
                    "sync_key_api_formats",
                    Some(format!(
                        "updated api_formats on {} active key(s)",
                        keys_to_update.len()
                    )),
                    Some(json!({ "updated_key_count": keys_to_update.len() })),
                )
                .with_elapsed_ms(s2_start.elapsed().as_millis() as u64),
            );

            // Step 3: Write exact endpoint_bindings on matching provider models.
            let (bound_models_count, binding_step) =
                sync_model_endpoint_bindings(&ctx.admin, pid, &endpoints, &probe_report).await?;
            steps.push(binding_step);

            // Step 4: Invalidate routing cache (G2) and verify per format.
            let s4_start = Instant::now();
            let cache_resp = ctx.admin.invalidate_routing_cache().await?;
            steps.push(
                StepReport::ok(
                    "invalidate_routing_cache",
                    Some("routing cache invalidated".to_string()),
                    Some(cache_resp),
                )
                .with_elapsed_ms(s4_start.elapsed().as_millis() as u64),
            );

            let verify_evidence = if parsed.verify {
                let targets = select_verification_targets(Some(&probe_report), None);
                run_direct_model_verification(&ctx.admin, pid, &targets).await
            } else {
                Vec::new()
            };

            provider_reports.push(json!({
                "provider_id": pid,
                "provider_name": provider_name,
                "endpoints_created": to_create_endpoints.len(),
                "endpoints_updated": to_update_endpoints.len(),
                "keys_updated": keys_to_update.len(),
                "models_bindings_updated": bound_models_count,
                "steps": steps,
                "verify_evidence": verify_evidence,
                "probe_report": probe_report,
            }));
        }

        if parsed.dry_run {
            let plan = DryRunPlan::new(
                format!(
                    "Dry-run repair_provider_endpoints across {} provider(s): {} planned action(s)",
                    target_ids.len(),
                    all_planned_actions.len()
                ),
                all_planned_actions,
            )
            .with_warnings(all_warnings);
            let data = redact_json_secrets(&json!({
                "plan": plan,
                "providers": provider_reports,
            }));
            return Ok(ToolOutput::ok_with_summary(plan.summary.clone(), data));
        }

        let data = redact_json_secrets(&json!({
            "dry_run": false,
            "providers": provider_reports,
            "warnings": all_warnings,
        }));
        let summary = format!("Repaired endpoints across {} provider(s)", target_ids.len());
        Ok(ToolOutput::ok_with_summary(summary, data))
    }
}

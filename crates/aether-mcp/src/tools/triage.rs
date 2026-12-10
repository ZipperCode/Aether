use crate::domain::dedupe::{
    evaluate_provider_merge_group, verify_key_conservation, ProviderEndpointSnapshot,
    ProviderMergeCandidate,
};
use crate::domain::triage::{
    classify_official_balance, classify_probe_outcome, format_canonical_disable_note,
    format_canonical_reenable_note, write_private_key_archive, ArchiveSummary, KeyHealthVerdict,
    ProbeClassification,
};
use crate::error::McpError;
use crate::probe::{ProbeClient, ProbeConfig};
use crate::redact::{mask_secret, redact_json_secrets, sha256_prefix12};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{StepReport, ToolOutput};
use async_trait::async_trait;
use chrono::Utc;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

const PATH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Debug, Clone)]
struct DirectProbeResult {
    probe_source: String,
    status_code: Option<u16>,
    classification: ProbeClassification,
    tested_model: Option<String>,
    tested_format: Option<String>,
    aether_test_model_checked: bool,
}

pub struct TriageQuotaAndHealthTool;

#[async_trait]
impl McpTool for TriageQuotaAndHealthTool {
    fn name(&self) -> &'static str {
        "triage_quota_and_health"
    }

    fn description(&self) -> &'static str {
        "Probe unhealthy or targeted provider keys using official balance APIs, strict direct probes, and Aether test-model verification; classify verdicts and optionally archive+delete balance-exhausted/dead keys, disable subscription-window keys, or prune mismatched models."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "provider_id": {
                    "type": "string",
                    "description": "Single provider ID to triage."
                },
                "provider_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Multiple provider IDs to triage."
                },
                "key_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional key ID filter within scanned providers."
                },
                "min_failures": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Global scan threshold for consecutive_failures (default: 3)."
                },
                "max_health_score": {
                    "type": "number",
                    "description": "Global scan threshold for health_score < max_health_score (default: 0.5)."
                },
                "include_healthy_when_scoped": {
                    "type": "boolean",
                    "description": "When provider_id/provider_ids/key_ids are specified, probe all active keys in scope (default: true)."
                },
                "test_model": {
                    "type": "string",
                    "description": "Optional model ID override for lightweight inference probes."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to true: report classifications and planned archive/mutations without modifying Aether state."
                },
                "allow_delete": {
                    "type": "boolean",
                    "description": "Must be true (with dry_run=false) to archive and batch-delete QuotaBalanceExhausted / DeadAuth keys."
                },
                "delete_empty_providers": {
                    "type": "boolean",
                    "description": "When true with dry_run=false and allow_delete=true, asynchronously delete providers left with 0 keys."
                },
                "prune_mismatched_models": {
                    "type": "boolean",
                    "description": "When true with dry_run=false, prune failed model from ModelMismatch keys' allowed_models."
                },
                "clear_cooldown_for_alive": {
                    "type": "boolean",
                    "description": "When true with dry_run=false, clear cooldown for Alive keys currently in cooldown."
                },
                "backup_dir": {
                    "type": "string",
                    "description": "Directory for 0600 private key archive written prior to deletion."
                },
                "proxy_url": {
                    "type": "string",
                    "description": "Optional upstream HTTP/SOCKS proxy URL for direct probes."
                },
                "max_candidates": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 500,
                    "description": "Maximum candidate keys to probe in one run (default: 200)."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let dry_run = opt_bool(&args, "dry_run").unwrap_or(true);
        let allow_delete = opt_bool(&args, "allow_delete").unwrap_or(false);
        let delete_empty_providers = opt_bool(&args, "delete_empty_providers").unwrap_or(false);
        let prune_mismatched_models = opt_bool(&args, "prune_mismatched_models").unwrap_or(false);
        let clear_cooldown_for_alive = opt_bool(&args, "clear_cooldown_for_alive").unwrap_or(false);
        let min_failures = args
            .get("min_failures")
            .and_then(Value::as_u64)
            .unwrap_or(3);
        let max_health_score = args
            .get("max_health_score")
            .and_then(Value::as_f64)
            .unwrap_or(0.5);
        let max_candidates = args
            .get("max_candidates")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, 500))
            .unwrap_or(200);
        let test_model_override = opt_str(&args, "test_model");

        let mut scoped_provider_ids: BTreeSet<String> =
            opt_string_list(&args, "provider_ids").into_iter().collect();
        if let Some(pid) = opt_str(&args, "provider_id") {
            scoped_provider_ids.insert(pid);
        }
        let scoped_key_ids: BTreeSet<String> =
            opt_string_list(&args, "key_ids").into_iter().collect();
        let is_scoped = !scoped_provider_ids.is_empty() || !scoped_key_ids.is_empty();
        let include_healthy = opt_bool(&args, "include_healthy_when_scoped").unwrap_or(is_scoped);

        let backup_dir = resolve_backup_dir(ctx, &args);
        let probe_client = build_probe_client(ctx, &args)?;
        let today_ymd = Utc::now().format("%Y-%m-%d").to_string();

        let providers = if !scoped_provider_ids.is_empty() {
            let mut list = Vec::new();
            for pid in &scoped_provider_ids {
                list.push(ctx.admin.get_provider_summary(pid).await?);
            }
            list
        } else {
            ctx.admin.list_providers_summary().await?
        };

        let mut counts_by_verdict: BTreeMap<String, usize> = BTreeMap::new();
        let mut results_by_key_id: BTreeMap<String, Value> = BTreeMap::new();
        let mut delete_records: Vec<Value> = Vec::new();
        let mut delete_key_ids: Vec<String> = Vec::new();
        let mut affected_providers_for_delete: BTreeMap<String, (usize, String, Option<String>)> =
            BTreeMap::new();
        let mut disable_targets: Vec<(String, Value, String, ProbeClassification)> = Vec::new();
        let mut prune_targets: Vec<(String, String, Value, String)> = Vec::new();
        let mut cooldown_targets: Vec<(String, String)> = Vec::new();
        let mut kept_unchanged: Vec<String> = Vec::new();
        let mut steps: Vec<StepReport> = Vec::new();

        let mut probed_count = 0usize;

        for provider in &providers {
            if probed_count >= max_candidates {
                break;
            }
            let Some(pid) = extract_str(provider, &["id", "provider_id"]) else {
                continue;
            };
            let provider_name = extract_str(provider, &["name"]).unwrap_or_else(|| pid.clone());
            let provider_active = provider
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let keys = ctx.admin.list_provider_keys(&pid).await?;
            let total_keys_before = keys.len();
            let candidates: Vec<&Value> = keys
                .iter()
                .filter(|k| {
                    let kid = extract_str(k, &["id", "key_id"]).unwrap_or_default();
                    if !scoped_key_ids.is_empty() && !scoped_key_ids.contains(&kid) {
                        return false;
                    }
                    if include_healthy {
                        return true;
                    }
                    is_key_unhealthy_candidate(k, min_failures, max_health_score)
                })
                .collect();

            if candidates.is_empty() {
                continue;
            }

            let endpoints = ctx
                .admin
                .list_provider_endpoints(&pid)
                .await
                .unwrap_or_default();
            let provider_models = ctx
                .admin
                .list_provider_models(&pid)
                .await
                .unwrap_or_default();

            for key in candidates {
                if probed_count >= max_candidates {
                    break;
                }
                let Some(kid) = extract_str(key, &["id", "key_id"]) else {
                    continue;
                };
                probed_count += 1;
                let key_name = extract_str(key, &["name"]).unwrap_or_else(|| kid.clone());

                let revealed = match ctx.admin.reveal_key(&kid).await {
                    Ok(v) => v,
                    Err(err) => {
                        let cls = ProbeClassification {
                            verdict: KeyHealthVerdict::Uncertain,
                            reason: format!("failed to reveal key for probing: {err}"),
                            recommended_action: KeyHealthVerdict::Uncertain
                                .recommended_action()
                                .to_string(),
                            evidence: String::new(),
                        };
                        *counts_by_verdict
                            .entry(cls.verdict.as_str().to_string())
                            .or_insert(0) += 1;
                        kept_unchanged.push(kid.clone());
                        results_by_key_id.insert(
                            kid.clone(),
                            json!({
                                "key_id": kid,
                                "provider_id": pid,
                                "provider_name": provider_name,
                                "key_name": key_name,
                                "verdict": cls.verdict,
                                "recommended_action": cls.recommended_action,
                                "reason": cls.reason,
                                "probe_source": "reveal_failed",
                            }),
                        );
                        continue;
                    }
                };

                let secret = extract_revealed_secret(&revealed);
                let masked = mask_secret(&secret);
                let sha12 = if secret.is_empty() {
                    sha256_prefix12(&kid)
                } else {
                    sha256_prefix12(&secret)
                };

                let probe = probe_key_comprehensive(
                    ctx,
                    &probe_client,
                    provider,
                    &pid,
                    &provider_name,
                    provider_active,
                    &endpoints,
                    &provider_models,
                    key,
                    &kid,
                    &secret,
                    test_model_override.as_deref(),
                )
                .await;

                let verdict = probe.classification.verdict;
                *counts_by_verdict
                    .entry(verdict.as_str().to_string())
                    .or_insert(0) += 1;

                let planned_note = if verdict.should_disable_only() {
                    Some(format_canonical_disable_note(
                        key.get("note").and_then(Value::as_str),
                        verdict,
                        &today_ymd,
                        &probe.classification.reason,
                    ))
                } else {
                    None
                };

                match verdict {
                    KeyHealthVerdict::QuotaBalanceExhausted | KeyHealthVerdict::DeadAuth => {
                        if allow_delete {
                            delete_key_ids.push(kid.clone());
                            delete_records.push(json!({
                                "key_id": kid,
                                "provider_id": pid,
                                "provider_name": provider_name,
                                "name": key_name,
                                "api_key": secret,
                                "revealed": revealed,
                                "key_metadata": key,
                                "sha256_prefix12": sha12,
                                "verdict": verdict.as_str(),
                                "reason": probe.classification.reason,
                            }));
                            affected_providers_for_delete
                                .entry(pid.clone())
                                .or_insert_with(|| {
                                    (
                                        total_keys_before,
                                        provider_name.clone(),
                                        probe.tested_model.clone(),
                                    )
                                });
                        } else {
                            kept_unchanged.push(kid.clone());
                        }
                    }
                    KeyHealthVerdict::QuotaSubscriptionWindow => {
                        disable_targets.push((
                            kid.clone(),
                            key.clone(),
                            planned_note.clone().unwrap_or_default(),
                            probe.classification.clone(),
                        ));
                    }
                    KeyHealthVerdict::ModelMismatch => {
                        if prune_mismatched_models {
                            if let Some(failed_model) = probe.tested_model.clone() {
                                prune_targets.push((
                                    pid.clone(),
                                    kid.clone(),
                                    key.clone(),
                                    failed_model,
                                ));
                            } else {
                                kept_unchanged.push(kid.clone());
                            }
                        } else {
                            kept_unchanged.push(kid.clone());
                        }
                    }
                    KeyHealthVerdict::Alive => {
                        if clear_cooldown_for_alive && is_key_in_cooldown(key) {
                            cooldown_targets.push((pid.clone(), kid.clone()));
                        } else {
                            kept_unchanged.push(kid.clone());
                        }
                    }
                    KeyHealthVerdict::Uncertain => {
                        kept_unchanged.push(kid.clone());
                    }
                }

                results_by_key_id.insert(
                    kid.clone(),
                    json!({
                        "key_id": kid,
                        "provider_id": pid,
                        "provider_name": provider_name,
                        "key_name": key_name,
                        "masked_key": masked,
                        "sha256_prefix12": sha12,
                        "verdict": verdict,
                        "recommended_action": probe.classification.recommended_action,
                        "probe_source": probe.probe_source,
                        "status_code": probe.status_code,
                        "tested_model": probe.tested_model,
                        "tested_format": probe.tested_format,
                        "aether_test_model_checked": probe.aether_test_model_checked,
                        "reason": probe.classification.reason,
                        "evidence": probe.classification.evidence,
                        "planned_note": planned_note,
                    }),
                );
            }
        }

        if dry_run {
            let payload = redact_json_secrets(&json!({
                "dry_run": true,
                "probed_count": probed_count,
                "counts_by_verdict": counts_by_verdict,
                "planned_backup_dir": backup_dir.display().to_string(),
                "planned_actions": {
                    "archive_and_delete_key_ids": delete_key_ids,
                    "allow_delete": allow_delete,
                    "disable_subscription_key_ids": disable_targets.iter().map(|(k, ..)| k).collect::<Vec<_>>(),
                    "prune_model_mismatch_key_ids": prune_targets.iter().map(|(_, k, ..)| k).collect::<Vec<_>>(),
                    "clear_cooldown_key_ids": cooldown_targets.iter().map(|(_, k)| k).collect::<Vec<_>>(),
                    "kept_unchanged_key_ids": kept_unchanged,
                },
                "results_by_key_id": results_by_key_id,
            }));
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry run triaged {probed_count} key(s): {:?}",
                    counts_by_verdict
                ),
                payload,
            ));
        }

        // Execute mutations strictly according to verdicts.
        let mut archive_summary: Option<ArchiveSummary> = None;
        let mut batch_delete_result: Option<Value> = None;
        let mut deleted_empty_providers: Vec<String> = Vec::new();
        let mut post_delete_verification: Vec<Value> = Vec::new();

        if !delete_key_ids.is_empty() && allow_delete {
            let archive =
                write_private_key_archive(&backup_dir, "triage-deleted-keys", &delete_records)?;
            steps.push(StepReport::ok(
                "archive_keys_before_delete",
                Some(format!(
                    "Wrote {} key record(s) to 0600 archive {}",
                    archive.record_count, archive.path
                )),
                Some(json!({
                    "path": archive.path,
                    "record_count": archive.record_count,
                    "file_sha256_prefix12": archive.file_sha256_prefix12,
                })),
            ));
            archive_summary = Some(archive);

            let del_resp = ctx.admin.batch_delete_keys(&delete_key_ids).await?;
            steps.push(StepReport::ok(
                "batch_delete_keys",
                Some(format!("Deleted {} key(s)", delete_key_ids.len())),
                Some(del_resp.clone()),
            ));
            batch_delete_result = Some(del_resp);

            // Check remaining keys per affected provider: delete empty providers if requested, else verify surviving provider via test-model.
            for (pid, (_before, _pname, sample_model)) in &affected_providers_for_delete {
                let remaining = ctx.admin.list_provider_keys(pid).await.unwrap_or_default();
                if remaining.is_empty() {
                    if delete_empty_providers {
                        match ctx.admin.delete_provider(pid).await {
                            Ok(resp) => {
                                deleted_empty_providers.push(pid.clone());
                                steps.push(StepReport::ok(
                                    format!("delete_empty_provider:{pid}"),
                                    Some("Deleted provider with 0 remaining keys".to_string()),
                                    Some(resp),
                                ));
                            }
                            Err(err) => {
                                steps.push(StepReport::failed(
                                    format!("delete_empty_provider:{pid}"),
                                    err.to_string(),
                                ));
                            }
                        }
                    }
                } else {
                    let verify_model = sample_model
                        .clone()
                        .or_else(|| test_model_override.clone())
                        .unwrap_or_else(|| "gpt-4o-mini".to_string());
                    match ctx
                        .admin
                        .test_provider_model(json!({
                            "provider_id": pid,
                            "model": verify_model,
                            "test_mode": "direct",
                        }))
                        .await
                    {
                        Ok(resp) => {
                            let ok = resp
                                .get("success")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            post_delete_verification.push(json!({
                                "provider_id": pid,
                                "remaining_keys": remaining.len(),
                                "model": verify_model,
                                "success": ok,
                            }));
                        }
                        Err(err) => {
                            post_delete_verification.push(json!({
                                "provider_id": pid,
                                "remaining_keys": remaining.len(),
                                "model": verify_model,
                                "success": false,
                                "error": err.to_string(),
                            }));
                        }
                    }
                }
            }
        }

        // Disable QuotaSubscriptionWindow keys (NEVER delete) and write canonical note without changing name.
        let mut disabled_keys = Vec::new();
        for (kid, _key, note, cls) in &disable_targets {
            match ctx
                .admin
                .update_key(
                    kid,
                    json!({
                        "is_active": false,
                        "note": note,
                    }),
                )
                .await
            {
                Ok(_) => {
                    disabled_keys.push(json!({
                        "key_id": kid,
                        "verdict": cls.verdict,
                        "note": note,
                    }));
                    steps.push(StepReport::ok(
                        format!("disable_subscription_key:{kid}"),
                        Some("Disabled subscription-window key with canonical note".to_string()),
                        None,
                    ));
                }
                Err(err) => {
                    steps.push(StepReport::failed(
                        format!("disable_subscription_key:{kid}"),
                        err.to_string(),
                    ));
                }
            }
        }

        // Prune failed model from ModelMismatch keys' allowed_models (tolerate 500 from async fetch and verify via read-back).
        let mut pruned_model_keys = Vec::new();
        for (pid, kid, key, failed_model) in &prune_targets {
            let current_allowed: Vec<String> = key
                .get("allowed_models")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if current_allowed.is_empty() {
                steps.push(StepReport::skipped(
                    format!("prune_model:{kid}"),
                    "key has no explicit allowed_models list to narrow",
                ));
                continue;
            }
            let updated_allowed: Vec<String> = current_allowed
                .iter()
                .filter(|m| !m.eq_ignore_ascii_case(failed_model))
                .cloned()
                .collect();
            if updated_allowed.len() == current_allowed.len() {
                continue;
            }

            let put_res = ctx
                .admin
                .update_key(
                    kid,
                    json!({
                        "allowed_models": updated_allowed,
                        "auto_fetch_models": false,
                    }),
                )
                .await;
            let tolerated_500 = matches!(put_res, Err(McpError::UpstreamHttp { status: 500, .. }));
            if let Err(err) = &put_res {
                if !tolerated_500 {
                    steps.push(StepReport::failed(
                        format!("prune_model:{kid}"),
                        err.to_string(),
                    ));
                    continue;
                }
            }
            // Read back to verify persistence even when PUT returned 500 due to async fetch.
            let readback_ok = ctx
                .admin
                .list_provider_keys(pid)
                .await
                .ok()
                .and_then(|list| {
                    list.into_iter()
                        .find(|k| extract_str(k, &["id", "key_id"]).as_deref() == Some(kid))
                })
                .is_some_and(|k| {
                    let after: Vec<String> = k
                        .get("allowed_models")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    !after.iter().any(|m| m.eq_ignore_ascii_case(failed_model))
                });
            pruned_model_keys.push(json!({
                "key_id": kid,
                "provider_id": pid,
                "removed_model": failed_model,
                "tolerated_fetch_500": tolerated_500,
                "readback_verified": readback_ok,
            }));
        }

        // Clear cooldown for Alive keys if opted in.
        let mut cleared_cooldown_keys = Vec::new();
        for (pid, kid) in &cooldown_targets {
            match ctx.admin.clear_pool_cooldown(pid, kid).await {
                Ok(_) => cleared_cooldown_keys.push(kid.clone()),
                Err(err) => steps.push(StepReport::failed(
                    format!("clear_cooldown:{kid}"),
                    err.to_string(),
                )),
            }
        }

        let payload = redact_json_secrets(&json!({
            "dry_run": false,
            "probed_count": probed_count,
            "counts_by_verdict": counts_by_verdict,
            "archive": archive_summary,
            "deleted_keys": batch_delete_result,
            "deleted_empty_providers": deleted_empty_providers,
            "disabled_keys": disabled_keys,
            "pruned_model_keys": pruned_model_keys,
            "cleared_cooldown_keys": cleared_cooldown_keys,
            "kept_unchanged_key_ids": kept_unchanged,
            "post_delete_verification": post_delete_verification,
            "results_by_key_id": results_by_key_id,
            "steps": steps,
        }));

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Triaged {probed_count} key(s): deleted={}, disabled={}, pruned={}, kept={}",
                delete_key_ids.len(),
                disabled_keys.len(),
                pruned_model_keys.len(),
                kept_unchanged.len()
            ),
            payload,
        ))
    }
}

pub struct AuditDisabledEntitiesTool;

#[async_trait]
impl McpTool for AuditDisabledEntitiesTool {
    fn name(&self) -> &'static str {
        "audit_disabled_entities"
    }

    fn description(&self) -> &'static str {
        "Audit disabled providers and keys across three buckets (provider_disabled_keys_active, key_disabled_provider_active, all_disabled), live-probe candidates, and optionally re-enable approved recoveries with cache invalidation and test-model verification."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "provider_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional provider ID filter."
                },
                "categories": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": [
                            "provider_disabled_keys_active",
                            "key_disabled_provider_active",
                            "all_disabled"
                        ]
                    },
                    "description": "Categories to probe (default: all three)."
                },
                "probe_limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 500,
                    "description": "Maximum candidate keys to live-probe (default: 100)."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to true: report three-bucket stats and candidate lists without mutating state."
                },
                "re_enable_provider_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit provider IDs to re-enable when dry_run=false."
                },
                "re_enable_key_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Explicit key IDs to re-enable when dry_run=false."
                },
                "re_enable_all_alive": {
                    "type": "boolean",
                    "description": "When true with dry_run=false, re-enable all probed Alive candidates."
                },
                "test_model": {
                    "type": "string",
                    "description": "Optional test model override."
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
        let dry_run = opt_bool(&args, "dry_run").unwrap_or(true);
        let probe_limit = args
            .get("probe_limit")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, 500))
            .unwrap_or(100);
        let test_model_override = opt_str(&args, "test_model");
        let re_enable_all_alive = opt_bool(&args, "re_enable_all_alive").unwrap_or(false);
        let explicit_providers: BTreeSet<String> = opt_string_list(&args, "re_enable_provider_ids")
            .into_iter()
            .collect();
        let explicit_keys: BTreeSet<String> = opt_string_list(&args, "re_enable_key_ids")
            .into_iter()
            .collect();

        let filter_provider_ids: BTreeSet<String> =
            opt_string_list(&args, "provider_ids").into_iter().collect();
        let selected_categories: BTreeSet<String> = {
            let list = opt_string_list(&args, "categories");
            if list.is_empty() {
                [
                    "provider_disabled_keys_active",
                    "key_disabled_provider_active",
                    "all_disabled",
                ]
                .into_iter()
                .map(str::to_string)
                .collect()
            } else {
                list.into_iter().collect()
            }
        };

        let probe_client = build_probe_client(ctx, &args)?;
        let today_ymd = Utc::now().format("%Y-%m-%d").to_string();

        let providers = ctx.admin.list_providers_summary().await?;
        let mut skipped_merged_duplicates = Vec::new();
        let mut bucket_provider_disabled_keys_active = Vec::new();
        let mut bucket_key_disabled_provider_active = Vec::new();
        let mut bucket_all_disabled = Vec::new();

        let mut re_enable_candidates = Vec::new();
        let mut keep_disabled = Vec::new();
        let mut delete_candidates = Vec::new();

        // Keep track of entity metadata for execute phase.
        let mut provider_meta_by_id: BTreeMap<String, Value> = BTreeMap::new();
        let mut key_meta_by_id: BTreeMap<String, (String, Value)> = BTreeMap::new();
        let mut alive_provider_ids: BTreeSet<String> = BTreeSet::new();
        let mut alive_key_ids: BTreeSet<String> = BTreeSet::new();
        let mut sample_model_by_provider: BTreeMap<String, String> = BTreeMap::new();

        let mut probed = 0usize;

        for provider in &providers {
            let Some(pid) = extract_str(provider, &["id", "provider_id"]) else {
                continue;
            };
            if !filter_provider_ids.is_empty() && !filter_provider_ids.contains(&pid) {
                continue;
            }
            let pname = extract_str(provider, &["name"]).unwrap_or_else(|| pid.clone());
            let provider_active = provider
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let desc_lower = provider
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();

            if !provider_active && desc_lower.contains("merged duplicate provider") {
                skipped_merged_duplicates.push(json!({
                    "provider_id": pid,
                    "provider_name": pname,
                    "description": provider.get("description"),
                }));
                continue;
            }

            provider_meta_by_id.insert(pid.clone(), provider.clone());
            let keys = ctx.admin.list_provider_keys(&pid).await?;

            let mut active_keys = Vec::new();
            let mut disabled_keys = Vec::new();
            for k in &keys {
                if let Some(kid) = extract_str(k, &["id", "key_id"]) {
                    key_meta_by_id.insert(kid, (pid.clone(), k.clone()));
                }
                if k.get("is_active").and_then(Value::as_bool).unwrap_or(true) {
                    active_keys.push(k);
                } else {
                    disabled_keys.push(k);
                }
            }

            let mut probe_queue: Vec<(&str, &Value)> = Vec::new();
            if !provider_active {
                if !active_keys.is_empty() {
                    bucket_provider_disabled_keys_active.push(json!({
                        "provider_id": pid,
                        "provider_name": pname,
                        "active_keys": active_keys.len(),
                        "disabled_keys": disabled_keys.len(),
                    }));
                    if selected_categories.contains("provider_disabled_keys_active") {
                        for k in &active_keys {
                            probe_queue.push(("provider_disabled_keys_active", *k));
                        }
                    }
                } else {
                    bucket_all_disabled.push(json!({
                        "provider_id": pid,
                        "provider_name": pname,
                        "disabled_keys": disabled_keys.len(),
                    }));
                    if selected_categories.contains("all_disabled") {
                        for k in &disabled_keys {
                            probe_queue.push(("all_disabled", *k));
                        }
                    }
                }
            } else if !disabled_keys.is_empty() {
                bucket_key_disabled_provider_active.push(json!({
                    "provider_id": pid,
                    "provider_name": pname,
                    "disabled_keys": disabled_keys.len(),
                }));
                if selected_categories.contains("key_disabled_provider_active") {
                    for k in &disabled_keys {
                        probe_queue.push(("key_disabled_provider_active", *k));
                    }
                }
            }

            if probe_queue.is_empty() || probed >= probe_limit {
                continue;
            }

            let endpoints = ctx
                .admin
                .list_provider_endpoints(&pid)
                .await
                .unwrap_or_default();
            let models = ctx
                .admin
                .list_provider_models(&pid)
                .await
                .unwrap_or_default();

            for (category, key) in probe_queue {
                if probed >= probe_limit {
                    break;
                }
                let Some(kid) = extract_str(key, &["id", "key_id"]) else {
                    continue;
                };
                probed += 1;
                let key_name = extract_str(key, &["name"]).unwrap_or_else(|| kid.clone());

                let revealed = match ctx.admin.reveal_key(&kid).await {
                    Ok(v) => v,
                    Err(err) => {
                        keep_disabled.push(json!({
                            "category": category,
                            "provider_id": pid,
                            "provider_name": pname,
                            "key_id": kid,
                            "key_name": key_name,
                            "verdict": KeyHealthVerdict::Uncertain,
                            "reason": format!("reveal_key failed: {err}"),
                        }));
                        continue;
                    }
                };
                let secret = extract_revealed_secret(&revealed);
                let masked = mask_secret(&secret);
                let sha12 = if secret.is_empty() {
                    sha256_prefix12(&kid)
                } else {
                    sha256_prefix12(&secret)
                };

                // Disabled providers cannot use Aether test-model, so direct probe is used.
                let probe = probe_key_comprehensive(
                    ctx,
                    &probe_client,
                    provider,
                    &pid,
                    &pname,
                    false, // avoid test-model on disabled entities during initial discovery
                    &endpoints,
                    &models,
                    key,
                    &kid,
                    &secret,
                    test_model_override.as_deref(),
                )
                .await;

                if let Some(m) = &probe.tested_model {
                    sample_model_by_provider
                        .entry(pid.clone())
                        .or_insert_with(|| m.clone());
                }

                let row = json!({
                    "category": category,
                    "provider_id": pid,
                    "provider_name": pname,
                    "provider_is_active": provider_active,
                    "provider_priority": provider.get("provider_priority"),
                    "key_id": kid,
                    "key_name": key_name,
                    "key_is_active": key.get("is_active").and_then(Value::as_bool).unwrap_or(false),
                    "masked_key": masked,
                    "sha256_prefix12": sha12,
                    "verdict": probe.classification.verdict,
                    "probe_source": probe.probe_source,
                    "status_code": probe.status_code,
                    "tested_model": probe.tested_model,
                    "reason": probe.classification.reason,
                });

                match probe.classification.verdict {
                    KeyHealthVerdict::Alive => {
                        if !provider_active {
                            alive_provider_ids.insert(pid.clone());
                        }
                        if !key
                            .get("is_active")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            alive_key_ids.insert(kid.clone());
                        }
                        re_enable_candidates.push(row);
                    }
                    KeyHealthVerdict::DeadAuth | KeyHealthVerdict::QuotaBalanceExhausted => {
                        delete_candidates.push(row);
                    }
                    KeyHealthVerdict::QuotaSubscriptionWindow
                    | KeyHealthVerdict::ModelMismatch
                    | KeyHealthVerdict::Uncertain => {
                        keep_disabled.push(row);
                    }
                }
            }
        }

        if dry_run {
            let payload = redact_json_secrets(&json!({
                "dry_run": true,
                "buckets": {
                    "provider_disabled_keys_active": {
                        "count": bucket_provider_disabled_keys_active.len(),
                        "items": bucket_provider_disabled_keys_active,
                    },
                    "key_disabled_provider_active": {
                        "count": bucket_key_disabled_provider_active.len(),
                        "items": bucket_key_disabled_provider_active,
                    },
                    "all_disabled": {
                        "count": bucket_all_disabled.len(),
                        "items": bucket_all_disabled,
                    },
                },
                "skipped_merged_duplicates_count": skipped_merged_duplicates.len(),
                "skipped_merged_duplicates": skipped_merged_duplicates,
                "probed_count": probed,
                "re_enable_candidates": re_enable_candidates,
                "keep_disabled": keep_disabled,
                "delete_candidates": delete_candidates,
            }));
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Disabled audit (dry_run): probed={probed}, re_enable_candidates={}, keep_disabled={}, delete_candidates={}",
                    payload["re_enable_candidates"].as_array().map_or(0, Vec::len),
                    payload["keep_disabled"].as_array().map_or(0, Vec::len),
                    payload["delete_candidates"].as_array().map_or(0, Vec::len),
                ),
                payload,
            ));
        }

        // Execute re-enable ONLY for explicitly requested IDs (or probed Alive candidates when re_enable_all_alive=true).
        let target_providers: BTreeSet<String> = if re_enable_all_alive {
            explicit_providers
                .union(&alive_provider_ids)
                .cloned()
                .collect()
        } else {
            explicit_providers
        };
        let target_keys: BTreeSet<String> = if re_enable_all_alive {
            explicit_keys.union(&alive_key_ids).cloned().collect()
        } else {
            explicit_keys
        };

        let mut re_enabled_providers = Vec::new();
        let mut re_enabled_keys = Vec::new();
        let mut affected_provider_ids: BTreeSet<String> = BTreeSet::new();
        let mut steps = Vec::new();

        for pid in &target_providers {
            match ctx
                .admin
                .update_provider(pid, json!({ "is_active": true }))
                .await
            {
                Ok(_) => {
                    re_enabled_providers.push(pid.clone());
                    affected_provider_ids.insert(pid.clone());
                    steps.push(StepReport::ok(
                        format!("re_enable_provider:{pid}"),
                        Some("Re-enabled provider".to_string()),
                        None,
                    ));
                }
                Err(err) => steps.push(StepReport::failed(
                    format!("re_enable_provider:{pid}"),
                    err.to_string(),
                )),
            }
        }

        for kid in &target_keys {
            let existing_note = key_meta_by_id
                .get(kid)
                .and_then(|(_, k)| k.get("note"))
                .and_then(Value::as_str);
            let new_note = format_canonical_reenable_note(
                existing_note,
                &today_ymd,
                "live probe passed during audit_disabled_entities",
            );
            match ctx
                .admin
                .update_key(
                    kid,
                    json!({
                        "is_active": true,
                        "note": new_note,
                    }),
                )
                .await
            {
                Ok(_) => {
                    re_enabled_keys.push(json!({
                        "key_id": kid,
                        "note": new_note,
                    }));
                    if let Some((pid, _)) = key_meta_by_id.get(kid) {
                        affected_provider_ids.insert(pid.clone());
                    }
                    steps.push(StepReport::ok(
                        format!("re_enable_key:{kid}"),
                        Some("Re-enabled key preserving original name".to_string()),
                        None,
                    ));
                }
                Err(err) => steps.push(StepReport::failed(
                    format!("re_enable_key:{kid}"),
                    err.to_string(),
                )),
            }
        }

        let cache_invalidated = if !affected_provider_ids.is_empty() {
            ctx.admin.invalidate_routing_cache().await.is_ok()
        } else {
            false
        };

        let mut verification_results = Vec::new();
        let mut priority_warnings = Vec::new();

        for pid in &affected_provider_ids {
            if let Some(p) = provider_meta_by_id.get(pid) {
                if let Some(prio) = p.get("provider_priority").and_then(Value::as_i64) {
                    if prio > 500 {
                        priority_warnings.push(json!({
                            "provider_id": pid,
                            "provider_priority": prio,
                            "warning": format!("provider_priority={prio} is very low (>500); traffic may rarely reach this recovered provider unless priority is adjusted"),
                        }));
                    }
                }
            }
            let model = sample_model_by_provider
                .get(pid)
                .cloned()
                .or_else(|| test_model_override.clone())
                .unwrap_or_else(|| "gpt-4o-mini".to_string());
            match ctx
                .admin
                .test_provider_model(json!({
                    "provider_id": pid,
                    "model": model,
                    "test_mode": "direct",
                }))
                .await
            {
                Ok(resp) => {
                    let ok = resp
                        .get("success")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    verification_results.push(json!({
                        "provider_id": pid,
                        "model": model,
                        "success": ok,
                    }));
                }
                Err(err) => {
                    verification_results.push(json!({
                        "provider_id": pid,
                        "model": model,
                        "success": false,
                        "error": err.to_string(),
                    }));
                }
            }
        }

        let payload = redact_json_secrets(&json!({
            "dry_run": false,
            "probed_count": probed,
            "re_enabled_providers": re_enabled_providers,
            "re_enabled_keys": re_enabled_keys,
            "routing_cache_invalidated": cache_invalidated,
            "post_reenable_verification": verification_results,
            "priority_warnings": priority_warnings,
            "re_enable_candidates": re_enable_candidates,
            "keep_disabled": keep_disabled,
            "delete_candidates": delete_candidates,
            "steps": steps,
        }));

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Re-enabled {} provider(s) and {} key(s); cache_invalidated={cache_invalidated}",
                re_enabled_providers.len(),
                re_enabled_keys.len()
            ),
            payload,
        ))
    }
}

pub struct DedupeAndMergeProvidersTool;

#[async_trait]
impl McpTool for DedupeAndMergeProvidersTool {
    fn name(&self) -> &'static str {
        "dedupe_and_merge_providers"
    }

    fn description(&self) -> &'static str {
        "Detect duplicate providers by host:port while blocking different product lines and separating OpenRouter Paid/Free; safely migrate keys with strict sha256[:12] conservation verification before disabling source providers."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "group_hosts": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of host_port or group_key strings to restrict which duplicate groups are evaluated/merged."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Defaults to true: report mergeable groups, survivor choices, blocked product-line conflicts, and key counts without mutating state."
                }
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let dry_run = opt_bool(&args, "dry_run").unwrap_or(true);
        let group_hosts: BTreeSet<String> = opt_string_list(&args, "group_hosts")
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        let providers = ctx.admin.list_providers_summary().await?;
        let mut candidates = Vec::with_capacity(providers.len());
        let mut providers_by_id: BTreeMap<String, Value> = BTreeMap::new();
        let mut endpoints_by_provider: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut keys_by_provider: BTreeMap<String, Vec<Value>> = BTreeMap::new();

        for provider in providers {
            let Some(pid) = extract_str(&provider, &["id", "provider_id"]) else {
                continue;
            };
            let endpoints = ctx.admin.list_provider_endpoints(&pid).await?;
            let keys = ctx.admin.list_provider_keys(&pid).await?;
            let active_key_count = keys
                .iter()
                .filter(|k| k.get("is_active").and_then(Value::as_bool).unwrap_or(true))
                .count();

            let ep_snapshots: Vec<ProviderEndpointSnapshot> = endpoints
                .iter()
                .map(|ep| ProviderEndpointSnapshot {
                    endpoint_id: extract_str(ep, &["id", "endpoint_id"]).unwrap_or_default(),
                    api_format: extract_str(ep, &["api_format"]).unwrap_or_default(),
                    base_url: extract_str(ep, &["base_url"]).unwrap_or_default(),
                    is_active: ep.get("is_active").and_then(Value::as_bool).unwrap_or(true),
                })
                .collect();

            candidates.push(ProviderMergeCandidate {
                provider_id: pid.clone(),
                name: extract_str(&provider, &["name"]).unwrap_or_else(|| pid.clone()),
                base_url: extract_str(&provider, &["base_url"]),
                is_active: provider
                    .get("is_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                description: extract_str(&provider, &["description"]),
                active_key_count,
                total_key_count: keys.len(),
                endpoints: ep_snapshots,
            });

            providers_by_id.insert(pid.clone(), provider);
            endpoints_by_provider.insert(pid.clone(), endpoints);
            keys_by_provider.insert(pid, keys);
        }

        let evaluation = evaluate_provider_merge_group(&candidates);
        let selected_mergeable: Vec<_> = evaluation
            .mergeable_groups
            .iter()
            .filter(|g| {
                group_hosts.is_empty()
                    || group_hosts.contains(&g.host_port.to_ascii_lowercase())
                    || group_hosts.contains(&g.group_key.to_ascii_lowercase())
            })
            .cloned()
            .collect();

        if dry_run {
            let payload = redact_json_secrets(&json!({
                "dry_run": true,
                "selected_mergeable_count": selected_mergeable.len(),
                "mergeable_groups": selected_mergeable,
                "blocked_groups": evaluation.blocked_groups,
                "openrouter_split_notes": evaluation.openrouter_split_notes,
                "skipped_already_merged": evaluation.skipped_already_merged,
                "ungrouped_provider_ids": evaluation.ungrouped_provider_ids,
            }));
            return Ok(ToolOutput::ok_with_summary(
                format!(
                    "Dry run dedupe: {} mergeable group(s), {} blocked group(s)",
                    selected_mergeable.len(),
                    evaluation.blocked_groups.len()
                ),
                payload,
            ));
        }

        let mut group_reports = Vec::new();
        let mut any_mutation = false;

        for group in &selected_mergeable {
            let Some(survivor_id) = group.survivor_provider_id.as_deref() else {
                continue;
            };
            let survivor_name = group
                .survivor_provider_name
                .as_deref()
                .unwrap_or(survivor_id);

            let mut steps = Vec::new();
            let mut added_endpoints = Vec::new();

            // 1. Add missing endpoints to survivor.
            for missing_ep in &group.missing_survivor_endpoints {
                let source_raw_ep = group
                    .source_provider_ids
                    .iter()
                    .filter_map(|sid| endpoints_by_provider.get(sid))
                    .flatten()
                    .find(|ep| {
                        extract_str(ep, &["id", "endpoint_id"]).as_deref()
                            == Some(missing_ep.endpoint_id.as_str())
                    });
                let mut ep_body = json!({
                    "api_format": missing_ep.api_format,
                    "base_url": missing_ep.base_url,
                    "is_active": missing_ep.is_active,
                });
                if let Some(raw) = source_raw_ep {
                    if let Some(name) = raw.get("name") {
                        ep_body["name"] = name.clone();
                    }
                    if let Some(config) = raw.get("config") {
                        ep_body["config"] = config.clone();
                    }
                    if let Some(proxy) = raw.get("proxy") {
                        ep_body["proxy"] = proxy.clone();
                    }
                }
                match ctx
                    .admin
                    .create_provider_endpoint(survivor_id, ep_body)
                    .await
                {
                    Ok(created) => {
                        any_mutation = true;
                        added_endpoints.push(missing_ep.api_format.clone());
                        steps.push(StepReport::ok(
                            format!("add_missing_endpoint:{}", missing_ep.api_format),
                            Some(format!("Added endpoint to survivor {survivor_id}")),
                            Some(redact_json_secrets(&created)),
                        ));
                    }
                    Err(err) => {
                        steps.push(StepReport::failed(
                            format!("add_missing_endpoint:{}", missing_ep.api_format),
                            err.to_string(),
                        ));
                    }
                }
            }

            // 2. Reveal existing survivor keys to build existing hash set.
            let mut survivor_existing_hashes: BTreeSet<String> = BTreeSet::new();
            let survivor_keys = ctx.admin.list_provider_keys(survivor_id).await?;
            for sk in &survivor_keys {
                if let Some(skid) = extract_str(sk, &["id", "key_id"]) {
                    if let Ok(rev) = ctx.admin.reveal_key(&skid).await {
                        let secret = extract_revealed_secret(&rev);
                        if !secret.is_empty() {
                            survivor_existing_hashes.insert(sha256_prefix12(&secret));
                        }
                    }
                }
            }

            // 3. Reveal and migrate source provider keys.
            let mut before_hashes: BTreeSet<String> = BTreeSet::new();
            let mut migrated_hashes: BTreeSet<String> = BTreeSet::new();
            let dead_hashes: BTreeSet<String> = BTreeSet::new();
            let mut dedup_skipped_hashes: Vec<String> = Vec::new();
            let mut failed_reveals: Vec<String> = Vec::new();
            let mut failed_creates: Vec<Value> = Vec::new();

            for source_id in &group.source_provider_ids {
                let source_keys = keys_by_provider.get(source_id).cloned().unwrap_or_default();
                for key in &source_keys {
                    let Some(kid) = extract_str(key, &["id", "key_id"]) else {
                        continue;
                    };
                    let revealed = match ctx.admin.reveal_key(&kid).await {
                        Ok(r) => r,
                        Err(err) => {
                            failed_reveals.push(format!("{kid}: {err}"));
                            continue;
                        }
                    };
                    let secret = extract_revealed_secret(&revealed);
                    if secret.is_empty() {
                        failed_reveals.push(format!("{kid}: empty revealed secret"));
                        continue;
                    }
                    let hash12 = sha256_prefix12(&secret);
                    before_hashes.insert(hash12.clone());

                    if survivor_existing_hashes.contains(&hash12) {
                        dedup_skipped_hashes.push(hash12);
                        continue;
                    }

                    let create_payload = build_migrated_key_payload(key, &revealed);
                    match ctx
                        .admin
                        .create_provider_key(survivor_id, create_payload)
                        .await
                    {
                        Ok(_) => {
                            any_mutation = true;
                            migrated_hashes.insert(hash12.clone());
                            survivor_existing_hashes.insert(hash12);
                        }
                        Err(err) => {
                            // Still record in migrated_hashes? No, it is already in before_hashes so conservation will catch it!
                            failed_creates.push(json!({
                                "source_provider_id": source_id,
                                "source_key_id": kid,
                                "sha256_prefix12": hash12,
                                "error": err.to_string(),
                            }));
                        }
                    }
                }
            }

            // 4. Re-list and re-reveal ALL survivor keys to compute authoritative survivor_after_hashes.
            let survivor_after_keys = ctx.admin.list_provider_keys(survivor_id).await?;
            let mut survivor_after_hashes: BTreeSet<String> = BTreeSet::new();
            for sk in &survivor_after_keys {
                if let Some(skid) = extract_str(sk, &["id", "key_id"]) {
                    if let Ok(rev) = ctx.admin.reveal_key(&skid).await {
                        let secret = extract_revealed_secret(&rev);
                        if !secret.is_empty() {
                            survivor_after_hashes.insert(sha256_prefix12(&secret));
                        }
                    }
                }
            }

            // 5. Run strict key conservation check.
            let conservation = verify_key_conservation(
                &before_hashes,
                &migrated_hashes,
                &dead_hashes,
                &survivor_after_hashes,
            );

            // 6. ONLY disable source providers when 100% conserved AND zero reveal failures!
            let mut disabled_sources = Vec::new();
            let status = if conservation.conserved && failed_reveals.is_empty() {
                let merge_marker =
                    format!("Merged duplicate provider into {survivor_name} ({survivor_id})");
                for source_id in &group.source_provider_ids {
                    let existing_desc = providers_by_id
                        .get(source_id)
                        .and_then(|p| p.get("description"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let next_desc = match existing_desc {
                        Some(prev) if prev.contains(&merge_marker) => prev.to_string(),
                        Some(prev) => format!("{prev} | {merge_marker}"),
                        None => merge_marker.clone(),
                    };
                    match ctx
                        .admin
                        .update_provider(
                            source_id,
                            json!({
                                "is_active": false,
                                "description": next_desc,
                            }),
                        )
                        .await
                    {
                        Ok(_) => {
                            any_mutation = true;
                            disabled_sources.push(source_id.clone());
                            steps.push(StepReport::ok(
                                format!("disable_source_provider:{source_id}"),
                                Some(merge_marker.clone()),
                                None,
                            ));
                        }
                        Err(err) => {
                            steps.push(StepReport::failed(
                                format!("disable_source_provider:{source_id}"),
                                err.to_string(),
                            ));
                        }
                    }
                }
                "merged_and_verified"
            } else {
                steps.push(StepReport::failed(
                    "verify_key_conservation",
                    format!(
                        "Aborted disabling source providers: conserved={}, missing_hashes={:?}, failed_reveals={:?}",
                        conservation.conserved, conservation.missing_hashes, failed_reveals
                    ),
                ));
                "aborted_conservation_failed"
            };

            group_reports.push(json!({
                "group_key": group.group_key,
                "host_port": group.host_port,
                "status": status,
                "survivor_provider_id": survivor_id,
                "survivor_provider_name": survivor_name,
                "source_provider_ids": group.source_provider_ids,
                "added_endpoints": added_endpoints,
                "migrated_keys_count": migrated_hashes.len(),
                "dedup_skipped_count": dedup_skipped_hashes.len(),
                "failed_reveals": failed_reveals,
                "failed_creates": failed_creates,
                "conservation": conservation,
                "disabled_sources": disabled_sources,
                "steps": steps,
            }));
        }

        let cache_invalidated = if any_mutation {
            ctx.admin.invalidate_routing_cache().await.is_ok()
        } else {
            false
        };

        let payload = redact_json_secrets(&json!({
            "dry_run": false,
            "groups_processed": group_reports.len(),
            "group_reports": group_reports,
            "blocked_groups": evaluation.blocked_groups,
            "openrouter_split_notes": evaluation.openrouter_split_notes,
            "routing_cache_invalidated": cache_invalidated,
        }));

        Ok(ToolOutput::ok_with_summary(
            format!(
                "Processed {} duplicate provider group(s); cache_invalidated={cache_invalidated}",
                payload["groups_processed"]
            ),
            payload,
        ))
    }
}

fn build_migrated_key_payload(source_key: &Value, revealed: &Value) -> Value {
    let mut body = Map::new();
    body.insert("auto_fetch_models".to_string(), json!(false));

    if let Some(auth_type) = revealed
        .get("auth_type")
        .or_else(|| source_key.get("auth_type"))
        .and_then(Value::as_str)
    {
        body.insert("auth_type".to_string(), json!(auth_type));
    }
    if let Some(api_key) = revealed.get("api_key").and_then(Value::as_str) {
        if !api_key.is_empty() {
            body.insert("api_key".to_string(), json!(api_key));
        }
    }
    if let Some(auth_config) = revealed.get("auth_config") {
        if !auth_config.is_null() {
            body.insert("auth_config".to_string(), auth_config.clone());
        }
    }

    for field in [
        "name",
        "is_active",
        "internal_priority",
        "rpm_limit",
        "concurrent_limit",
        "cache_ttl_minutes",
        "max_probe_interval_minutes",
        "weekly_quota_reserve_percent",
        "allowed_models",
        "model_include_patterns",
        "model_exclude_patterns",
        "proxy",
        "note",
        "api_formats",
    ] {
        if let Some(val) = source_key.get(field) {
            if !val.is_null() {
                body.insert(field.to_string(), val.clone());
            }
        }
    }

    // Ensure allow_auth_channel_mismatch_formats is strictly a subset of api_formats.
    if let Some(mismatch_arr) = source_key
        .get("allow_auth_channel_mismatch_formats")
        .and_then(Value::as_array)
    {
        let api_formats_set: BTreeSet<String> = source_key
            .get("api_formats")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        let filtered: Vec<Value> = mismatch_arr
            .iter()
            .filter(|v| {
                v.as_str().is_some_and(|s| {
                    api_formats_set.is_empty()
                        || api_formats_set.contains(&s.trim().to_ascii_lowercase())
                })
            })
            .cloned()
            .collect();
        if !filtered.is_empty() {
            body.insert(
                "allow_auth_channel_mismatch_formats".to_string(),
                Value::Array(filtered),
            );
        }
    }

    Value::Object(body)
}

#[allow(clippy::too_many_arguments)]
async fn probe_key_comprehensive(
    ctx: &ToolContext,
    probe_client: &ProbeClient,
    provider: &Value,
    provider_id: &str,
    provider_name: &str,
    provider_active: bool,
    endpoints: &[Value],
    provider_models: &[Value],
    key: &Value,
    key_id: &str,
    secret: &str,
    test_model_override: Option<&str>,
) -> DirectProbeResult {
    let selected_endpoint = select_endpoint_for_key(endpoints, key);
    let base_url = selected_endpoint
        .and_then(|ep| extract_str(ep, &["base_url"]))
        .or_else(|| extract_str(provider, &["base_url"]))
        .unwrap_or_default();
    let api_format = selected_endpoint
        .and_then(|ep| extract_str(ep, &["api_format"]))
        .or_else(|| {
            key.get("api_formats")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "openai:chat".to_string());

    let vendor_hint = format!("{provider_name} {base_url}");

    // 1. Check official free balance API first (DeepSeek / Moonshot / OpenRouter).
    if let Some((vendor, balance_url)) = detect_official_balance_target(&base_url, provider_name) {
        if let Ok(resp) = probe_client
            .http()
            .get(&balance_url)
            .bearer_auth(secret)
            .send()
            .await
        {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            let cls = classify_official_balance(vendor, status, &body);
            // If official balance gave a definitive Alive / QuotaBalanceExhausted / DeadAuth, return directly!
            if matches!(
                cls.verdict,
                KeyHealthVerdict::Alive
                    | KeyHealthVerdict::QuotaBalanceExhausted
                    | KeyHealthVerdict::DeadAuth
            ) {
                return DirectProbeResult {
                    probe_source: format!("official_balance:{vendor}"),
                    status_code: Some(status),
                    classification: cls,
                    tested_model: None,
                    tested_format: Some(api_format),
                    aether_test_model_checked: false,
                };
            }
        }
    }

    // 2. Direct upstream /models + lightweight 1-token inference probe.
    let mut chosen_model =
        choose_probe_model(test_model_override, key, provider_models, &api_format);
    let mut direct_status: Option<u16> = None;
    let mut direct_cls: Option<ProbeClassification> = None;
    let mut probe_source = "direct_inference".to_string();

    if !base_url.is_empty() {
        // 2a. Probe /models first for auth check & model discovery (for OpenAI/Anthropic compatible endpoints)
        if let Some(models_url) = build_models_url(&base_url, &api_format) {
            let req = apply_format_auth(probe_client.http().get(&models_url), &api_format, secret);
            if let Ok(resp) = req.send().await {
                let status = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                let models_cls = classify_probe_outcome(Some(status), &body, Some(&vendor_hint));
                if models_cls.verdict == KeyHealthVerdict::Alive {
                    if chosen_model.is_none() {
                        chosen_model = extract_first_model_from_models_body(&body);
                    }
                } else if matches!(
                    models_cls.verdict,
                    KeyHealthVerdict::DeadAuth
                        | KeyHealthVerdict::QuotaBalanceExhausted
                        | KeyHealthVerdict::QuotaSubscriptionWindow
                ) {
                    direct_status = Some(status);
                    direct_cls = Some(models_cls);
                    probe_source = "direct_models".to_string();
                }
            }
        }

        // 2b. Run lightweight 1-token inference if /models didn't already yield a terminal auth/quota failure.
        if direct_cls.is_none() {
            let model_to_test = chosen_model
                .clone()
                .unwrap_or_else(|| default_model_for_format(&api_format).to_string());
            chosen_model = Some(model_to_test.clone());
            let (infer_url, infer_body) =
                build_inference_probe(&base_url, &api_format, &model_to_test);
            let req = apply_format_auth(
                probe_client.http().post(&infer_url).json(&infer_body),
                &api_format,
                secret,
            );
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let body = resp.text().await.unwrap_or_default();
                    direct_status = Some(status);
                    direct_cls = Some(classify_probe_outcome(
                        Some(status),
                        &body,
                        Some(&vendor_hint),
                    ));
                }
                Err(err) => {
                    direct_status = None;
                    direct_cls = Some(classify_probe_outcome(
                        None,
                        &err.to_string(),
                        Some(&vendor_hint),
                    ));
                }
            }
        }
    }

    let mut final_cls = direct_cls.unwrap_or_else(|| {
        classify_probe_outcome(
            None,
            "no endpoint base_url available for direct probe",
            Some(&vendor_hint),
        )
    });
    let mut final_status = direct_status;
    let mut aether_checked = false;

    // 3. Authoritative Aether test-model verification when provider is active and direct probe is non-Alive.
    if provider_active && final_cls.verdict != KeyHealthVerdict::Alive {
        let model_for_aether = chosen_model
            .clone()
            .unwrap_or_else(|| default_model_for_format(&api_format).to_string());
        let test_body = json!({
            "provider_id": provider_id,
            "model": model_for_aether,
            "api_format": api_format,
            "api_key_ids": [key_id],
            "test_mode": "direct",
        });
        if let Ok(resp) = ctx.admin.test_provider_model(test_body).await {
            aether_checked = true;
            if resp.get("success").and_then(Value::as_bool) == Some(true) {
                final_cls = classify_probe_outcome(
                    Some(200),
                    r#"{"id":"aether-test-model-ok","choices":[{"message":{"content":"OK"}}]}"#,
                    Some(&vendor_hint),
                );
                final_status = Some(200);
                probe_source = format!("{probe_source}+aether_test_model_override_alive");
            } else if final_cls.verdict == KeyHealthVerdict::Uncertain {
                // If direct probe hit CF 1010 / timeout, let Aether's structured error refine the verdict.
                let aether_status = resp
                    .get("status_code")
                    .and_then(Value::as_u64)
                    .and_then(|c| u16::try_from(c).ok())
                    .or_else(|| {
                        resp.get("attempts")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                arr.iter().rev().find_map(|a| {
                                    a.get("status_code")
                                        .and_then(Value::as_u64)
                                        .and_then(|c| u16::try_from(c).ok())
                                })
                            })
                    });
                let aether_err = resp.get("error").map(|v| v.to_string()).unwrap_or_default();
                if aether_status.is_some() || !aether_err.is_empty() {
                    final_cls =
                        classify_probe_outcome(aether_status, &aether_err, Some(&vendor_hint));
                    final_status = aether_status;
                    probe_source = format!("{probe_source}+aether_test_model");
                }
            }
        }
    }

    DirectProbeResult {
        probe_source,
        status_code: final_status,
        classification: final_cls,
        tested_model: chosen_model,
        tested_format: Some(api_format),
        aether_test_model_checked: aether_checked,
    }
}

fn detect_official_balance_target(
    base_url: &str,
    provider_name: &str,
) -> Option<(&'static str, String)> {
    let parsed = Url::parse(base_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let origin = match parsed.port() {
        Some(p) => format!("{}://{}:{p}", parsed.scheme(), host),
        None => format!("{}://{}", parsed.scheme(), host),
    };
    let name_lower = provider_name.to_ascii_lowercase();

    if host.contains("deepseek.com") || (is_loopback_host(&host) && name_lower.contains("deepseek"))
    {
        return Some(("deepseek", format!("{origin}/user/balance")));
    }
    if host.contains("moonshot.cn")
        || host.contains("moonshot.ai")
        || (is_loopback_host(&host) && name_lower.contains("moonshot"))
    {
        return Some(("moonshot", format!("{origin}/v1/users/me/balance")));
    }
    if host.contains("openrouter.ai")
        || (is_loopback_host(&host) && name_lower.contains("openrouter"))
    {
        return Some(("openrouter", format!("{origin}/api/v1/auth/key")));
    }
    None
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}

fn build_models_url(base_url: &str, api_format: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let fmt = api_format.trim().to_ascii_lowercase();
    if fmt.contains("gemini") {
        return Some(format!("{trimmed}/models"));
    }
    if trimmed.ends_with("/v1") || trimmed.ends_with("/v4") || trimmed.ends_with("/api/v1") {
        Some(format!("{trimmed}/models"))
    } else {
        Some(format!("{trimmed}/v1/models"))
    }
}

fn build_inference_probe(base_url: &str, api_format: &str, model: &str) -> (String, Value) {
    let trimmed = base_url.trim().trim_end_matches('/');
    let fmt = api_format.trim().to_ascii_lowercase();
    let base_with_v1 = |suffix: &str| {
        if trimmed.ends_with("/v1")
            || trimmed.ends_with("/v4")
            || trimmed.ends_with("/v1beta")
            || trimmed.ends_with("/api/v1")
        {
            format!("{trimmed}{suffix}")
        } else {
            format!("{trimmed}/v1{suffix}")
        }
    };

    if fmt.contains("anthropic") || fmt == "messages" {
        (
            base_with_v1("/messages"),
            json!({
                "model": model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "hi"}],
                "stream": false
            }),
        )
    } else if fmt.contains("responses") {
        (
            base_with_v1("/responses"),
            json!({
                "model": model,
                "input": "hi",
                "max_output_tokens": 16,
                "stream": false
            }),
        )
    } else if fmt.contains("gemini") {
        let encoded_model = utf8_percent_encode(model, PATH_ENCODE_SET).to_string();
        let url = if trimmed.contains("/v1beta") {
            format!("{trimmed}/models/{encoded_model}:generateContent")
        } else {
            format!("{trimmed}/v1beta/models/{encoded_model}:generateContent")
        };
        (
            url,
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": { "maxOutputTokens": 1 }
            }),
        )
    } else {
        (
            base_with_v1("/chat/completions"),
            json!({
                "model": model,
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 1,
                "stream": false
            }),
        )
    }
}

fn apply_format_auth(
    req: reqwest::RequestBuilder,
    api_format: &str,
    secret: &str,
) -> reqwest::RequestBuilder {
    let fmt = api_format.trim().to_ascii_lowercase();
    if fmt.contains("anthropic") || fmt == "messages" {
        req.header("x-api-key", secret)
            .header("anthropic-version", "2023-06-01")
    } else if fmt.contains("gemini") {
        req.header("x-goog-api-key", secret)
    } else {
        req.bearer_auth(secret)
    }
}

fn extract_first_model_from_models_body(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    for key in ["data", "models"] {
        if let Some(arr) = parsed.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item
                    .get("id")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(id.strip_prefix("models/").unwrap_or(id).to_string());
                }
            }
        }
    }
    None
}

fn choose_probe_model(
    override_model: Option<&str>,
    key: &Value,
    provider_models: &[Value],
    _api_format: &str,
) -> Option<String> {
    if let Some(m) = override_model.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(m.to_string());
    }
    if let Some(first_allowed) = key
        .get("allowed_models")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find_map(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(first_allowed.to_string());
    }
    provider_models
        .iter()
        .filter(|m| m.get("is_active").and_then(Value::as_bool).unwrap_or(true))
        .find_map(|m| extract_str(m, &["model_id", "name", "id"]))
}

fn default_model_for_format(api_format: &str) -> &'static str {
    let fmt = api_format.trim().to_ascii_lowercase();
    if fmt.contains("anthropic") || fmt == "messages" {
        "claude-3-5-haiku-latest"
    } else if fmt.contains("gemini") {
        "gemini-2.0-flash"
    } else {
        "gpt-4o-mini"
    }
}

fn select_endpoint_for_key<'a>(endpoints: &'a [Value], key: &Value) -> Option<&'a Value> {
    let key_formats: BTreeSet<String> = key
        .get("api_formats")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();

    if !key_formats.is_empty() {
        if let Some(ep) = endpoints.iter().find(|ep| {
            ep.get("is_active").and_then(Value::as_bool).unwrap_or(true)
                && ep
                    .get("api_format")
                    .and_then(Value::as_str)
                    .is_some_and(|f| key_formats.contains(&f.trim().to_ascii_lowercase()))
        }) {
            return Some(ep);
        }
    }

    endpoints
        .iter()
        .find(|ep| ep.get("is_active").and_then(Value::as_bool).unwrap_or(true))
        .or_else(|| endpoints.first())
}

fn extract_revealed_secret(revealed: &Value) -> String {
    if let Some(k) = revealed
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return k.to_string();
    }
    if let Some(cfg) = revealed.get("auth_config") {
        if let Some(s) = cfg.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
        if !cfg.is_null() {
            return cfg.to_string();
        }
    }
    String::new()
}

fn is_key_unhealthy_candidate(key: &Value, min_failures: u64, max_health_score: f64) -> bool {
    if key
        .get("circuit_breaker_open")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    if key
        .get("consecutive_failures")
        .and_then(Value::as_u64)
        .is_some_and(|f| f >= min_failures)
    {
        return true;
    }
    if key
        .get("health_score")
        .and_then(Value::as_f64)
        .is_some_and(|score| score < max_health_score)
    {
        return true;
    }
    false
}

fn is_key_in_cooldown(key: &Value) -> bool {
    key.get("in_cooldown")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || key
            .get("cooldown_until")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || key
            .get("cooldown_remaining_secs")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > 0)
}

fn build_probe_client(ctx: &ToolContext, args: &Value) -> Result<ProbeClient, McpError> {
    let proxy_url = opt_str(args, "proxy_url").or_else(|| ctx.default_upstream_proxy.clone());
    let config = ProbeConfig {
        timeout: Duration::from_secs(15),
        proxy_url,
        ..ProbeConfig::default()
    };
    ProbeClient::new(config)
}

fn resolve_backup_dir(ctx: &ToolContext, args: &Value) -> PathBuf {
    if let Some(custom) = opt_str(args, "backup_dir") {
        return PathBuf::from(custom);
    }
    ctx.backup_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("aether-mcp-backups"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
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

fn extract_str(value: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(v) = value
            .get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(v.to_string());
        }
    }
    None
}

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(TriageQuotaAndHealthTool);
    registry.register(AuditDisabledEntitiesTool);
    registry.register(DedupeAndMergeProvidersTool);
}

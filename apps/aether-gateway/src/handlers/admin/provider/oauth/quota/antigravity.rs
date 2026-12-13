use super::shared::{
    build_provider_quota_execution_plan, build_quota_snapshot_payload, coerce_json_f64,
    coerce_json_string, execute_provider_quota_plan, extract_execution_error_message,
    force_provider_quota_redirects_disabled, merge_upstream_metadata,
    oauth_refresh_auto_removed_result, persist_provider_quota_refresh_state,
    persist_provider_quota_refresh_state_after_read, quota_key_auto_removed,
    quota_refresh_success_invalid_state, resolve_provider_quota_execution_timeouts,
    ProviderQuotaExecutionOutcome,
};
use crate::handlers::admin::request::{AdminAppState, AdminGatewayProviderTransportSnapshot};
use crate::GatewayError;
use aether_admin::provider::quota::{
    antigravity_oauth_invalid_reason, antigravity_oauth_recovery_metadata,
    parse_antigravity_quota_summary_response, parse_antigravity_usage_response,
};
use aether_admin::provider::redaction::admin_provider_metadata_bucket_safe_json;
use aether_contracts::ProxySnapshot;
use aether_data_contracts::repository::provider_catalog::{
    StoredProviderCatalogEndpoint, StoredProviderCatalogKey, StoredProviderCatalogProvider,
};
use aether_model_fetch::build_antigravity_load_code_assist_plan;
use aether_provider_pool::{
    build_antigravity_pool_quota_request, build_antigravity_pool_quota_summary_request,
    provider_pool_quota_window_is_exhausted, provider_pool_reset_deadline_unix_secs,
};
use aether_provider_transport::antigravity::{
    antigravity_account_observation_update, antigravity_entitlement_candidates,
    is_antigravity_entitlement_rejection, parse_antigravity_code_assist_response,
    retain_antigravity_model_quota, AntigravityCodeAssistInfo,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

async fn execute_antigravity_quota_plan(
    state: &AdminAppState<'_>,
    transport: &AdminGatewayProviderTransportSnapshot,
    authorization: (String, String),
    project_id: &str,
    tier: Option<&str>,
    identity_headers: BTreeMap<String, String>,
    proxy_override: Option<&ProxySnapshot>,
) -> Result<ProviderQuotaExecutionOutcome, GatewayError> {
    let proxy = match proxy_override {
        Some(proxy) => Some(proxy.clone()),
        None => {
            state
                .resolve_transport_proxy_snapshot_with_tunnel_affinity(transport)
                .await
        }
    };
    let timeouts = Some(resolve_provider_quota_execution_timeouts(
        state.resolve_transport_execution_timeouts(transport),
        proxy.as_ref(),
    ));
    let spec = build_antigravity_pool_quota_request(
        &transport.key.id,
        &transport.endpoint.base_url,
        authorization,
        project_id,
        tier,
        identity_headers,
    );
    let plan = build_provider_quota_execution_plan(
        transport,
        spec,
        proxy,
        state.resolve_transport_profile(transport),
        timeouts,
    );

    execute_provider_quota_plan(state, transport, plan, "antigravity").await
}

pub(crate) async fn fetch_antigravity_code_assist_full(
    state: &AdminAppState<'_>,
    transport: &AdminGatewayProviderTransportSnapshot,
    proxy_override: Option<&ProxySnapshot>,
) -> (Option<AntigravityCodeAssistInfo>, Option<serde_json::Value>) {
    let mut plan = match build_antigravity_load_code_assist_plan(state.app(), transport).await {
        Ok(plan) => plan,
        Err(error) => {
            warn!(error = %error, "Antigravity loadCodeAssist plan build failed");
            return (None, None);
        }
    };
    // 模型发现 builder 使用用户自定义显示名；额度执行器需要规范提供商类型校验源站。
    plan.provider_name = Some("antigravity".to_string());
    force_provider_quota_redirects_disabled(&mut plan.headers);

    let proxy = match proxy_override {
        Some(proxy) => Some(proxy.clone()),
        None => {
            state
                .resolve_transport_proxy_snapshot_with_tunnel_affinity(transport)
                .await
        }
    };
    if let Some(proxy) = proxy {
        plan.proxy = Some(proxy);
    }
    plan.timeouts = Some(resolve_provider_quota_execution_timeouts(
        state.resolve_transport_execution_timeouts(transport),
        plan.proxy.as_ref(),
    ));

    let outcome = match execute_provider_quota_plan(state, transport, plan, "antigravity").await {
        Ok(outcome) => outcome,
        Err(error) => {
            warn!(error = ?error, "Antigravity loadCodeAssist request failed");
            return (None, None);
        }
    };
    let result = match outcome {
        ProviderQuotaExecutionOutcome::Response(result) => result,
        ProviderQuotaExecutionOutcome::Failure(_) => {
            warn!("Antigravity loadCodeAssist execution failed");
            return (None, None);
        }
    };

    if result.status_code == 200 {
        let json_body = result.body.and_then(|body| body.json_body);
        let parsed = json_body
            .as_ref()
            .and_then(parse_antigravity_code_assist_response);
        (parsed, json_body)
    } else {
        warn!(
            status_code = result.status_code,
            "Antigravity loadCodeAssist returned a non-success status"
        );
        (None, None)
    }
}

pub(crate) async fn fetch_antigravity_code_assist_best_effort(
    state: &AdminAppState<'_>,
    transport: &AdminGatewayProviderTransportSnapshot,
    proxy_override: Option<&ProxySnapshot>,
) -> Option<AntigravityCodeAssistInfo> {
    fetch_antigravity_code_assist_full(state, transport, proxy_override)
        .await
        .0
}

async fn fetch_antigravity_quota_summary_best_effort(
    state: &AdminAppState<'_>,
    transport: &AdminGatewayProviderTransportSnapshot,
    authorization: (String, String),
    project_id: &str,
    identity_headers: BTreeMap<String, String>,
    proxy_override: Option<&ProxySnapshot>,
) -> Result<Option<serde_json::Value>, (String, serde_json::Value)> {
    let mut request_project_id = Some(project_id);

    loop {
        let proxy = match proxy_override {
            Some(proxy) => Some(proxy.clone()),
            None => {
                state
                    .resolve_transport_proxy_snapshot_with_tunnel_affinity(transport)
                    .await
            }
        };
        let timeouts = Some(resolve_provider_quota_execution_timeouts(
            state.resolve_transport_execution_timeouts(transport),
            proxy.as_ref(),
        ));
        let spec = build_antigravity_pool_quota_summary_request(
            &transport.key.id,
            &transport.endpoint.base_url,
            authorization.clone(),
            request_project_id,
            identity_headers.clone(),
        );
        let plan = build_provider_quota_execution_plan(
            transport,
            spec,
            proxy,
            state.resolve_transport_profile(transport),
            timeouts,
        );
        let outcome = match execute_provider_quota_plan(state, transport, plan, "antigravity").await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                warn!(error = ?error, "Antigravity grouped quota request failed");
                return Ok(None);
            }
        };
        let result = match outcome {
            ProviderQuotaExecutionOutcome::Response(result) => result,
            ProviderQuotaExecutionOutcome::Failure(detail) => {
                warn!(detail = %detail, "Antigravity grouped quota execution failed");
                return Ok(None);
            }
        };

        if result.status_code == 200 {
            return Ok(result
                .body
                .as_ref()
                .and_then(|body| body.json_body.as_ref())
                .and_then(parse_antigravity_quota_summary_response));
        }
        if result.status_code == 403 && request_project_id.is_some() {
            request_project_id = None;
            continue;
        }
        if result.status_code == 403 {
            let body = result
                .body
                .as_ref()
                .and_then(|body| body.json_body.as_ref());
            if let Some(reason) = antigravity_oauth_invalid_reason(403, body)
                .filter(|reason| reason.starts_with("[ACCOUNT_BLOCK]"))
            {
                return Err((reason, antigravity_oauth_recovery_metadata(body)));
            }
        }

        warn!(
            status_code = result.status_code,
            "Antigravity grouped quota request returned a non-success status"
        );
        return Ok(None);
    }
}

/// 完整摘要替换旧分组；只为身份相同、缺少观测的窗口保留禁用和未到期的耗尽事实。
pub(super) fn retain_unobserved_window_exclusions(
    incoming: &mut serde_json::Value,
    stored: &serde_json::Value,
) {
    if let (Some(observed_at), Some(previous), Some(models)) = (
        incoming["updated_at"].as_u64(),
        stored["quota_by_model"].as_object(),
        incoming
            .get_mut("quota_by_model")
            .and_then(serde_json::Value::as_object_mut),
    ) {
        for (model, entry) in models {
            if let (Some(entry), Some(old)) = (
                entry.as_object_mut(),
                previous.get(model).and_then(serde_json::Value::as_object),
            ) {
                retain_antigravity_model_quota(entry, old, observed_at);
            }
        }
    }
    let now = incoming["quota_groups_updated_at"]
        .as_u64()
        .or_else(|| incoming["updated_at"].as_u64());
    let observed_at = stored["quota_groups_updated_at"]
        .as_u64()
        .or_else(|| stored["updated_at"].as_u64());
    let (Some(groups), Some(stored_groups)) = (
        incoming
            .get_mut("quota_groups")
            .and_then(serde_json::Value::as_array_mut),
        stored["quota_groups"].as_array(),
    ) else {
        return;
    };
    for group in groups {
        let Some(group_key) = group["quota_group"].as_str() else {
            continue;
        };
        let Some(previous_group) = stored_groups
            .iter()
            .find(|old| old["quota_group"].as_str() == Some(group_key))
        else {
            continue;
        };
        let Some(previous) = previous_group["buckets"].as_array() else {
            continue;
        };
        if group.get("model_ids").is_none() && previous_group["model_ids"].is_array() {
            group["model_ids"] = previous_group["model_ids"].clone();
        }
        let Some(buckets) = group["buckets"].as_array_mut() else {
            continue;
        };
        for bucket in buckets {
            let (Some(id), Some(window)) =
                (bucket["bucket_id"].as_str(), bucket["window"].as_str())
            else {
                continue;
            };
            // 解析器为匿名桶生成的位置 ID 可能在下一份摘要中指向另一个桶。
            if id
                .strip_prefix("bucket-")
                .is_some_and(|n| n.parse::<usize>().is_ok())
            {
                continue;
            }
            let Some(old) = previous.iter().find(|old| {
                old["bucket_id"].as_str() == Some(id) && old["window"].as_str() == Some(window)
            }) else {
                continue;
            };
            if bucket.get("model_ids").is_none() && old["model_ids"].is_array() {
                bucket["model_ids"] = old["model_ids"].clone();
            }
            // 显式禁用或新用量优先；仅重新包含窗口不等于额度已经恢复。
            if bucket["is_included"] == false || bucket.get("remaining_fraction").is_some() {
                continue;
            }
            if old["disabled"] == true || old["is_included"] == false {
                if bucket.get("is_included").is_none() {
                    if old["disabled"] == true {
                        bucket["disabled"] = json!(true);
                    }
                    bucket["is_included"] = json!(false);
                    bucket["is_exhausted"] = json!(false);
                }
                continue;
            }
            let Some(old_window) = old
                .as_object()
                .filter(|w| provider_pool_quota_window_is_exhausted(w))
            else {
                continue;
            };
            // 缺失或无效重置时间不能延长旧限制；相对期限也必须锚定在原始观测上。
            let Some(deadline) = provider_pool_reset_deadline_unix_secs(old_window, observed_at)
                .filter(|deadline| now.is_some_and(|now| *deadline > now))
            else {
                continue;
            };
            bucket["is_included"] = json!(true);
            bucket["is_exhausted"] = json!(true);
            for field in ["remaining_fraction", "used_percent"] {
                if let Some(value) = old.get(field) {
                    bucket[field] = value.clone();
                }
            }
            bucket["reset_time"] = old
                .get("reset_time")
                .cloned()
                .unwrap_or_else(|| json!(deadline));
        }
    }
}

/// 刷新 Antigravity Key 额度与上游模型元数据；模型目录仅由显式导入操作写入。
pub(crate) async fn refresh_antigravity_provider_quota_locally(
    state: &AdminAppState<'_>,
    provider: &StoredProviderCatalogProvider,
    endpoint: &StoredProviderCatalogEndpoint,
    keys: Vec<StoredProviderCatalogKey>,
    proxy_override: Option<ProxySnapshot>,
) -> Result<Option<serde_json::Value>, GatewayError> {
    let mut results = Vec::new();
    let mut success_count = 0usize;
    let mut failed_count = 0usize;
    let mut auto_removed_count = 0usize;

    for key in keys {
        let mut transport = match state
            .read_provider_transport_snapshot(&provider.id, &endpoint.id, &key.id)
            .await?
        {
            Some(transport) => transport,
            None => {
                failed_count += 1;
                results.push(json!({
                    "key_id": key.id,
                    "key_name": key.name,
                    "status": "error",
                    "message": "Provider transport snapshot unavailable",
                }));
                continue;
            }
        };

        let authorization = match state.resolve_local_oauth_header_auth(&transport).await? {
            Some(auth) => auth,
            _ => {
                if quota_key_auto_removed(state, &key.id).await? {
                    auto_removed_count += 1;
                    results.push(oauth_refresh_auto_removed_result(&key));
                    continue;
                }
                failed_count += 1;
                results.push(json!({
                    "key_id": key.id,
                    "key_name": key.name,
                    "status": "error",
                    "message": "缺少 OAuth 认证信息，请先授权/刷新 Token",
                }));
                continue;
            }
        };

        let now_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
            .unwrap_or(0);

        let account_info =
            fetch_antigravity_code_assist_best_effort(state, &transport, proxy_override.as_ref())
                .await;

        // 成功时写权威套餐/原始 ID（未知则写入显式 null 以清除失效套餐）；失败保留旧观察并记录失败状态。
        let observation_update =
            antigravity_account_observation_update(account_info.as_ref(), now_unix_secs);
        transport.key.upstream_metadata = Some(merge_upstream_metadata(
            transport.key.upstream_metadata.as_ref(),
            &observation_update,
        ));

        let identity = state.resolve_local_antigravity_identity_headers(&transport);
        let Some((project_id, identity_headers)) = identity else {
            failed_count += 1;
            let oauth_invalid_at_unix_secs = key.oauth_invalid_at_unix_secs;
            let oauth_invalid_reason = key.oauth_invalid_reason.clone();

            // 即使缺少 project_id，也必须持久化成功获取的套餐信息及查询状态；写入失败必须报错。
            if !persist_provider_quota_refresh_state(
                state,
                &key.id,
                Some(&observation_update),
                oauth_invalid_at_unix_secs,
                oauth_invalid_reason,
                None,
            )
            .await?
            {
                results.push(json!({
                    "key_id": key.id,
                    "key_name": key.name,
                    "status": "error",
                    "message": "Key 状态写入失败",
                }));
                continue;
            }

            let mut payload = serde_json::Map::new();
            payload.insert("key_id".to_string(), json!(key.id));
            payload.insert("key_name".to_string(), json!(key.name));
            payload.insert("status".to_string(), json!("error"));
            payload.insert(
                "message".to_string(),
                json!("缺少 Antigravity project_id，loadCodeAssist 未返回可用项目信息"),
            );
            if let Some(metadata) = transport
                .key
                .upstream_metadata
                .as_ref()
                .and_then(|value| value.get("antigravity"))
            {
                payload.insert(
                    "metadata".to_string(),
                    admin_provider_metadata_bucket_safe_json("antigravity", Some(metadata)),
                );
            }
            results.push(serde_json::Value::Object(payload));
            continue;
        };

        // 在真实上游额度请求前捕获当前精确模型事实；成功后仅清理仍为同一观察的
        // 正向模型。失败、CAS 冲突或凭据替换都不会清理。
        let expected_credential_fence = state
            .app()
            .capture_provider_transport_credential_fence(&transport)
            .await?;
        let captured_quota =
            crate::orchestration::capture_antigravity_model_quota_refresh(state.app(), &transport)
                .await?;

        // 按 raw paid tier -> raw current tier -> None 逐级尝试；仅在明确的权益拒绝时降级重试。
        let candidates =
            antigravity_entitlement_candidates(transport.key.upstream_metadata.as_ref());
        let mut final_result = None;

        for (idx, candidate_tier) in candidates.iter().enumerate() {
            let outcome = execute_antigravity_quota_plan(
                state,
                &transport,
                authorization.clone(),
                &project_id,
                candidate_tier.as_deref(),
                identity_headers.clone(),
                proxy_override.as_ref(),
            )
            .await?;

            let res = match outcome {
                ProviderQuotaExecutionOutcome::Response(res) => res,
                ProviderQuotaExecutionOutcome::Failure(_) => {
                    final_result = None;
                    break;
                }
            };

            if res.status_code == 200 {
                final_result = Some(res);
                break;
            }

            let is_last = idx + 1 == candidates.len();
            let body_json = res
                .body
                .as_ref()
                .and_then(|body| body.json_body.as_ref())
                .unwrap_or(&serde_json::Value::Null);

            if !is_last && is_antigravity_entitlement_rejection(res.status_code, body_json) {
                warn!(
                    status_code = res.status_code,
                    tier = ?candidate_tier,
                    "Antigravity fetchAvailableModels entitlement rejected, falling back to next candidate"
                );
                continue;
            }

            final_result = Some(res);
            break;
        }
        let result = final_result;

        // 失败或无有效额度不能证明认证恢复；仅成功解析模型额度后清理旧认证错误。
        let mut oauth_invalid_at_unix_secs = key.oauth_invalid_at_unix_secs;
        let mut oauth_invalid_reason = key.oauth_invalid_reason.clone();
        let mut status = "error".to_string();
        let mut message = None::<String>;
        let mut quota_metadata = None::<serde_json::Value>;
        let mut invalid_account = None;

        let status_code = result.as_ref().map(|result| result.status_code);
        if status_code == Some(200) {
            if let Some(body_json) = result
                .as_ref()
                .and_then(|result| result.body.as_ref())
                .and_then(|body| body.json_body.as_ref())
            {
                if let Some(mut metadata) =
                    parse_antigravity_usage_response(body_json, now_unix_secs)
                {
                    if let Some(metadata) = metadata.as_object_mut() {
                        metadata.insert("project_id".to_string(), json!(project_id));
                    }
                    match fetch_antigravity_quota_summary_best_effort(
                        state,
                        &transport,
                        authorization,
                        &project_id,
                        identity_headers,
                        proxy_override.as_ref(),
                    )
                    .await
                    {
                        Ok(groups) => {
                            if let (Some(groups), Some(metadata)) =
                                (groups, metadata.as_object_mut())
                            {
                                metadata.insert("quota_groups".to_string(), groups);
                                metadata.insert(
                                    "quota_groups_updated_at".to_string(),
                                    json!(now_unix_secs),
                                );
                            } else {
                                message =
                                    Some("仅刷新了模型额度，未获取到分组额度摘要".to_string());
                            }
                            status = "success".to_string();
                            (oauth_invalid_at_unix_secs, oauth_invalid_reason) =
                                quota_refresh_success_invalid_state(&key);
                        }
                        Err((reason, recovery)) => {
                            message = Some(format!("retrieveUserQuotaSummary: {reason}"));
                            invalid_account = Some((reason, Some(recovery)));
                        }
                    }
                    quota_metadata = Some(json!({ "antigravity": metadata }));
                } else {
                    status = "no_metadata".to_string();
                    message = Some("响应中未包含配额信息".to_string());
                }
            } else {
                status = "no_metadata".to_string();
                message = Some("响应中未包含配额信息".to_string());
            }
        } else {
            message = Some(match status_code {
                Some(code) => format!("fetchAvailableModels 返回状态码 {code}"),
                None => "fetchAvailableModels 请求执行失败".to_string(),
            });
            let body = result
                .as_ref()
                .and_then(|result| result.body.as_ref())
                .and_then(|body| body.json_body.as_ref());
            if let Some(reason) =
                status_code.and_then(|code| antigravity_oauth_invalid_reason(code, body))
            {
                let recovery = reason
                    .starts_with("[ACCOUNT_BLOCK]")
                    .then(|| antigravity_oauth_recovery_metadata(body));
                invalid_account = Some((reason, recovery));
            }
        }
        if let Some((reason, recovery)) = invalid_account {
            // 已有账号封锁优先于短期 Token 失败，避免自动续期抹掉人工验证要求。
            if !key
                .oauth_invalid_reason
                .as_deref()
                .is_some_and(|value| value.starts_with("[ACCOUNT_BLOCK]"))
            {
                if let Some(recovery) = recovery {
                    quota_metadata =
                        Some(merge_upstream_metadata(quota_metadata.as_ref(), &recovery));
                }
                oauth_invalid_at_unix_secs = Some(now_unix_secs);
                oauth_invalid_reason = Some(reason);
            }
        }

        // 构造仅包含本次更新的 metadata patch，由持久化层负责合并至全局 metadata。
        let mut metadata_update = quota_metadata;
        if let Some(obs_obj) = observation_update
            .get("antigravity")
            .and_then(serde_json::Value::as_object)
        {
            let mut anti = metadata_update
                .as_mut()
                .and_then(|v| v.get_mut("antigravity"))
                .and_then(serde_json::Value::as_object_mut);
            if let Some(anti) = anti.as_mut() {
                for (k, v) in obs_obj {
                    if !anti.contains_key(k) {
                        anti.insert(k.clone(), v.clone());
                    }
                }
            } else {
                metadata_update = Some(observation_update.clone());
            }
        }
        // 页面直接应用本次刷新结果，若账号查询失败需在返回 payload 中保留未能更新的旧套餐。
        if account_info.is_none() {
            if let Some(tier) = transport
                .key
                .upstream_metadata
                .as_ref()
                .and_then(|m| m.pointer("/antigravity/subscription_tier"))
            {
                if let Some(anti) = metadata_update
                    .as_mut()
                    .and_then(|v| v.get_mut("antigravity"))
                    .and_then(serde_json::Value::as_object_mut)
                {
                    if !anti.contains_key("subscription_tier") {
                        anti.insert("subscription_tier".to_string(), tier.clone());
                    }
                }
            }
        }
        let Some(mut persisted) = persist_provider_quota_refresh_state_after_read(
            state,
            &key.id,
            metadata_update.as_ref(),
            oauth_invalid_at_unix_secs,
            oauth_invalid_reason,
            None,
            expected_credential_fence.as_ref(),
            std::future::ready(()),
        )
        .await?
        else {
            failed_count += 1;
            results.push(json!({
                "key_id": key.id,
                "key_name": key.name,
                "status": "error",
                "message": "Key 状态写入失败",
            }));
            continue;
        };

        if status == "success" {
            if let Some(incoming) = metadata_update.as_ref().and_then(|m| m.get("antigravity")) {
                crate::handlers::admin::provider::shared::quota_recovery::recover_oauth_quota_hold(
                    state,
                    &key,
                    "antigravity",
                    now_unix_secs,
                    incoming,
                )
                .await?;
            }
            // Only positive exact models from this persisted refresh clear facts,
            // and only when the captured observation is still byte-identical.
            if let Some(captured) = captured_quota.as_ref() {
                if let Err(err) = crate::orchestration::reconcile_antigravity_model_quota_refresh(
                    state.app(),
                    captured,
                    metadata_update.as_ref(),
                )
                .await
                {
                    warn!(
                        key_id = %key.id,
                        error = ?err,
                        "Antigravity quota refresh could not reconcile scoped model facts"
                    );
                }
            }
            // 仅已落库的模型额度更新重算候选；失败和套餐观察不恢复账号，亲和映射保持不变。
            state.app().invalidate_provider_quota_candidate_caches();
            success_count += 1;
        } else {
            failed_count += 1;
        }

        let mut payload = serde_json::Map::new();
        payload.insert("key_id".to_string(), json!(key.id));
        payload.insert("key_name".to_string(), json!(key.name));
        payload.insert("status".to_string(), json!(status));
        if let Some(message) = message {
            payload.insert("message".to_string(), json!(message));
        }
        // 回填与调度一致的模型、分组及原观测时间；恢复逻辑只消费上方本次新观测。
        if status == "success" {
            if let (Some(incoming), Some(saved)) = (
                metadata_update
                    .as_mut()
                    .and_then(|m| m.get_mut("antigravity")),
                persisted
                    .upstream_metadata
                    .as_mut()
                    .and_then(|m| m.get_mut("antigravity")),
            ) {
                for field in ["quota_by_model", "quota_groups", "quota_groups_updated_at"] {
                    if let Some(value) = saved.get_mut(field) {
                        incoming[field] = value.take();
                    }
                }
            }
        }
        if let Some(metadata) = metadata_update
            .as_ref()
            .and_then(|value| value.get("antigravity"))
        {
            payload.insert(
                "metadata".to_string(),
                admin_provider_metadata_bucket_safe_json("antigravity", Some(metadata)),
            );
        }
        let quota_snapshot = if status == "success" {
            persisted
                .status_snapshot
                .as_mut()
                .and_then(|s| s.get_mut("quota"))
                .map(serde_json::Value::take)
        } else {
            build_quota_snapshot_payload(
                "antigravity",
                key.status_snapshot.as_ref(),
                metadata_update.as_ref(),
            )
        };
        if let Some(quota_snapshot) = quota_snapshot {
            payload.insert("quota_snapshot".to_string(), quota_snapshot);
        }
        results.push(serde_json::Value::Object(payload));
    }

    Ok(Some(json!({
        "success": success_count,
        "failed": failed_count,
        "total": results.len(),
        "results": results,
        "message": format!("已处理 {} 个 Key", results.len()),
        "auto_removed": auto_removed_count,
    })))
}

#[cfg(test)]
mod tests {
    use super::super::shared::persist_credential_fenced_provider_quota_refresh_state;
    use super::*;
    use crate::data::GatewayDataState;
    use crate::AppState;
    use aether_data::repository::provider_catalog::InMemoryProviderCatalogReadRepository;
    use aether_data_contracts::repository::provider_catalog::{
        StoredProviderCatalogEndpoint, StoredProviderCatalogKey, StoredProviderCatalogProvider,
    };
    use serde_json::json;
    use std::sync::Arc;

    fn refresh_test_state(
        metadata: serde_json::Value,
    ) -> (
        AppState,
        StoredProviderCatalogProvider,
        StoredProviderCatalogEndpoint,
        StoredProviderCatalogKey,
    ) {
        let provider = StoredProviderCatalogProvider::new(
            "provider-ant".to_string(),
            "Antigravity".to_string(),
            None,
            "antigravity".to_string(),
        )
        .expect("provider should build");

        let endpoint = StoredProviderCatalogEndpoint::new(
            "endpoint-ant".to_string(),
            "provider-ant".to_string(),
            "gemini:generate_content".to_string(),
            None,
            None,
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://127.0.0.1:9".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build");

        let encrypted_auth_config = aether_crypto::encrypt_python_fernet_plaintext(
            aether_crypto::DEVELOPMENT_ENCRYPTION_KEY,
            r#"{
                "client_version":"1.18.4",
                "session_id":"session-ant-1"
            }"#,
        )
        .expect("auth config ciphertext should build");

        let mut key = StoredProviderCatalogKey::new(
            "key-ant-missing-proj".to_string(),
            provider.id.clone(),
            "default".to_string(),
            "oauth".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(json!(["gemini:generate_content"])),
            aether_crypto::encrypt_python_fernet_plaintext(
                aether_crypto::DEVELOPMENT_ENCRYPTION_KEY,
                "ya29.ant-token",
            )
            .expect("api key ciphertext should build"),
            Some(encrypted_auth_config),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build");

        key.upstream_metadata = Some(json!({"antigravity": metadata}));

        let repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
            vec![provider.clone()],
            vec![endpoint.clone()],
            vec![key.clone()],
        ));
        let data =
            GatewayDataState::with_provider_catalog_repository_for_tests(Arc::clone(&repository))
                .with_cached_provider_catalog_reader_for_tests(Arc::clone(&repository))
                .with_encryption_key_for_tests(aether_crypto::DEVELOPMENT_ENCRYPTION_KEY);
        let app = AppState::new()
            .expect("app should build")
            .with_execution_runtime_override_base_url("http://127.0.0.1:9")
            .with_data_state_for_tests(data);
        (app, provider, endpoint, key)
    }

    #[tokio::test]
    async fn refresh_antigravity_missing_project_persists_observation_and_returns_error() {
        let (app, provider, endpoint, key) = refresh_test_state(json!({
            "subscription_tier": "pro",
            "paid_tier_id": "g1-pro-tier",
        }));
        let admin_state = AdminAppState::new(&app);

        let result = refresh_antigravity_provider_quota_locally(
            &admin_state,
            &provider,
            &endpoint,
            vec![key.clone()],
            None,
        )
        .await
        .expect("refresh should execute");

        assert!(result.is_some());
        let res = result.unwrap();
        assert_eq!(res["failed"], json!(1));
        assert_eq!(res["results"][0]["status"], json!("error"));

        let updated_keys = app
            .read_provider_catalog_keys_by_ids(&["key-ant-missing-proj".to_string()])
            .await
            .expect("read should succeed");
        let meta = updated_keys[0].upstream_metadata.as_ref().unwrap();
        assert_eq!(
            meta.pointer("/antigravity/account_info_status"),
            Some(&json!("error"))
        );
        assert_eq!(
            meta.pointer("/antigravity/subscription_tier"),
            Some(&json!("pro"))
        );
    }

    #[test]
    fn antigravity_partial_windows_retain_only_live_matching_exhaustion() {
        let stored = json!({
            "quota_groups_updated_at":100,
            "quota_by_model":{"exact":{"remaining_fraction":0.0, "reset_time":500}},
            "quota_groups":parse_antigravity_quota_summary_response(&json!({"groups":[
                {"groupId":"opaque", "modelIds":["exact"], "buckets":[
                    {"bucketId":"short", "window":"5h", "remainingFraction":0.0, "resetTime":250},
                    {"bucketId":"long", "window":"weekly", "remainingFraction":0.0, "resetTime":500}
                ]},
                {"groupId":"removed", "buckets":[{"bucketId":"long", "window":"weekly", "disabled":true}]}
            ]})).unwrap()
        });
        let mut next = json!({
            "updated_at":200,
            "quota_by_model":{"exact":{}, "other":{}},
            "quota_groups_updated_at":200,
            "quota_groups":parse_antigravity_quota_summary_response(&json!({"groups":[
                {"groupId":"opaque", "buckets":[
                    {"bucketId":"long", "window":"weekly", "isIncluded":true},
                    {"bucketId":"short", "window":"5h"}
                ]}
            ]})).unwrap()
        });
        retain_unobserved_window_exclusions(&mut next, &stored);
        assert_eq!(
            next["quota_by_model"]["exact"],
            stored["quota_by_model"]["exact"]
        );
        assert!(next["quota_by_model"]["other"]
            .get("remaining_fraction")
            .is_none());
        let groups = &next["quota_groups"];
        assert_eq!(groups.as_array().unwrap().len(), 1);
        assert_eq!(groups[0]["model_ids"], json!(["exact"]));
        let buckets = &groups[0]["buckets"];
        assert_eq!(buckets[0]["reset_time"], 500);
        assert_eq!(buckets[0]["remaining_fraction"], 0.0);
        assert_eq!(buckets[1]["reset_time"], 250);
        assert_eq!(buckets[1]["is_exhausted"], true);

        let mut recovered = json!({
            "quota_groups_updated_at":250,
            "quota_groups":parse_antigravity_quota_summary_response(&json!({"groups":[
                {"groupId":"opaque", "buckets":[
                    {"bucketId":"long", "window":"weekly", "remainingFraction":0.6},
                    {"bucketId":"short", "window":"5h"}
                ]}
            ]})).unwrap()
        });
        retain_unobserved_window_exclusions(&mut recovered, &next);
        let buckets = &recovered["quota_groups"][0]["buckets"];
        assert_eq!(buckets[0]["remaining_fraction"], 0.6);
        assert_eq!(buckets[0]["is_exhausted"], false);
        assert!(buckets[1].get("is_exhausted").is_none());
    }

    #[tokio::test]
    async fn refresh_antigravity_grouped_quota_replaces_only_observed_window_states() {
        let initial = parse_antigravity_quota_summary_response(&json!({"groups": [
            {"groupId":"gemini", "buckets":[
                {"bucketId":"short", "window":"5h", "is_disabled":true, "remainingFraction":0.4,
                 "resetTime":"2030-01-01T00:00:00Z"},
                {"bucketId":"long", "window":"weekly", "is_included":false},
                {"bucketId":"retired", "window":"weekly", "disabled":true}
            ]}
        ]}))
        .unwrap();
        let (app, provider, endpoint, key) = refresh_test_state(json!({
            "quota_groups": initial, "quota_groups_updated_at": 100
        }));
        let state = AdminAppState::new(&app);
        let transport = state
            .read_provider_transport_snapshot(&provider.id, &endpoint.id, &key.id)
            .await
            .unwrap()
            .unwrap();
        let fence = app
            .capture_provider_transport_credential_fence(&transport)
            .await
            .unwrap()
            .unwrap();
        let models = json!({"models":{"gemini-pro":{"quotaInfo":{"remainingFraction":0.65}}}});
        let mut patch =
            json!({"antigravity": parse_antigravity_usage_response(&models, 200).unwrap()});
        assert!(persist_credential_fenced_provider_quota_refresh_state(
            &state,
            &key.id,
            Some(&patch),
            None,
            None,
            None,
            &fence
        )
        .await
        .unwrap());
        let read = || app.list_provider_catalog_keys_by_ids_strong(std::slice::from_ref(&key.id));
        let saved = read()
            .await
            .unwrap()
            .pop()
            .unwrap()
            .upstream_metadata
            .unwrap();
        assert_eq!(saved["antigravity"]["quota_groups"], initial);
        assert_eq!(saved["antigravity"]["quota_groups_updated_at"], 100);

        patch["antigravity"]["quota_groups"] =
            parse_antigravity_quota_summary_response(&json!({"groups": [
                {"groupId":"gemini", "buckets":[
                    {"bucketId":"short", "window":"5h"},
                    {"bucketId":"long", "window":"weekly", "remainingFraction":0.8,
                     "resetTime":"2031-01-01T00:00:00Z"}
                ]},
                {"groupId":"3p", "buckets":[{"bucketId":"short", "window":"5h"}]}
            ]}))
            .unwrap();
        patch["antigravity"]["quota_groups_updated_at"] = json!(200);
        assert!(persist_credential_fenced_provider_quota_refresh_state(
            &state,
            &key.id,
            Some(&patch),
            None,
            None,
            None,
            &fence
        )
        .await
        .unwrap());
        let saved = read()
            .await
            .unwrap()
            .pop()
            .unwrap()
            .upstream_metadata
            .unwrap();
        let metadata = &saved["antigravity"];
        let groups = &metadata["quota_groups"];
        assert_eq!(
            groups[0]["buckets"],
            json!([
                {"bucket_id":"short", "window":"5h", "disabled":true, "is_included":false, "is_exhausted":false},
                {"bucket_id":"long", "window":"weekly", "remaining_fraction":0.8, "used_percent":(1.0 - 0.8) * 100.0,
                 "reset_time":"2031-01-01T00:00:00Z", "is_included":true, "is_exhausted":false}
            ])
        );
        assert_eq!(
            groups[1]["buckets"][0],
            json!({"bucket_id":"short", "window":"5h"})
        );
        assert_eq!(metadata["quota_groups_updated_at"], 200);
        assert_eq!(
            metadata["quota_by_model"]["gemini-pro"]["remaining_fraction"],
            0.65
        );
    }
}

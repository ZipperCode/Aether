use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use aether_data_contracts::repository::global_models::{
    StoredAdminGlobalModel, StoredAdminProviderModel,
};
use aether_data_contracts::repository::provider_catalog::{
    ProviderCatalogUpstreamMetadataNamespaceUpdate, StoredProviderCatalogEndpoint,
    StoredProviderCatalogModelFetchCandidate, StoredProviderCatalogProvider,
};
use aether_model_fetch::{
    aggregate_models_for_cache, apply_model_filters, ensure_discovered_global_models,
    fetch_models_from_transports_for_management, global_model_matches_allowed_models,
    json_string_list, load_codex_image_models, model_catalog_upstream_metadata,
    model_fetch_interval_minutes, model_fetch_startup_delay_seconds, model_fetch_startup_enabled,
    pool_auto_publish_discovered_models_enabled, preset_models_for_provider,
    provider_model_matches_discovered_model, reconcile_provider_model_whitelist_availability,
    selected_models_fetch_endpoints_for_api_formats, supplement_codex_management_models,
    sync_provider_model_discovery_associations, sync_provider_model_whitelist_associations,
    sync_single_global_model_provider_association, upstream_metadata_namespace_updates,
    ModelFetchAssociationStore, ModelFetchRunSummary, CODEX_IMAGE_API_FORMAT,
};
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use crate::{AppState, GatewayError};

pub(crate) mod state;

use self::state::ModelFetchRuntimeState;

#[derive(Debug, Clone)]
struct SelectedFetchTarget {
    provider: StoredProviderCatalogProvider,
    auto_publish_discovered_models: bool,
    key: StoredProviderCatalogModelFetchCandidate,
    endpoints: Vec<StoredProviderCatalogEndpoint>,
    capability_endpoints: Arc<Vec<StoredProviderCatalogEndpoint>>,
    image_models: Arc<Vec<Value>>,
}

pub(crate) fn spawn_model_fetch_worker(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !state.has_provider_catalog_data_reader() || !state.has_provider_catalog_data_writer() {
        return None;
    }

    Some(crate::task_runtime::spawn_singleton_worker(
        state,
        crate::task_runtime::TASK_KEY_MODEL_FETCH_WORKER,
        |state| async move {
            if model_fetch_startup_enabled() {
                if let Err(err) = run_startup_model_fetch_cycle(&state).await {
                    warn!(
                        error = %safe_model_fetch_error(&err.clone().into_message()),
                        "gateway model fetch startup failed"
                    );
                }
            } else {
                info!("gateway model fetch startup disabled");
            }

            let base_interval =
                Duration::from_secs(model_fetch_interval_minutes().saturating_mul(60));
            let mut interval = tokio::time::interval(base_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                interval.tick().await;
                if base_interval >= Duration::from_secs(5) {
                    let jitter = crate::orchestration::periodic_refresh_jitter(
                        crate::orchestration::random_jitter_sample(),
                        base_interval,
                    );
                    if !jitter.is_zero() {
                        tokio::time::sleep(jitter).await;
                    }
                }
                if let Err(err) = run_model_fetch_cycle(&state, "tick").await {
                    warn!(
                        error = %safe_model_fetch_error(&err.clone().into_message()),
                        "gateway model fetch tick failed"
                    );
                }
            }
        },
    ))
}

pub(crate) async fn perform_model_fetch_once(
    state: &AppState,
) -> Result<ModelFetchRunSummary, GatewayError> {
    perform_model_fetch_once_with_state(state).await
}

pub(crate) async fn perform_model_fetch_for_key(
    state: &AppState,
    provider_id: &str,
    key_id: &str,
) -> Result<ModelFetchRunSummary, GatewayError> {
    let key_ids = BTreeSet::from([key_id.to_string()]);
    perform_model_fetch_for_keys_with_state(state, provider_id, &key_ids).await
}

pub(crate) async fn perform_model_fetch_for_keys(
    state: &AppState,
    provider_id: &str,
    key_ids: &BTreeSet<String>,
) -> Result<ModelFetchRunSummary, GatewayError> {
    perform_model_fetch_for_keys_with_state(state, provider_id, key_ids).await
}

pub(crate) async fn sync_global_model_provider_associations(
    state: &AppState,
    global_model_id: &str,
) -> Result<(), GatewayError> {
    if !state.has_provider_catalog_data_reader()
        || !state.has_global_model_data_reader()
        || !state.has_global_model_data_writer()
    {
        return Ok(());
    }

    let Some(global_model) = state.get_admin_global_model_by_id(global_model_id).await? else {
        return Ok(());
    };
    if !global_model.is_active {
        return Ok(());
    }

    let providers = state.list_provider_catalog_providers(true).await?;
    if providers.is_empty() {
        return Ok(());
    }
    let provider_ids = providers
        .iter()
        .map(|provider| provider.id.clone())
        .collect::<Vec<_>>();
    let active_provider_ids = provider_ids.iter().cloned().collect::<BTreeSet<_>>();
    let mut endpoints_by_provider = BTreeMap::<String, Vec<StoredProviderCatalogEndpoint>>::new();
    for endpoint in state
        .list_provider_catalog_endpoints_by_provider_ids(&provider_ids)
        .await?
    {
        endpoints_by_provider
            .entry(endpoint.provider_id.clone())
            .or_default()
            .push(endpoint);
    }
    let mut linked_models_by_provider = BTreeMap::<String, Vec<StoredAdminProviderModel>>::new();
    for model in state
        .list_admin_provider_models_by_global_model_id(global_model_id)
        .await?
    {
        linked_models_by_provider
            .entry(model.provider_id.clone())
            .or_default()
            .push(model);
    }

    let mut keys_by_provider =
        BTreeMap::<String, Vec<StoredProviderCatalogModelFetchCandidate>>::new();
    for key in state
        .list_model_fetch_candidates_by_provider_ids(&provider_ids)
        .await
        .map_err(GatewayError::Internal)?
        .into_iter()
        .filter(|key| key.is_active && active_provider_ids.contains(&key.provider_id))
    {
        keys_by_provider
            .entry(key.provider_id.clone())
            .or_default()
            .push(key);
    }

    let targets = providers
        .into_iter()
        .filter_map(|provider| {
            let active_keys = keys_by_provider.remove(&provider.id).unwrap_or_default();
            let mut allowed_models = BTreeSet::new();
            let mut matching_keys = Vec::new();
            for key in &active_keys {
                let key_allowed_models = json_string_list(key.allowed_models.as_ref());
                if global_model_matches_allowed_models(
                    &global_model.name,
                    global_model.config.as_ref(),
                    &key_allowed_models,
                ) {
                    matching_keys.push(key.clone());
                }
                allowed_models.extend(key_allowed_models);
            }
            let linked_models = linked_models_by_provider
                .remove(&provider.id)
                .unwrap_or_default();
            let should_sync = !linked_models.is_empty() || !matching_keys.is_empty();
            if !should_sync {
                return None;
            }
            let endpoints = endpoints_by_provider
                .remove(&provider.id)
                .unwrap_or_default();
            let allow_unbound_models = endpoints.is_empty();
            Some((
                provider,
                endpoints,
                active_keys,
                matching_keys,
                linked_models,
                allowed_models.into_iter().collect::<Vec<_>>(),
                allow_unbound_models,
            ))
        })
        .collect::<Vec<_>>();

    let global_model_ref = &global_model;
    let results = stream::iter(targets.into_iter().map(
        |(
            provider,
            endpoints,
            active_keys,
            matching_keys,
            linked_models,
            allowed_models,
            allow_unbound_models,
        )| async move {
            let discovered_models = resolve_global_model_sync_discovered_models(
                state,
                &provider,
                global_model_ref,
                &endpoints,
                &active_keys,
                &matching_keys,
                &linked_models,
            )
            .await;
            sync_single_global_model_provider_association(
                state,
                &provider.id,
                global_model_ref,
                &allowed_models,
                &discovered_models,
                allow_unbound_models,
            )
            .await
        },
    ))
    .buffer_unordered(8)
    .collect::<Vec<_>>()
    .await;
    for result in results {
        result.map_err(GatewayError::Internal)?;
    }
    Ok(())
}

async fn resolve_global_model_sync_discovered_models(
    state: &AppState,
    provider: &StoredProviderCatalogProvider,
    global_model: &StoredAdminGlobalModel,
    endpoints: &[StoredProviderCatalogEndpoint],
    active_keys: &[StoredProviderCatalogModelFetchCandidate],
    matching_keys: &[StoredProviderCatalogModelFetchCandidate],
    linked_models: &[StoredAdminProviderModel],
) -> Vec<Value> {
    let active_endpoints = endpoints
        .iter()
        .filter(|endpoint| endpoint.is_active)
        .collect::<Vec<_>>();
    if active_endpoints.is_empty() {
        return Vec::new();
    }
    let active_endpoint_ids = active_endpoints
        .iter()
        .map(|endpoint| endpoint.id.as_str())
        .collect::<BTreeSet<_>>();

    // 1. 优先复用已有上游发现缓存中的精确 Endpoint 证据；大号池下已覆盖全部激活 Endpoint 时提前短路。
    let cache_keys = if matching_keys.is_empty() {
        active_keys
    } else {
        matching_keys
    };
    let mut matched_cached_models = Vec::new();
    let mut covered_endpoint_ids = BTreeSet::<String>::new();
    for key in cache_keys {
        let cache_key = format!("upstream_models:{}:{}", provider.id, key.id);
        let Some(raw) = state
            .runtime_state()
            .kv_get(&cache_key)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        let Ok(models) = serde_json::from_str::<Vec<Value>>(&raw) else {
            continue;
        };
        for item in models {
            let Some(model_id) = item.get("id").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if model_id.is_empty() {
                continue;
            }
            let matches_target = global_model_matches_allowed_models(
                &global_model.name,
                global_model.config.as_ref(),
                &[model_id.to_string()],
            ) || linked_models
                .iter()
                .any(|model| provider_model_matches_discovered_model(model, model_id));
            if !matches_target {
                continue;
            }
            let valid_endpoint_ids = json_string_list(item.get("endpoint_ids"))
                .into_iter()
                .filter(|endpoint_id| active_endpoint_ids.contains(endpoint_id.as_str()))
                .collect::<Vec<_>>();
            if valid_endpoint_ids.is_empty() {
                continue;
            }
            covered_endpoint_ids.extend(valid_endpoint_ids.iter().cloned());
            let mut filtered_item = item;
            if let Some(object) = filtered_item.as_object_mut() {
                object.insert("endpoint_ids".to_string(), json!(valid_endpoint_ids));
            }
            matched_cached_models.push(filtered_item);
        }
        if covered_endpoint_ids.len() >= active_endpoint_ids.len() {
            break;
        }
    }
    if !matched_cached_models.is_empty() {
        return aggregate_models_for_cache(&matched_cached_models);
    }

    // 2. 缓存缺失/冷启动时，仅对 DB 中 allowed_models 已证明上游支持的 Provider 做无歧义本地推导。
    if matching_keys.is_empty() {
        return Vec::new();
    }

    if provider.provider_type.trim().eq_ignore_ascii_case("codex")
        && matching_keys.iter().any(|key| {
            key.upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_models"))
                .and_then(|catalog| catalog.get("cards"))
                .and_then(Value::as_object)
                .is_some_and(|cards| {
                    let card_ids = cards.keys().cloned().collect::<Vec<_>>();
                    global_model_matches_allowed_models(
                        &global_model.name,
                        global_model.config.as_ref(),
                        &card_ids,
                    )
                })
        })
    {
        let responses_endpoint_ids = active_endpoints
            .iter()
            .filter(|endpoint| {
                crate::ai_serving::normalize_api_format_alias(&endpoint.api_format)
                    == "openai:responses"
            })
            .map(|endpoint| endpoint.id.clone())
            .collect::<Vec<_>>();
        if !responses_endpoint_ids.is_empty() {
            return vec![json!({
                "id": global_model.name,
                "endpoint_ids": responses_endpoint_ids,
            })];
        }
    }

    let key_allowed_endpoints = active_endpoints
        .iter()
        .copied()
        .filter(|endpoint| {
            matching_keys.iter().any(|key| {
                let key_formats = json_string_list(key.api_formats.as_ref());
                key_formats.is_empty()
                    || key_formats.iter().any(|format| {
                        crate::ai_serving::api_format_permission_covers(
                            format,
                            &endpoint.api_format,
                        )
                    })
            })
        })
        .collect::<Vec<_>>();
    if key_allowed_endpoints.is_empty() {
        return Vec::new();
    }

    let declared_families = crate::model_metadata::global_model_declared_families(
        global_model.config.as_ref(),
        global_model.supported_capabilities.as_ref(),
    );
    let inferred_endpoints = match declared_families {
        crate::model_metadata::DeclaredModelFamilies::Invalid => return Vec::new(),
        crate::model_metadata::DeclaredModelFamilies::Valid(_) => {
            let matched = key_allowed_endpoints
                .into_iter()
                .filter(|endpoint| declared_families.supports_api_format(&endpoint.api_format))
                .collect::<Vec<_>>();
            let distinct_formats = matched
                .iter()
                .map(|endpoint| crate::ai_serving::normalize_api_format_alias(&endpoint.api_format))
                .collect::<BTreeSet<_>>();
            if distinct_formats.len() == 1 {
                matched
            } else {
                Vec::new()
            }
        }
        crate::model_metadata::DeclaredModelFamilies::Absent => {
            if key_allowed_endpoints.len() == 1 {
                key_allowed_endpoints
            } else {
                Vec::new()
            }
        }
    };
    if inferred_endpoints.is_empty() {
        return Vec::new();
    }

    vec![json!({
        "id": global_model.name,
        "endpoint_ids": inferred_endpoints
            .into_iter()
            .map(|endpoint| endpoint.id.clone())
            .collect::<Vec<_>>(),
    })]
}

async fn perform_model_fetch_once_with_state<S>(
    state: &S,
) -> Result<ModelFetchRunSummary, GatewayError>
where
    S: ModelFetchRuntimeState + ?Sized,
{
    let targets = collect_fetch_targets(state, None, None).await?;
    execute_fetch_targets(state, targets, true, false).await
}

async fn perform_model_fetch_for_keys_with_state<S>(
    state: &S,
    provider_id: &str,
    key_ids: &BTreeSet<String>,
) -> Result<ModelFetchRunSummary, GatewayError>
where
    S: ModelFetchRuntimeState + ?Sized,
{
    let targets = collect_fetch_targets(state, Some(provider_id), Some(key_ids)).await?;
    execute_fetch_targets(state, targets, false, false).await
}

async fn collect_fetch_targets<S>(
    state: &S,
    provider_id_filter: Option<&str>,
    key_id_filter: Option<&BTreeSet<String>>,
) -> Result<Vec<SelectedFetchTarget>, GatewayError>
where
    S: ModelFetchRuntimeState + ?Sized,
{
    if !state.has_provider_catalog_data_reader() || !state.has_provider_catalog_data_writer() {
        return Ok(Vec::new());
    }

    let providers = state
        .list_provider_catalog_providers_for_model_fetch(true)
        .await?
        .into_iter()
        .filter(|provider| provider_id_filter.is_none_or(|provider_id| provider.id == provider_id))
        .collect::<Vec<_>>();
    if providers.is_empty() {
        return Ok(Vec::new());
    }

    let provider_ids = providers
        .iter()
        .map(|provider| provider.id.clone())
        .collect::<Vec<_>>();
    let mut endpoints_by_provider = HashMap::<String, Vec<StoredProviderCatalogEndpoint>>::new();
    for endpoint in state
        .list_provider_catalog_endpoints_for_model_fetch(&provider_ids)
        .await?
    {
        endpoints_by_provider
            .entry(endpoint.provider_id.clone())
            .or_default()
            .push(endpoint);
    }
    let mut keys_by_provider =
        HashMap::<String, Vec<StoredProviderCatalogModelFetchCandidate>>::new();
    for key in <S as ModelFetchAssociationStore>::list_model_fetch_candidates_by_provider_ids(
        state,
        &provider_ids,
    )
    .await
    .map_err(GatewayError::Internal)?
    {
        keys_by_provider
            .entry(key.provider_id.clone())
            .or_default()
            .push(key);
    }

    let mut targets = Vec::new();
    for provider in providers {
        let endpoints = endpoints_by_provider
            .remove(&provider.id)
            .unwrap_or_default()
            .into_iter()
            .map(sanitize_model_fetch_endpoint)
            .collect::<Vec<_>>();
        let keys = keys_by_provider.remove(&provider.id).unwrap_or_default();
        let auto_publish_discovered_models = provider.is_active
            && pool_auto_publish_discovered_models_enabled(provider.config.as_ref());
        let provider = sanitize_model_fetch_provider(provider);
        // 图片配置与准确绑定按 Provider 读取一次，所有 Key 共用，不读取完整 Key 列表。
        let image_models = Arc::new(
            load_codex_image_models(state, &provider, &endpoints)
                .await
                .map_err(GatewayError::Internal)?,
        );
        let capability_endpoints = Arc::new(endpoints);
        for key in keys {
            if key_id_filter.is_some_and(|key_ids| !key_ids.contains(&key.id)) {
                continue;
            }
            if !key.is_active || !key.auto_fetch_models {
                continue;
            }
            let selected_endpoints = selected_models_fetch_endpoints_for_api_formats(
                &capability_endpoints,
                key.api_formats.as_ref(),
            );
            targets.push(SelectedFetchTarget {
                provider: provider.clone(),
                auto_publish_discovered_models,
                key,
                endpoints: selected_endpoints,
                capability_endpoints: Arc::clone(&capability_endpoints),
                image_models: Arc::clone(&image_models),
            });
        }
    }
    Ok(targets)
}

/// 旧 Codex OAuth 账号没有真实目录时无法服务，先补抓，再延迟处理普通刷新目标。
/// 复用自动抓取目标筛选，绝不绕过账号开关，也不在请求路径触发远端调用。
async fn run_startup_model_fetch_cycle<S>(state: &S) -> Result<(), GatewayError>
where
    S: ModelFetchRuntimeState + ?Sized,
{
    let targets = collect_fetch_targets(state, None, None).await?;
    execute_fetch_targets(state, targets, true, true).await?;
    Ok(())
}

fn target_needs_codex_catalog(target: &SelectedFetchTarget) -> bool {
    target
        .provider
        .provider_type
        .trim()
        .eq_ignore_ascii_case("codex")
        && target.key.auth_type.trim().eq_ignore_ascii_case("oauth")
        && !crate::provider_transport::codex_oauth_model_catalog_ready(
            target.key.upstream_metadata.as_ref(),
        )
        && target.endpoints.iter().any(|endpoint| {
            crate::ai_serving::api_format_alias_matches(&endpoint.api_format, "openai:responses")
                || crate::ai_serving::api_format_alias_matches(
                    &endpoint.api_format,
                    "openai:responses:compact",
                )
                || crate::ai_serving::api_format_alias_matches(
                    &endpoint.api_format,
                    "openai:search",
                )
        })
}

/// Keep only non-secret provider metadata in a background fetch target.  The
/// authoritative transport snapshot is reopened by ID immediately before a
/// request, so carrying stored proxy/config JSON here would needlessly retain
/// credentials and could expose malformed historical values to later stages.
fn sanitize_model_fetch_provider(
    mut provider: StoredProviderCatalogProvider,
) -> StoredProviderCatalogProvider {
    provider.proxy = None;
    provider.config = None;
    provider
}

/// Endpoint selection needs only activity, format, and identity.  Clear
/// transport rules/proxy data because those are reloaded from the snapshot
/// just before execution.
fn sanitize_model_fetch_endpoint(
    mut endpoint: StoredProviderCatalogEndpoint,
) -> StoredProviderCatalogEndpoint {
    endpoint.header_rules = None;
    endpoint.body_rules = None;
    endpoint.config = None;
    endpoint.format_acceptance_config = None;
    endpoint.proxy = None;
    endpoint
}

/// 顺序执行本轮抓取目标，并将 Provider 全量白名单可用性核对合并为每个成功 Provider 一次。
async fn execute_fetch_targets<S>(
    state: &S,
    mut targets: Vec<SelectedFetchTarget>,
    reconcile_automatic_bindings: bool,
    startup: bool,
) -> Result<ModelFetchRunSummary, GatewayError>
where
    S: ModelFetchRuntimeState + ?Sized,
{
    let mut summary = ModelFetchRunSummary {
        attempted: targets.len(),
        succeeded: 0,
        failed: 0,
        skipped: 0,
    };
    let mut discovered_models_by_provider = BTreeMap::<String, Vec<Value>>::new();
    let mut provider_fetch_authority = BTreeMap::<String, (bool, BTreeSet<String>)>::new();
    let mut provider_failed_endpoint_ids = BTreeMap::<String, BTreeSet<String>>::new();
    let mut successful_provider_ids = BTreeSet::new();
    if startup {
        // 稳定分组保留原顺序，并在同一轮汇总全部账号，避免分批覆盖 Provider 模型集合。
        targets.sort_by_key(|target| !target_needs_codex_catalog(target));
    }
    let mut startup_delay_pending = startup;
    for target in targets {
        if startup_delay_pending && !target_needs_codex_catalog(&target) {
            startup_delay_pending = false;
            let delay = model_fetch_startup_delay_seconds();
            if delay > 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
        }
        let target_endpoint_ids = target
            .endpoints
            .iter()
            .map(|endpoint| endpoint.id.clone())
            .collect::<BTreeSet<_>>();
        let outcome = fetch_and_persist_key_models(state, &target).await?;
        match outcome.disposition {
            KeyFetchDisposition::Succeeded => {
                summary.succeeded += 1;
                successful_provider_ids.insert(target.provider.id.clone());
            }
            KeyFetchDisposition::Failed => summary.failed += 1,
            KeyFetchDisposition::Skipped => summary.skipped += 1,
        }
        if reconcile_automatic_bindings && outcome.disposition == KeyFetchDisposition::Succeeded {
            discovered_models_by_provider
                .entry(target.provider.id.clone())
                .or_default()
                .extend(outcome.discovered_models);
            let authority = provider_fetch_authority
                .entry(target.provider.id.clone())
                .or_default();
            if outcome.used_preset_catalog {
                authority.0 = true;
            } else {
                let successful_endpoint_ids = outcome
                    .successful_endpoint_ids
                    .into_iter()
                    .collect::<BTreeSet<_>>();
                authority.1.extend(successful_endpoint_ids.iter().cloned());
                provider_failed_endpoint_ids
                    .entry(target.provider.id.clone())
                    .or_default()
                    .extend(
                        target_endpoint_ids
                            .difference(&successful_endpoint_ids)
                            .cloned(),
                    );
            }
        } else if reconcile_automatic_bindings {
            provider_failed_endpoint_ids
                .entry(target.provider.id.clone())
                .or_default()
                .extend(target_endpoint_ids);
        }
    }
    for provider_id in &successful_provider_ids {
        reconcile_provider_model_whitelist_availability(state, provider_id)
            .await
            .map_err(GatewayError::Internal)?;
    }
    if reconcile_automatic_bindings {
        for (provider_id, models) in discovered_models_by_provider {
            let models = aggregate_models_for_cache(&models);
            let (has_preset_results, authoritative_endpoint_ids) = provider_fetch_authority
                .get(&provider_id)
                .cloned()
                .unwrap_or_default();
            let failed_endpoint_ids = provider_failed_endpoint_ids
                .get(&provider_id)
                .cloned()
                .unwrap_or_default();
            let authoritative_endpoint_ids = authoritative_endpoint_ids
                .difference(&failed_endpoint_ids)
                .cloned()
                .collect::<Vec<_>>();
            let replace_automatic_bindings =
                !authoritative_endpoint_ids.is_empty() && !has_preset_results;
            sync_provider_model_discovery_associations(
                state,
                &provider_id,
                &[],
                &models,
                false,
                replace_automatic_bindings,
                &authoritative_endpoint_ids,
            )
            .await
            .map_err(GatewayError::Internal)?;
        }
    }
    Ok(summary)
}

async fn run_model_fetch_cycle<S>(state: &S, phase: &'static str) -> Result<(), GatewayError>
where
    S: ModelFetchRuntimeState + ?Sized,
{
    let summary = perform_model_fetch_once_with_state(state).await?;
    if summary.attempted == 0 {
        debug!(phase, "gateway model fetch found no eligible keys");
        return Ok(());
    }

    info!(
        phase,
        attempted = summary.attempted,
        succeeded = summary.succeeded,
        failed = summary.failed,
        skipped = summary.skipped,
        "gateway model fetch cycle completed"
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyFetchDisposition {
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Debug)]
struct KeyFetchOutcome {
    disposition: KeyFetchDisposition,
    discovered_models: Vec<Value>,
    used_preset_catalog: bool,
    successful_endpoint_ids: Vec<String>,
}

impl KeyFetchOutcome {
    fn without_models(disposition: KeyFetchDisposition) -> Self {
        Self {
            disposition,
            discovered_models: Vec::new(),
            used_preset_catalog: false,
            successful_endpoint_ids: Vec::new(),
        }
    }
}

/// 抓取并持久化单个 Key 的模型，同时仅同步该次发现直接产生的模型关联与 Endpoint 绑定。
async fn fetch_and_persist_key_models(
    state: &(impl ModelFetchRuntimeState + ?Sized),
    target: &SelectedFetchTarget,
) -> Result<KeyFetchOutcome, GatewayError> {
    let now_unix_secs = now_unix_secs();
    if target.endpoints.is_empty() {
        if let Some(mut models) = preset_models_for_provider(&target.provider.provider_type) {
            let mut auth_config = None;
            let key_formats = json_string_list(target.key.api_formats.as_ref());
            if target
                .provider
                .provider_type
                .trim()
                .eq_ignore_ascii_case("codex")
                && target.key.auth_type.trim().eq_ignore_ascii_case("oauth")
                && (key_formats.is_empty()
                    || key_formats.iter().any(|format| {
                        crate::ai_serving::api_format_permission_covers(
                            format,
                            CODEX_IMAGE_API_FORMAT,
                        )
                    }))
                && crate::provider_transport::provider_plan_tier_from_metadata(
                    &target.provider.provider_type,
                    target.key.upstream_metadata.as_ref(),
                    None,
                )
                .is_none()
            {
                // 只有图片配置且未刷新套餐时，读取当前 Key 的一个图片传输身份；不请求上游。
                if let Some(endpoint_id) = target
                    .image_models
                    .iter()
                    .flat_map(|model| json_string_list(model.get("endpoint_ids")))
                    .next()
                {
                    let transport = match state
                        .read_provider_transport_snapshot(
                            &target.provider.id,
                            &endpoint_id,
                            &target.key.id,
                        )
                        .await
                    {
                        Ok(transport) => transport,
                        Err(error) if is_nonfatal_legacy_credential_error(&error) => {
                            warn!(provider_id = %target.provider.id, key_id = %target.key.id,
                                reason = "invalid_stored_credential", "Codex 图片目录跳过无效凭据");
                            return Ok(KeyFetchOutcome::without_models(
                                KeyFetchDisposition::Skipped,
                            ));
                        }
                        Err(error) => return Err(error),
                    };
                    auth_config = transport.and_then(|transport| {
                        transport
                            .key
                            .decrypted_auth_config
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    });
                }
            }
            let provider_endpoints = state
                .list_provider_catalog_endpoints_by_provider_ids(std::slice::from_ref(
                    &target.provider.id,
                ))
                .await?;
            attach_model_endpoint_ids(&mut models, &provider_endpoints);
            // 预设路径的 codex_models 元数据只能来自原始预设卡；本地图片补全必须
            // 在元数据形成之后进行，避免把补全卡写回 Codex 目录元数据。
            let upstream_metadata =
                model_catalog_upstream_metadata(&target.provider.provider_type, &models);
            supplement_target_codex_models(target, &mut models, false, auth_config.as_ref());
            let fetched_model_ids = models
                .iter()
                .filter_map(|model| model.get("id"))
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>();
            let include_patterns = json_string_list(target.key.model_include_patterns.as_ref());
            let exclude_patterns = json_string_list(target.key.model_exclude_patterns.as_ref());
            let filtered_models = apply_model_filters(
                &fetched_model_ids,
                json_string_list(target.key.locked_models.as_ref()),
                include_patterns.clone(),
                exclude_patterns.clone(),
            );
            persist_key_fetch_success(
                state,
                &target.key,
                now_unix_secs,
                &filtered_models,
                upstream_metadata.as_ref(),
            )
            .await?;
            state
                .write_upstream_models_cache(&target.provider.id, &target.key.id, &models)
                .await;
            sync_provider_model_discovery_associations(
                state,
                &target.provider.id,
                &filtered_models,
                &models,
                true,
                false,
                &[],
            )
            .await
            .map_err(GatewayError::Internal)?;
            return Ok(KeyFetchOutcome {
                disposition: KeyFetchDisposition::Succeeded,
                discovered_models: models,
                used_preset_catalog: true,
                successful_endpoint_ids: Vec::new(),
            });
        }
        persist_key_fetch_failure(
            state,
            &target.key,
            now_unix_secs,
            "No supported endpoint for Rust models fetch".to_string(),
        )
        .await?;
        return Ok(KeyFetchOutcome::without_models(
            KeyFetchDisposition::Skipped,
        ));
    }

    let mut transports = Vec::new();
    let mut skipped_invalid_credential = false;
    for endpoint in &target.endpoints {
        match state
            .read_provider_transport_snapshot(&target.provider.id, &endpoint.id, &target.key.id)
            .await
        {
            Ok(Some(transport)) => transports.push(transport),
            Ok(None) => {
                warn!(
                    provider_id = %target.provider.id,
                    endpoint_id = %endpoint.id,
                    key_id = %target.key.id,
                    "gateway model fetch transport snapshot unavailable"
                );
            }
            Err(error) if is_nonfatal_legacy_credential_error(&error) => {
                skipped_invalid_credential = true;
                warn!(
                    event_name = "model_fetch_skipped_invalid_credential",
                    log_type = "ops",
                    provider_id = %target.provider.id,
                    endpoint_id = %endpoint.id,
                    key_id = %target.key.id,
                    reason = "invalid_stored_credential",
                    "gateway skipped model fetch for an invalid stored credential"
                );
            }
            Err(error) => return Err(error),
        }
    }

    // A malformed legacy credential is isolated to its key. Do not turn it
    // into a cycle-wide failure (or rewrite the row merely to record a fetch
    // error), and let other eligible keys continue through the worker.
    if transports.is_empty() && skipped_invalid_credential {
        return Ok(KeyFetchOutcome::without_models(
            KeyFetchDisposition::Skipped,
        ));
    }

    if transports.is_empty() {
        persist_key_fetch_failure(
            state,
            &target.key,
            now_unix_secs,
            "Provider transport snapshot unavailable".to_string(),
        )
        .await?;
        return Ok(KeyFetchOutcome::without_models(
            KeyFetchDisposition::Skipped,
        ));
    }

    let codex_client_version = if target
        .provider
        .provider_type
        .trim()
        .eq_ignore_ascii_case("codex")
    {
        state
            .read_recent_codex_catalog_client_version(&target.provider.id, &target.key.id)
            .await
    } else {
        None
    };
    // The actual same-key transport that will perform this request; capture
    // rejects a credential replacement between materialization and capture.
    let serving_transport = transports.iter().find(|transport| {
        transport
            .provider
            .provider_type
            .trim()
            .eq_ignore_ascii_case("antigravity")
            && transport.key.id == target.key.id
    });
    // Capture the scoped runtime model-quota facts immediately before the
    // upstream request; a positive persisted refresh later restores only this
    // captured subset. Non-Antigravity providers never reach this call.
    let quota_refresh_capture = if target
        .provider
        .provider_type
        .trim()
        .eq_ignore_ascii_case("antigravity")
    {
        match serving_transport {
            Some(transport) => match state
                .capture_antigravity_model_quota_refresh(transport)
                .await
            {
                Ok(capture) => capture,
                Err(error) if is_nonfatal_legacy_credential_error(&error) => {
                    warn!(
                        provider_id = %target.provider.id,
                        key_id = %target.key.id,
                        reason = "invalid_stored_credential",
                        "gateway model fetch skipped runtime quota capture for an invalid stored credential"
                    );
                    None
                }
                Err(error) => return Err(error),
            },
            None => None,
        }
    } else {
        None
    };
    let result = match fetch_models_from_transports_for_management(
        state,
        &transports,
        codex_client_version.as_deref(),
    )
    .await
    {
        Ok(result) => result,
        Err(err) => {
            let safe_error = safe_model_fetch_error(&err);
            persist_key_fetch_failure(state, &target.key, now_unix_secs, safe_error.clone())
                .await?;
            warn!(
                provider_id = %target.provider.id,
                key_id = %target.key.id,
                error = %safe_error,
                "gateway model fetch failed"
            );
            return Ok(KeyFetchOutcome::without_models(KeyFetchDisposition::Failed));
        }
    };

    if !result.has_success {
        let error = if result.errors.is_empty() {
            "Upstream models fetch failed".to_string()
        } else {
            result.errors.join("; ")
        };
        let safe_error = safe_model_fetch_error(&error);
        if let Some(observation_patch) = result
            .upstream_metadata
            .as_ref()
            .filter(|metadata| metadata.get("antigravity").is_some())
        {
            state
                .persist_antigravity_account_observation(
                    &target.key.id,
                    observation_patch,
                    now_unix_secs,
                )
                .await?;
        }
        persist_key_fetch_failure(state, &target.key, now_unix_secs, safe_error.clone()).await?;
        warn!(
            provider_id = %target.provider.id,
            key_id = %target.key.id,
            error = %safe_error,
            "gateway model fetch failed"
        );
        return Ok(KeyFetchOutcome::without_models(KeyFetchDisposition::Failed));
    }

    // 版本化 Codex 卡片保留在专用动态目录中；旧缓存与自动绑定消费带 Endpoint
    // 投影的兼容模型，避免把内部绑定字段写回不透明上游卡片。
    let true_fetched_model_ids = result.fetched_model_ids.clone();
    let true_discovered_models = result.legacy_models.clone();
    let mut association_models = result.legacy_models;
    let used_preset_catalog = result.used_preset_catalog;
    let successful_endpoint_ids = result.successful_endpoint_ids;
    if used_preset_catalog {
        let provider_endpoints = state
            .list_provider_catalog_endpoints_by_provider_ids(std::slice::from_ref(
                &target.provider.id,
            ))
            .await?;
        attach_model_endpoint_ids(&mut association_models, &provider_endpoints);
    }
    // 已选 transport 才解析认证套餐；轻量扫描不携带凭据，原生目录保持未补全状态。
    let auth_config = transports.first().and_then(|transport| {
        transport
            .key
            .decrypted_auth_config
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    });
    supplement_target_codex_models(
        target,
        &mut association_models,
        result.native_codex_catalog,
        auth_config.as_ref(),
    );
    let fetched_model_ids = if target
        .provider
        .provider_type
        .trim()
        .eq_ignore_ascii_case("codex")
    {
        association_models
            .iter()
            .filter_map(|model| model.get("id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>()
    } else {
        result.fetched_model_ids
    };
    let include_patterns = json_string_list(target.key.model_include_patterns.as_ref());
    let exclude_patterns = json_string_list(target.key.model_exclude_patterns.as_ref());
    let filtered_models = apply_model_filters(
        &fetched_model_ids,
        json_string_list(target.key.locked_models.as_ref()),
        include_patterns.clone(),
        exclude_patterns.clone(),
    );
    persist_key_fetch_success(
        state,
        &target.key,
        now_unix_secs,
        &filtered_models,
        result.upstream_metadata.as_ref(),
    )
    .await?;
    // Only an actual successful fetch reconciles, and only the byte-identical
    // capture taken before this request. Failures above never reach this point.
    if let Some(capture) = quota_refresh_capture.as_ref() {
        if let Err(error) = state
            .reconcile_antigravity_model_quota_refresh(capture, result.upstream_metadata.as_ref())
            .await
        {
            warn!(
                provider_id = %target.provider.id,
                key_id = %target.key.id,
                error = ?error,
                "gateway model fetch failed to reconcile positive runtime model quota refresh"
            );
        }
    }
    state
        .write_upstream_models_cache(&target.provider.id, &target.key.id, &association_models)
        .await;
    if target.auto_publish_discovered_models && target.provider.is_active && !used_preset_catalog {
        let discovered_filtered_models = apply_model_filters(
            &true_fetched_model_ids,
            Vec::new(),
            include_patterns,
            exclude_patterns,
        );
        let default_tiered_pricing =
            aether_admin::provider::models_write::default_admin_import_tiered_pricing();
        ensure_discovered_global_models(
            state,
            &target.provider.id,
            &discovered_filtered_models,
            &true_discovered_models,
            Some(&default_tiered_pricing),
        )
        .await
        .map_err(GatewayError::Internal)?;
    }
    sync_provider_model_discovery_associations(
        state,
        &target.provider.id,
        &filtered_models,
        &association_models,
        false,
        false,
        &[],
    )
    .await
    .map_err(GatewayError::Internal)?;
    Ok(KeyFetchOutcome {
        disposition: KeyFetchDisposition::Succeeded,
        discovered_models: association_models,
        used_preset_catalog,
        successful_endpoint_ids,
    })
}

fn attach_model_endpoint_ids(models: &mut [Value], endpoints: &[StoredProviderCatalogEndpoint]) {
    for model in models {
        if !json_string_list(model.get("endpoint_ids")).is_empty() {
            continue;
        }
        let formats = json_string_list(model.get("api_formats"))
            .into_iter()
            .map(|format| crate::ai_serving::normalize_api_format_alias(&format))
            .collect::<BTreeSet<_>>();
        if formats.is_empty() {
            continue;
        }
        let mut endpoint_ids = json_string_list(model.get("endpoint_ids"))
            .into_iter()
            .collect::<BTreeSet<_>>();
        endpoint_ids.extend(
            endpoints
                .iter()
                .filter(|endpoint| {
                    formats.contains(&crate::ai_serving::normalize_api_format_alias(
                        &endpoint.api_format,
                    ))
                })
                .map(|endpoint| endpoint.id.clone()),
        );
        if let Some(object) = model.as_object_mut() {
            object.insert("endpoint_ids".to_string(), json!(endpoint_ids));
        }
    }
}

/// 后台发现与管理查询共用能力投影，套餐判断不替代原有过滤或额度准入。
fn supplement_target_codex_models(
    target: &SelectedFetchTarget,
    models: &mut Vec<Value>,
    native_catalog: bool,
    auth_config: Option<&Value>,
) {
    if !target
        .provider
        .provider_type
        .trim()
        .eq_ignore_ascii_case("codex")
    {
        return;
    }
    let reason = crate::provider_transport::codex_oauth_capability_skip_reason(
        &target.provider.provider_type,
        &target.key.auth_type,
        CODEX_IMAGE_API_FORMAT,
        target.key.upstream_metadata.as_ref(),
        auth_config,
    );
    if let Some(reason) = reason {
        debug!(provider_id = %target.provider.id, key_id = %target.key.id, reason,
            "Codex 图片发现受套餐限制");
    }
    supplement_codex_management_models(
        models,
        &target.capability_endpoints,
        target.key.api_formats.as_ref(),
        if reason.is_none() {
            target.image_models.as_slice()
        } else {
            &[]
        },
        native_catalog,
    );
}

async fn persist_key_fetch_failure(
    state: &(impl ModelFetchRuntimeState + ?Sized),
    key: &StoredProviderCatalogModelFetchCandidate,
    now_unix_secs: u64,
    error: String,
) -> Result<(), GatewayError> {
    let safe_error = safe_model_fetch_error(&error);
    state
        .update_provider_catalog_key_model_fetch_state(
            &key.id,
            key.allowed_models.as_ref(),
            Some(now_unix_secs),
            Some(&safe_error),
            Some(now_unix_secs),
        )
        .await?;
    Ok(())
}

pub(crate) fn safe_model_fetch_error(error: &str) -> String {
    let trimmed = error.trim();
    match trimmed {
        "No supported endpoint for Rust models fetch"
        | "Provider transport snapshot unavailable" => return trimmed.to_string(),
        _ => {}
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(status) = model_fetch_error_http_status(&lower) {
        return match status {
            401 => "Upstream models fetch authentication failed (status 401)".to_string(),
            403 => "Upstream models fetch authorization failed (status 403)".to_string(),
            404 => "Upstream models fetch endpoint not found (status 404)".to_string(),
            408 => "Upstream models fetch timed out (status 408)".to_string(),
            429 => "Upstream models fetch rate limited (status 429)".to_string(),
            _ => format!("Upstream models fetch failed (status {status})"),
        };
    }
    if lower.contains("unauthorized")
        || lower.contains("authentication failed")
        || lower.contains("invalid api key")
        || lower.contains("invalid token")
    {
        return "Upstream models fetch authentication failed".to_string();
    }
    if lower.contains("forbidden") || lower.contains("authorization failed") {
        return "Upstream models fetch authorization failed".to_string();
    }
    if lower.contains("rate limit") || lower.contains("too many requests") {
        return "Upstream models fetch rate limited".to_string();
    }
    if lower.contains("timeout") || lower.contains("timed out") {
        return "Upstream models fetch timed out".to_string();
    }
    if lower.contains("missing api key")
        || lower.contains("missing access token")
        || (lower.contains("requires") && lower.contains("auth"))
    {
        return "Provider credentials unavailable for models fetch".to_string();
    }
    if lower.contains("private_key")
        || lower.contains("auth_config")
        || lower.contains("configuration")
    {
        return "Provider models fetch configuration is invalid".to_string();
    }
    if lower.contains("response body")
        || lower.contains("json")
        || lower.contains("malformed")
        || lower.contains("parse")
        || lower.contains("no models")
        || lower.contains("invalid response")
    {
        return "Upstream models fetch response was invalid".to_string();
    }
    if lower.contains("connect")
        || lower.contains("connection")
        || lower.contains("network")
        || lower.contains("dns")
        || lower.contains("tls")
        || lower.contains("certificate")
    {
        return "Upstream models fetch connection failed".to_string();
    }
    "Upstream models fetch failed".to_string()
}

/// Credential decoding failures from old catalog rows are isolated by the
/// background model-fetch worker. Normal request/admin paths remain fail
/// closed; this predicate only controls whether one maintenance item may be
/// skipped without aborting the whole cycle.
fn is_nonfatal_legacy_credential_error(error: &GatewayError) -> bool {
    let GatewayError::Internal(message) = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    // Missing encryption configuration is an operational failure and must
    // remain fail-closed.  Only errors that identify a stored field or a
    // malformed legacy ciphertext are safe to isolate to one key.
    if message.contains("encryption key is not configured") {
        return false;
    }
    message.contains("provider_api_keys.api_key")
        || message.contains("provider_api_keys.auth_config")
        || message.contains("stored provider proxy credentials cannot be decrypted")
        || message.contains("stored endpoint proxy credentials cannot be decrypted")
        || message.contains("stored key proxy credentials cannot be decrypted")
        || message.contains("stored provider proxy changed during credential migration")
        || message.contains("stored endpoint proxy changed during credential migration")
        || message.contains("stored key changed during credential migration")
        || message.contains("stored provider proxy credential migration did not stabilize")
        || message.contains("stored endpoint proxy credential migration did not stabilize")
        || message.contains("stored key proxy credential migration did not stabilize")
        || message.contains("legacy provider catalog credential")
        || message.contains("provider catalog credential is not an authenticated ciphertext")
        || message.contains("provider catalog credential contains reserved framing")
        || message.contains("provider catalog credential authentication failed")
        || message.contains("provider catalog credential envelope")
}

fn model_fetch_error_http_status(error: &str) -> Option<u16> {
    [
        "http ",
        "status ",
        "status=",
        "status:",
        "status_code=",
        "status_code:",
    ]
    .into_iter()
    .find_map(|marker| {
        let suffix = error.split_once(marker)?.1.trim_start();
        let digits = suffix
            .bytes()
            .take_while(u8::is_ascii_digit)
            .take(3)
            .collect::<Vec<_>>();
        (digits.len() == 3)
            .then(|| std::str::from_utf8(&digits).ok()?.parse::<u16>().ok())
            .flatten()
            .filter(|status| (400..600).contains(status))
    })
}

async fn persist_key_fetch_success(
    state: &(impl ModelFetchRuntimeState + ?Sized),
    key: &StoredProviderCatalogModelFetchCandidate,
    now_unix_secs: u64,
    allowed_models: &[String],
    upstream_metadata: Option<&Value>,
) -> Result<(), GatewayError> {
    // 自动获取成功后的空列表表示上游当前没有模型，不能降级成“不限模型”。
    let allowed_models = json!(allowed_models);
    let upstream_metadata_updates = upstream_metadata
        .map(|upstream_metadata| {
            upstream_metadata_namespace_updates(key.upstream_metadata.as_ref(), upstream_metadata)
                .into_iter()
                .map(
                    |(namespace, value)| ProviderCatalogUpstreamMetadataNamespaceUpdate {
                        namespace,
                        value,
                    },
                )
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    state
        .update_provider_catalog_key_model_fetch_success(
            &key.id,
            Some(&allowed_models),
            now_unix_secs,
            &upstream_metadata_updates,
            Some(now_unix_secs),
        )
        .await?;
    Ok(())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::{
        perform_model_fetch_for_keys_with_state, perform_model_fetch_once_with_state,
        safe_model_fetch_error, state::ModelFetchRuntimeState,
    };
    use aether_contracts::{ExecutionPlan, ExecutionResult, ProxySnapshot};
    use aether_data_contracts::repository::global_models::{
        AdminGlobalModelListQuery, AdminProviderModelListQuery, CreateAdminGlobalModelRecord,
        StoredAdminGlobalModel, StoredAdminGlobalModelPage, StoredAdminProviderModel,
        StoredModelEndpointBinding, UpsertAdminProviderModelRecord,
    };
    use aether_data_contracts::repository::provider_catalog::{
        ProviderCatalogUpstreamMetadataNamespaceUpdate, StoredProviderCatalogEndpoint,
        StoredProviderCatalogKey, StoredProviderCatalogModelFetchCandidate,
        StoredProviderCatalogProvider,
    };
    use aether_model_fetch::{
        build_models_fetch_execution_plan, ModelFetchAssociationStore, ModelFetchTransportRuntime,
    };
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::collections::{BTreeSet, HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use crate::provider_transport::LocalResolvedOAuthRequestAuth;
    use crate::GatewayError;
    use aether_provider_transport::snapshot::{
        GatewayProviderTransportEndpoint, GatewayProviderTransportKey,
        GatewayProviderTransportProvider, GatewayProviderTransportSnapshot,
    };

    #[derive(Clone, Default)]
    struct TestState {
        providers: Arc<Vec<StoredProviderCatalogProvider>>,
        endpoints: Arc<Vec<StoredProviderCatalogEndpoint>>,
        keys: Arc<Mutex<Vec<StoredProviderCatalogKey>>>,
        transports: Arc<HashMap<(String, String, String), GatewayProviderTransportSnapshot>>,
        transport_errors: Arc<HashMap<(String, String, String), String>>,
        execution_results: Arc<Mutex<VecDeque<ExecutionResult>>>,
        executed_plans: Arc<Mutex<Vec<ExecutionPlan>>>,
        cached_models: Arc<Mutex<HashMap<(String, String), Vec<Value>>>>,
        provider_models: Arc<Mutex<Vec<StoredAdminProviderModel>>>,
        model_bindings: Arc<Vec<StoredModelEndpointBinding>>,
        binding_syncs: Arc<Mutex<Vec<(String, Vec<String>, bool, Vec<String>)>>>,
        upstream_metadata_updates: Arc<Mutex<Vec<(String, String, Value, Option<u64>)>>>,
        /// 记录测试仓储按 Provider 读取模型抓取轻量投影的参数，用于约束收集与批末重读次数。
        model_fetch_candidate_queries: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl TestState {
        /// 构造可记录目录读取次数与执行结果的模型抓取测试状态。
        fn new(
            providers: Vec<StoredProviderCatalogProvider>,
            endpoints: Vec<StoredProviderCatalogEndpoint>,
            keys: Vec<StoredProviderCatalogKey>,
            transports: HashMap<(String, String, String), GatewayProviderTransportSnapshot>,
            execution_results: Vec<ExecutionResult>,
        ) -> Self {
            Self {
                providers: Arc::new(providers),
                endpoints: Arc::new(endpoints),
                keys: Arc::new(Mutex::new(keys)),
                transports: Arc::new(transports),
                transport_errors: Arc::new(HashMap::new()),
                execution_results: Arc::new(Mutex::new(VecDeque::from(execution_results))),
                executed_plans: Arc::new(Mutex::new(Vec::new())),
                cached_models: Arc::new(Mutex::new(HashMap::new())),
                provider_models: Arc::new(Mutex::new(Vec::new())),
                model_bindings: Arc::new(Vec::new()),
                binding_syncs: Arc::new(Mutex::new(Vec::new())),
                upstream_metadata_updates: Arc::new(Mutex::new(Vec::new())),
                model_fetch_candidate_queries: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_provider_models(self, models: Vec<StoredAdminProviderModel>) -> Self {
            *self.provider_models.lock().expect("provider models mutex") = models;
            self
        }

        fn with_model_bindings(mut self, bindings: Vec<StoredModelEndpointBinding>) -> Self {
            self.model_bindings = Arc::new(bindings);
            self
        }

        fn with_transport_errors(
            mut self,
            transport_errors: HashMap<(String, String, String), String>,
        ) -> Self {
            self.transport_errors = Arc::new(transport_errors);
            self
        }

        fn key(&self, key_id: &str) -> StoredProviderCatalogKey {
            self.keys
                .lock()
                .expect("keys mutex")
                .iter()
                .find(|key| key.id == key_id)
                .cloned()
                .expect("key should exist")
        }
    }

    #[async_trait]
    impl ModelFetchTransportRuntime for TestState {
        async fn resolve_local_oauth_request_auth(
            &self,
            transport: &GatewayProviderTransportSnapshot,
        ) -> Result<Option<LocalResolvedOAuthRequestAuth>, String> {
            if transport.key.auth_type.trim().eq_ignore_ascii_case("oauth") {
                return Ok(Some(LocalResolvedOAuthRequestAuth::Header {
                    name: "authorization".to_string(),
                    value: "Bearer oauth-token".to_string(),
                }));
            }
            Ok(None)
        }

        async fn resolve_model_fetch_proxy(
            &self,
            _transport: &GatewayProviderTransportSnapshot,
        ) -> Option<ProxySnapshot> {
            None
        }

        async fn execute_model_fetch_execution_plan(
            &self,
            plan: &ExecutionPlan,
        ) -> Result<ExecutionResult, String> {
            self.executed_plans
                .lock()
                .expect("executed plans mutex")
                .push(plan.clone());
            self.execution_results
                .lock()
                .expect("execution result mutex")
                .pop_front()
                .ok_or_else(|| "missing execution result".to_string())
        }
    }

    #[async_trait]
    impl ModelFetchAssociationStore for TestState {
        type Error = String;

        fn has_global_model_reader(&self) -> bool {
            !self
                .provider_models
                .lock()
                .expect("provider models mutex")
                .is_empty()
        }

        fn has_global_model_writer(&self) -> bool {
            !self
                .provider_models
                .lock()
                .expect("provider models mutex")
                .is_empty()
        }

        fn model_fetch_internal_error(&self, message: String) -> Self::Error {
            message
        }

        async fn list_admin_provider_models(
            &self,
            query: &AdminProviderModelListQuery,
        ) -> Result<Vec<StoredAdminProviderModel>, Self::Error> {
            Ok(self
                .provider_models
                .lock()
                .expect("provider models mutex")
                .iter()
                .filter(|model| model.provider_id == query.provider_id)
                .cloned()
                .collect())
        }

        async fn list_admin_global_models(
            &self,
            _query: &AdminGlobalModelListQuery,
        ) -> Result<StoredAdminGlobalModelPage, Self::Error> {
            Ok(StoredAdminGlobalModelPage {
                items: Vec::new(),
                total: 0,
            })
        }

        async fn get_admin_global_model_by_name(
            &self,
            _name: &str,
        ) -> Result<Option<StoredAdminGlobalModel>, Self::Error> {
            Ok(None)
        }

        async fn create_admin_global_model(
            &self,
            _record: &CreateAdminGlobalModelRecord,
        ) -> Result<Option<StoredAdminGlobalModel>, Self::Error> {
            Ok(None)
        }

        async fn list_model_endpoint_bindings(
            &self,
            model_ids: &[String],
        ) -> Result<Vec<StoredModelEndpointBinding>, Self::Error> {
            Ok(self
                .model_bindings
                .iter()
                .filter(|binding| model_ids.contains(&binding.model_id))
                .cloned()
                .collect())
        }

        async fn create_admin_provider_model_with_bindings(
            &self,
            _record: &aether_data_contracts::repository::global_models::CreateAdminProviderModelWithBindingsRecord,
        ) -> Result<Option<StoredAdminProviderModel>, Self::Error> {
            Ok(None)
        }

        async fn create_admin_provider_model(
            &self,
            _record: &UpsertAdminProviderModelRecord,
        ) -> Result<Option<StoredAdminProviderModel>, Self::Error> {
            Ok(None)
        }

        async fn update_admin_provider_model(
            &self,
            _record: &UpsertAdminProviderModelRecord,
        ) -> Result<Option<StoredAdminProviderModel>, Self::Error> {
            Ok(None)
        }

        async fn sync_model_endpoint_bindings(
            &self,
            model_id: &str,
            endpoint_ids: &[String],
            _source: &str,
            replace_automatic: bool,
            replacement_scope_endpoint_ids: &[String],
        ) -> Result<Vec<StoredModelEndpointBinding>, Self::Error> {
            self.binding_syncs
                .lock()
                .expect("binding syncs mutex")
                .push((
                    model_id.to_string(),
                    endpoint_ids.to_vec(),
                    replace_automatic,
                    replacement_scope_endpoint_ids.to_vec(),
                ));
            Ok(Vec::new())
        }

        /// 返回指定 Provider 的轻量候选，并记录实时读取以验证批次去重与重读语义。
        async fn list_model_fetch_candidates_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogModelFetchCandidate>, Self::Error> {
            self.model_fetch_candidate_queries
                .lock()
                .expect("model fetch candidate query mutex")
                .push(provider_ids.to_vec());
            Ok(self
                .keys
                .lock()
                .expect("keys mutex")
                .iter()
                .filter(|key| {
                    provider_ids
                        .iter()
                        .any(|provider_id| provider_id == &key.provider_id)
                })
                .map(StoredProviderCatalogModelFetchCandidate::from)
                .collect())
        }
    }

    #[async_trait]
    impl ModelFetchRuntimeState for TestState {
        fn has_provider_catalog_data_reader(&self) -> bool {
            true
        }

        fn has_provider_catalog_data_writer(&self) -> bool {
            true
        }

        async fn list_provider_catalog_providers(
            &self,
            _active_only: bool,
        ) -> Result<Vec<StoredProviderCatalogProvider>, GatewayError> {
            Ok(self.providers.as_ref().clone())
        }

        async fn list_provider_catalog_endpoints_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogEndpoint>, GatewayError> {
            Ok(self
                .endpoints
                .iter()
                .filter(|endpoint| {
                    provider_ids
                        .iter()
                        .any(|provider_id| provider_id == &endpoint.provider_id)
                })
                .cloned()
                .collect())
        }

        async fn read_provider_transport_snapshot(
            &self,
            provider_id: &str,
            endpoint_id: &str,
            key_id: &str,
        ) -> Result<Option<GatewayProviderTransportSnapshot>, GatewayError> {
            if let Some(error) = self.transport_errors.get(&(
                provider_id.to_string(),
                endpoint_id.to_string(),
                key_id.to_string(),
            )) {
                return Err(GatewayError::Internal(error.clone()));
            }
            Ok(self
                .transports
                .get(&(
                    provider_id.to_string(),
                    endpoint_id.to_string(),
                    key_id.to_string(),
                ))
                .cloned())
        }

        async fn execute_execution_runtime_sync_plan(
            &self,
            _plan: &ExecutionPlan,
        ) -> Result<ExecutionResult, GatewayError> {
            Err(GatewayError::Internal(
                "execute_execution_runtime_sync_plan should not be called".to_string(),
            ))
        }

        async fn update_provider_catalog_key_model_fetch_state(
            &self,
            key_id: &str,
            allowed_models: Option<&Value>,
            last_models_fetch_at_unix_secs: Option<u64>,
            last_models_fetch_error: Option<&str>,
            updated_at_unix_secs: Option<u64>,
        ) -> Result<(), GatewayError> {
            let mut keys = self.keys.lock().expect("keys mutex");
            let Some(key) = keys.iter_mut().find(|item| item.id == key_id) else {
                return Err(GatewayError::Internal("key not found".to_string()));
            };
            key.allowed_models = allowed_models.cloned();
            key.last_models_fetch_at_unix_secs = last_models_fetch_at_unix_secs;
            key.last_models_fetch_error = last_models_fetch_error.map(str::to_string);
            key.updated_at_unix_secs = updated_at_unix_secs;
            Ok(())
        }

        async fn update_provider_catalog_key_model_fetch_success(
            &self,
            key_id: &str,
            allowed_models: Option<&Value>,
            last_models_fetch_at_unix_secs: u64,
            upstream_metadata_updates: &[ProviderCatalogUpstreamMetadataNamespaceUpdate],
            updated_at_unix_secs: Option<u64>,
        ) -> Result<(), GatewayError> {
            let mut keys = self.keys.lock().expect("keys mutex");
            let Some(key) = keys.iter_mut().find(|key| key.id == key_id) else {
                return Err(GatewayError::Internal("key not found".to_string()));
            };
            key.allowed_models = allowed_models.cloned();
            key.last_models_fetch_at_unix_secs = Some(last_models_fetch_at_unix_secs);
            key.last_models_fetch_error = None;
            if !upstream_metadata_updates.is_empty() {
                let metadata = key
                    .upstream_metadata
                    .get_or_insert_with(|| json!({}))
                    .as_object_mut()
                    .expect("upstream metadata object");
                for update in upstream_metadata_updates {
                    metadata.insert(update.namespace.clone(), update.value.clone());
                }
            }
            key.updated_at_unix_secs = updated_at_unix_secs;
            drop(keys);
            self.upstream_metadata_updates
                .lock()
                .expect("metadata updates mutex")
                .extend(upstream_metadata_updates.iter().map(|update| {
                    (
                        key_id.to_string(),
                        update.namespace.clone(),
                        update.value.clone(),
                        updated_at_unix_secs,
                    )
                }));
            Ok(())
        }

        async fn persist_antigravity_account_observation(
            &self,
            key_id: &str,
            observation_patch: &Value,
            now_unix_secs: u64,
        ) -> Result<(), GatewayError> {
            let mut keys = self.keys.lock().expect("keys mutex");
            let key = keys
                .iter_mut()
                .find(|key| key.id == key_id)
                .ok_or_else(|| GatewayError::Internal("key not found".to_string()))?;
            key.upstream_metadata = Some(aether_model_fetch::merge_upstream_metadata(
                key.upstream_metadata.as_ref(),
                observation_patch,
            ));
            key.updated_at_unix_secs = Some(now_unix_secs);
            Ok(())
        }

        async fn capture_antigravity_model_quota_refresh(
            &self,
            _transport: &GatewayProviderTransportSnapshot,
        ) -> Result<Option<crate::orchestration::AntigravityModelQuotaRefreshCapture>, GatewayError>
        {
            Ok(None)
        }

        async fn reconcile_antigravity_model_quota_refresh(
            &self,
            _capture: &crate::orchestration::AntigravityModelQuotaRefreshCapture,
            _positive_metadata: Option<&Value>,
        ) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn write_upstream_models_cache(
            &self,
            provider_id: &str,
            key_id: &str,
            cached_models: &[Value],
        ) {
            self.cached_models.lock().expect("cache mutex").insert(
                (provider_id.to_string(), key_id.to_string()),
                cached_models.to_vec(),
            );
        }
    }

    fn sample_provider(provider_id: &str, provider_type: &str) -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            provider_id.to_string(),
            provider_id.to_string(),
            None,
            provider_type.to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(true, false, false, None, None, None, None, None, None)
    }

    fn sample_endpoint(
        endpoint_id: &str,
        provider_id: &str,
        api_format: &str,
    ) -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            endpoint_id.to_string(),
            provider_id.to_string(),
            api_format.to_string(),
            None,
            None,
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://cloudcode-pa.googleapis.com".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_key(
        key_id: &str,
        provider_id: &str,
        auth_type: &str,
        api_formats: &[&str],
    ) -> StoredProviderCatalogKey {
        let mut key = StoredProviderCatalogKey::new(
            key_id.to_string(),
            provider_id.to_string(),
            "primary".to_string(),
            auth_type.to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(json!(api_formats)),
            "encrypted".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build");
        key.auto_fetch_models = true;
        key
    }

    fn sample_transport(
        provider_type: &str,
        provider_id: &str,
        endpoint_id: &str,
        key_id: &str,
        api_format: &str,
        auth_type: &str,
        decrypted_auth_config: Option<&str>,
    ) -> GatewayProviderTransportSnapshot {
        GatewayProviderTransportSnapshot {
            provider: GatewayProviderTransportProvider {
                id: provider_id.to_string(),
                name: provider_id.to_string(),
                provider_type: provider_type.to_string(),
                website: None,
                is_active: true,
                keep_priority_on_conversion: false,
                enable_format_conversion: false,
                concurrent_limit: None,
                max_retries: None,
                proxy: None,
                request_timeout_secs: None,
                stream_first_byte_timeout_secs: None,
                config: None,
            },
            endpoint: GatewayProviderTransportEndpoint {
                id: endpoint_id.to_string(),
                provider_id: provider_id.to_string(),
                api_format: api_format.to_string(),
                api_family: None,
                endpoint_kind: None,
                is_active: true,
                base_url: "https://cloudcode-pa.googleapis.com".to_string(),
                header_rules: None,
                body_rules: None,
                max_retries: None,
                custom_path: None,
                config: None,
                format_acceptance_config: None,
                proxy: None,
            },
            key: GatewayProviderTransportKey {
                id: key_id.to_string(),
                provider_id: provider_id.to_string(),
                name: "primary".to_string(),
                auth_type: auth_type.to_string(),
                is_active: true,
                api_formats: Some(vec![api_format.to_string()]),
                auth_type_by_format: None,
                allow_auth_channel_mismatch_formats: None,
                allowed_models: None,
                capabilities: None,
                rate_multipliers: None,
                global_priority_by_format: None,
                expires_at_unix_secs: None,
                proxy: None,
                fingerprint: None,
                upstream_metadata: None,
                decrypted_api_key: "secret".to_string(),
                decrypted_auth_config: decrypted_auth_config.map(ToOwned::to_owned),
            },
        }
    }

    fn execution_result(body: Value) -> ExecutionResult {
        execution_result_with_status(200, body)
    }

    fn execution_result_with_status(status_code: u16, body: Value) -> ExecutionResult {
        ExecutionResult {
            request_id: "req-1".to_string(),
            candidate_id: None,
            status_code,
            headers: Default::default(),
            response_observation: None,
            body: Some(aether_contracts::ResponseBody {
                json_body: Some(body),
                body_bytes_b64: None,
            }),
            telemetry: None,
            error: None,
        }
    }

    fn execution_error_result(status_code: u16, body: Value) -> ExecutionResult {
        let mut result = execution_result(body);
        result.status_code = status_code;
        result
    }

    fn sample_provider_model(
        id: &str,
        provider_id: &str,
        provider_model_name: &str,
    ) -> StoredAdminProviderModel {
        StoredAdminProviderModel::new(
            id.to_string(),
            provider_id.to_string(),
            format!("global-{id}"),
            provider_model_name.to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            true,
            true,
            None,
            None,
            None,
            Some(provider_model_name.to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .expect("provider model should build")
    }

    fn sample_provider_model_with_alias(
        id: &str,
        provider_id: &str,
        provider_model_name: &str,
        alias: &str,
    ) -> StoredAdminProviderModel {
        let mut model = sample_provider_model(id, provider_id, provider_model_name);
        model.provider_model_mappings = Some(json!([{ "name": alias }]));
        model
    }

    #[tokio::test]
    async fn startup_backfills_missing_codex_catalog_before_regular_refresh() {
        let provider = sample_provider("provider-codex", "codex");
        let endpoint = sample_endpoint("responses", "provider-codex", "openai:responses");
        let mut ready = sample_key("ready", "provider-codex", "oauth", &["openai:responses"]);
        ready.upstream_metadata = Some(json!({"codex_model_discovery": {"model_ids": ["old"]}}));
        let missing = sample_key("missing", "provider-codex", "oauth", &["openai:responses"]);
        let mut disabled = sample_key("disabled", "provider-codex", "oauth", &["openai:responses"]);
        disabled.auto_fetch_models = false;
        let transports = ["ready", "missing"]
            .into_iter()
            .map(|key_id| {
                (
                    (
                        "provider-codex".to_string(),
                        "responses".to_string(),
                        key_id.to_string(),
                    ),
                    sample_transport(
                        "codex",
                        "provider-codex",
                        "responses",
                        key_id,
                        "openai:responses",
                        "oauth",
                        Some(r#"{"access_token":"test-token","account_id":"test-account"}"#),
                    ),
                )
            })
            .collect();
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![ready, missing, disabled],
            transports,
            vec![
                execution_result(json!({"models": [{"slug": "discovered"}]})),
                execution_result(json!({"models": [{"slug": "regular"}]})),
            ],
        );
        let worker_state = state.clone();
        let worker =
            tokio::spawn(async move { super::run_startup_model_fetch_cycle(&worker_state).await });
        let observed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if crate::provider_transport::codex_oauth_model_catalog_ready(
                    state.key("missing").upstream_metadata.as_ref(),
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        worker.abort();
        let _ = worker.await;
        observed.expect("missing catalog must not wait for the normal startup delay");
        let updates = state
            .upstream_metadata_updates
            .lock()
            .expect("updates mutex");
        assert_eq!(updates[0].0, "missing");
        assert!(updates.iter().all(|update| update.0 != "disabled"));
        assert_eq!(
            state.key("missing").upstream_metadata.unwrap()["codex_model_discovery"]["model_ids"],
            json!(["discovered"])
        );
        assert!(state.key("disabled").upstream_metadata.is_none());
    }

    #[tokio::test]
    /// 验证同 Provider 的 50 个成功 Key 只做一次全量 reconcile，其他成功 Provider 各一次，失败 Provider 不执行。
    async fn model_fetch_reconciles_whitelist_availability_once_per_successful_provider() {
        let provider_many = sample_provider("provider-many", "openai");
        let provider_other = sample_provider("provider-other", "openai");
        let provider_failed = sample_provider("provider-failed", "openai");
        let endpoint_many = sample_endpoint("endpoint-many", "provider-many", "openai:chat");
        let endpoint_other = sample_endpoint("endpoint-other", "provider-other", "openai:chat");
        let endpoint_failed = sample_endpoint("endpoint-failed", "provider-failed", "openai:chat");

        let mut keys = Vec::new();
        let mut transports = HashMap::new();
        let mut execution_results = Vec::new();
        for index in 0..50 {
            let key_id = format!("key-many-{index}");
            keys.push(sample_key(
                &key_id,
                "provider-many",
                "api_key",
                &["openai:chat"],
            ));
            transports.insert(
                (
                    "provider-many".to_string(),
                    "endpoint-many".to_string(),
                    key_id.clone(),
                ),
                sample_transport(
                    "openai",
                    "provider-many",
                    "endpoint-many",
                    &key_id,
                    "openai:chat",
                    "api_key",
                    None,
                ),
            );
            execution_results.push(execution_result(json!({
                "data": [{"id": "gpt-many"}]
            })));
        }
        keys.push(sample_key(
            "key-other",
            "provider-other",
            "api_key",
            &["openai:chat"],
        ));
        transports.insert(
            (
                "provider-other".to_string(),
                "endpoint-other".to_string(),
                "key-other".to_string(),
            ),
            sample_transport(
                "openai",
                "provider-other",
                "endpoint-other",
                "key-other",
                "openai:chat",
                "api_key",
                None,
            ),
        );
        execution_results.push(execution_result(json!({
            "data": [{"id": "gpt-other"}]
        })));
        keys.push(sample_key(
            "key-failed",
            "provider-failed",
            "api_key",
            &["openai:chat"],
        ));
        transports.insert(
            (
                "provider-failed".to_string(),
                "endpoint-failed".to_string(),
                "key-failed".to_string(),
            ),
            sample_transport(
                "openai",
                "provider-failed",
                "endpoint-failed",
                "key-failed",
                "openai:chat",
                "api_key",
                None,
            ),
        );
        execution_results.push(execution_error_result(
            503,
            json!({"error": {"message": "catalog unavailable"}}),
        ));

        let state = TestState::new(
            vec![provider_many, provider_other, provider_failed],
            vec![endpoint_many, endpoint_other, endpoint_failed],
            keys,
            transports,
            execution_results,
        )
        .with_provider_models(vec![
            sample_provider_model("model-many", "provider-many", "gpt-many"),
            sample_provider_model("model-other", "provider-other", "gpt-other"),
            sample_provider_model("model-failed", "provider-failed", "gpt-failed"),
        ]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("model fetch batch should finish");

        assert_eq!(summary.attempted, 52);
        assert_eq!(summary.succeeded, 51);
        assert_eq!(summary.failed, 1);
        let queries = state
            .model_fetch_candidate_queries
            .lock()
            .expect("model fetch candidate query mutex");
        assert_eq!(queries.len(), 3);
        assert_eq!(
            queries[0],
            vec![
                "provider-many".to_string(),
                "provider-other".to_string(),
                "provider-failed".to_string(),
            ]
        );
        assert_eq!(
            queries
                .iter()
                .filter(|provider_ids| {
                    provider_ids.len() == 1 && provider_ids[0] == "provider-many"
                })
                .count(),
            1
        );
        assert_eq!(
            queries
                .iter()
                .filter(|provider_ids| {
                    provider_ids.len() == 1 && provider_ids[0] == "provider-other"
                })
                .count(),
            1
        );
        assert!(!queries
            .iter()
            .any(|provider_ids| provider_ids.len() == 1 && provider_ids[0] == "provider-failed"));
    }

    #[test]
    fn model_fetch_error_projection_discards_transport_credentials_and_urls() {
        let error = "connection failed for https://user:password@example.test/v1/models?key=\
                     query-secret: Authorization: Bearer transport-secret-token-value";

        let safe_error = safe_model_fetch_error(error);

        assert_eq!(safe_error, "Upstream models fetch connection failed");
        for secret in [
            "user",
            "password",
            "query-secret",
            "transport-secret-token-value",
            "Bearer",
            "example.test",
        ] {
            assert!(!safe_error.contains(secret));
        }
    }

    #[test]
    fn model_fetch_error_projection_discards_unclassified_details() {
        let error =
            "opaque failure at https://user:password@example.test/private?key=query-secret; \
                     Authorization: Bearer transport-secret-token-value";

        let safe_error = safe_model_fetch_error(error);

        assert_eq!(safe_error, "Upstream models fetch failed");
        for secret in [
            "user",
            "password",
            "query-secret",
            "transport-secret-token-value",
            "Bearer",
            "example.test",
        ] {
            assert!(!safe_error.contains(secret));
        }
    }

    #[test]
    fn invalid_credential_classifier_does_not_swallow_missing_key_configuration() {
        assert!(!super::is_nonfatal_legacy_credential_error(
            &GatewayError::Internal(
                "provider catalog credential encryption key is not configured".to_string(),
            )
        ));
    }

    #[tokio::test]
    async fn gateway_runtime_state_supports_shared_models_fetch_plan_builder() {
        let state = TestState::default();
        let transport = sample_transport(
            "openai",
            "provider-openai",
            "endpoint-openai-chat",
            "key-openai-chat",
            "openai:chat",
            "api_key",
            None,
        );

        let plan = build_models_fetch_execution_plan(&state, &transport)
            .await
            .expect("shared models fetch plan should build");

        assert_eq!(plan.method, "GET");
        assert_eq!(plan.provider_id, "provider-openai");
        assert_eq!(plan.endpoint_id, "endpoint-openai-chat");
        assert_eq!(plan.key_id, "key-openai-chat");
        assert_eq!(plan.model_name.as_deref(), Some("models"));
    }

    #[tokio::test]
    async fn model_fetch_uses_preset_models_without_endpoint() {
        let provider = sample_provider("provider-codex", "codex");
        let mut key = sample_key(
            "key-codex",
            "provider-codex",
            "api_key",
            &["openai:responses"],
        );
        key.upstream_metadata = Some(json!({
            "codex": {
                "quota_by_model": {
                    "gpt-5.6-sol": {"remaining_fraction": 0.75}
                }
            }
        }));
        let state = TestState::new(vec![provider], vec![], vec![key], HashMap::new(), vec![]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("fetch should succeed");

        assert_eq!(summary.attempted, 1);
        assert_eq!(summary.succeeded, 1);
        let updated = state.key("key-codex");
        let allowed_models = updated
            .allowed_models
            .as_ref()
            .and_then(|value| value.as_array().cloned())
            .expect("allowed_models should be set");
        assert!(allowed_models.iter().any(|model| model == "gpt-5.4"));
        let upstream_metadata = updated
            .upstream_metadata
            .as_ref()
            .expect("Codex model catalog should be persisted");
        assert_eq!(
            upstream_metadata["codex"]["quota_by_model"]["gpt-5.6-sol"]["remaining_fraction"],
            0.75
        );
        assert_eq!(
            upstream_metadata["codex_models"]["cards"]["gpt-5.6-sol"]["multi_agent_version"],
            "v2"
        );
        let capabilities = crate::ai_serving::resolve_codex_responses_model_capabilities(
            "gpt-5.6-sol",
            "gpt-5.6-sol",
            Some(upstream_metadata),
        );
        assert!(capabilities.use_responses_lite);
        assert_eq!(
            capabilities.default_reasoning_effort.as_deref(),
            Some("low")
        );
        assert!(capabilities
            .supported_reasoning_efforts
            .iter()
            .any(|effort| effort == "ultra"));
        let metadata_updates = state
            .upstream_metadata_updates
            .lock()
            .expect("metadata updates mutex");
        assert_eq!(metadata_updates.len(), 1);
        assert_eq!(metadata_updates[0].0, "key-codex");
        assert_eq!(metadata_updates[0].1, "codex_models");
        assert_eq!(
            metadata_updates[0].2["cards"]["gpt-5.6-sol"]["multi_agent_version"],
            "v2"
        );
        assert!(state
            .cached_models
            .lock()
            .expect("cache mutex")
            .contains_key(&("provider-codex".to_string(), "key-codex".to_string())));
    }

    #[tokio::test]
    /// StandardTransport 文本目录刷新后：补全卡只进入 legacy 缓存与关联绑定，
    /// allowed_models 含 gpt-image-2，而 codex_models 元数据不写入本地补全卡。
    async fn codex_standard_transport_supplements_image_model_into_legacy_cache_only() {
        let provider = sample_provider("provider-codex", "codex");
        let endpoints = vec![
            sample_endpoint(
                "endpoint-codex-responses",
                "provider-codex",
                "openai:responses",
            ),
            sample_endpoint("endpoint-codex-image", "provider-codex", "openai:image"),
        ];
        let key = sample_key(
            "key-codex",
            "provider-codex",
            "api_key",
            &["openai:responses", "openai:image"],
        );
        let mut transports = HashMap::new();
        transports.insert(
            (
                "provider-codex".to_string(),
                "endpoint-codex-responses".to_string(),
                "key-codex".to_string(),
            ),
            sample_transport(
                "codex",
                "provider-codex",
                "endpoint-codex-responses",
                "key-codex",
                "openai:responses",
                "api_key",
                None,
            ),
        );
        let execution_results = vec![execution_result(json!({
            "models": [
                {"slug": "gpt-5.4", "display_name": "GPT-5.4"}
            ]
        }))];
        let state = TestState::new(
            vec![provider],
            endpoints,
            vec![key],
            transports,
            execution_results,
        )
        .with_provider_models(vec![sample_provider_model(
            "provider-model-image",
            "provider-codex",
            "gpt-image-2",
        )])
        .with_model_bindings(vec![StoredModelEndpointBinding::new(
            "provider-model-image".to_string(),
            "endpoint-codex-image".to_string(),
            "discovered".to_string(),
            true,
            None,
            None,
        )
        .expect("image binding should build")]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("codex model fetch should succeed");
        assert_eq!(summary.succeeded, 1);

        let updated = state.key("key-codex");
        assert_eq!(
            updated.allowed_models,
            Some(json!(["gpt-5.4", "gpt-image-2"]))
        );

        // 补全卡只写入 legacy 缓存：字段精确、且仅绑定图片 Endpoint。
        let cached_models = state
            .cached_models
            .lock()
            .expect("cache mutex")
            .get(&("provider-codex".to_string(), "key-codex".to_string()))
            .cloned()
            .expect("legacy cache should be written");
        let image_cards = cached_models
            .iter()
            .filter(|model| model.get("id").and_then(Value::as_str) == Some("gpt-image-2"))
            .collect::<Vec<_>>();
        assert_eq!(image_cards.len(), 1, "image supplement card must be unique");
        assert_eq!(image_cards[0]["api_formats"], json!(["openai:image"]));
        assert_eq!(image_cards[0]["supports_image_generation"], json!(true));
        assert_eq!(
            image_cards[0]["endpoint_ids"],
            json!(["endpoint-codex-image"])
        );

        // 原生 codex_models 元数据不含本地补全卡。
        let metadata_updates = state
            .upstream_metadata_updates
            .lock()
            .expect("metadata updates mutex");
        let codex_catalog_update = metadata_updates
            .iter()
            .find(|update| update.1 == "codex_models")
            .expect("codex catalog metadata update should be present");
        let catalog_cards = codex_catalog_update.2["cards"]
            .as_object()
            .expect("codex catalog cards should be an object");
        assert!(catalog_cards.contains_key("gpt-5.4"));
        assert!(!catalog_cards.contains_key("gpt-image-2"));

        // 关联绑定：image 模型只会绑定图片 Endpoint，绝不误绑 responses 文本 Endpoint。
        let binding_syncs = state
            .binding_syncs
            .lock()
            .expect("binding syncs mutex")
            .clone();
        let image_model_syncs = binding_syncs
            .iter()
            .filter(|(model_id, _, _, _)| model_id == "provider-model-image")
            .collect::<Vec<_>>();
        assert!(
            !image_model_syncs.is_empty(),
            "image provider model must receive discovered bindings"
        );
        assert!(image_model_syncs.iter().all(
            |(_, endpoint_ids, _, _)| endpoint_ids == &vec!["endpoint-codex-image".to_string()]
        ));
    }

    #[tokio::test]
    async fn codex_discovery_checks_oauth_plan_for_native_and_preset_catalogs() {
        for preset in [false, true] {
            for (auth_type, plan, auth_plan, expected_image) in [
                ("oauth", Some("free"), None, false),
                ("oauth", Some("plus"), None, true),
                ("oauth", Some("pro"), None, true),
                ("oauth", Some("future-plan"), None, true),
                ("oauth", None, None, true),
                ("oauth", None, Some("free"), false),
                ("api_key", Some("free"), None, true),
            ] {
                let provider = sample_provider("provider-codex", "codex");
                let mut endpoints =
                    vec![sample_endpoint("image", "provider-codex", "openai:image")];
                let mut key = sample_key(
                    "key-codex",
                    "provider-codex",
                    auth_type,
                    &["openai:responses", "openai:image"],
                );
                key.upstream_metadata = plan.map(|plan| json!({"codex": {"plan_type": plan}}));
                let auth_config = auth_plan.map(|plan| json!({"plan_type": plan}).to_string());
                let mut transports = HashMap::new();
                let mut results = Vec::new();
                if !preset {
                    endpoints.push(sample_endpoint(
                        "responses",
                        "provider-codex",
                        "openai:responses",
                    ));
                    transports.insert(
                        (
                            "provider-codex".to_string(),
                            "responses".to_string(),
                            "key-codex".to_string(),
                        ),
                        sample_transport(
                            "codex",
                            "provider-codex",
                            "responses",
                            "key-codex",
                            "openai:responses",
                            auth_type,
                            auth_config.as_deref(),
                        ),
                    );
                    results.push(execution_result(json!({"models": [{"slug": "gpt-next"}]})));
                } else if auth_plan.is_some() {
                    transports.insert(
                        (
                            "provider-codex".to_string(),
                            "image".to_string(),
                            "key-codex".to_string(),
                        ),
                        sample_transport(
                            "codex",
                            "provider-codex",
                            "image",
                            "key-codex",
                            "openai:image",
                            auth_type,
                            auth_config.as_deref(),
                        ),
                    );
                }
                let state =
                    TestState::new(vec![provider], endpoints, vec![key], transports, results)
                        .with_provider_models(vec![sample_provider_model(
                            "image-model",
                            "provider-codex",
                            "gpt-image-future",
                        )])
                        .with_model_bindings(vec![StoredModelEndpointBinding::new(
                            "image-model".to_string(),
                            "image".to_string(),
                            "manual".to_string(),
                            true,
                            None,
                            None,
                        )
                        .expect("configured image binding")]);
                let summary = perform_model_fetch_once_with_state(&state)
                    .await
                    .expect("catalog refresh should succeed");
                assert_eq!(summary.succeeded, 1);
                let updated = state.key("key-codex");
                assert_eq!(
                    aether_model_fetch::json_string_list(updated.allowed_models.as_ref())
                        .contains(&"gpt-image-future".to_string()),
                    expected_image,
                    "preset={preset} auth_type={auth_type} plan={plan:?} auth_plan={auth_plan:?}"
                );
                if preset {
                    assert!(state.executed_plans.lock().expect("plans mutex").is_empty());
                }
                let cache = state.cached_models.lock().expect("cache mutex");
                let cards = cache
                    .get(&("provider-codex".to_string(), "key-codex".to_string()))
                    .expect("legacy cards");
                assert_eq!(
                    cards.iter().any(|card| card["id"] == "gpt-image-future"),
                    expected_image
                );
            }
        }
    }

    #[tokio::test]
    async fn model_fetch_merges_antigravity_metadata_and_preserves_reset_time() {
        let provider = sample_provider("provider-antigravity", "antigravity");
        let endpoint = sample_endpoint(
            "endpoint-antigravity",
            "provider-antigravity",
            "gemini:generate_content",
        );
        let mut key = sample_key(
            "key-antigravity",
            "provider-antigravity",
            "oauth",
            &["gemini:generate_content"],
        );
        key.upstream_metadata = Some(json!({
            "antigravity": {
                "quota_by_model": {
                    "gemini-2.5-pro": {
                        "reset_time": "2026-04-12T00:00:00Z"
                    }
                }
            }
        }));
        let transport = sample_transport(
            "antigravity",
            "provider-antigravity",
            "endpoint-antigravity",
            "key-antigravity",
            "gemini:generate_content",
            "oauth",
            Some(r#"{"project_id":"project-1","client_version":"1.2.3","session_id":"sess-1"}"#),
        );
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-antigravity".to_string(),
                    "endpoint-antigravity".to_string(),
                    "key-antigravity".to_string(),
                ),
                transport,
            )]),
            vec![
                execution_result(json!({
                    "cloudaicompanionProject": "project-1",
                    "paidTier": {"id": "g1-pro-tier"}
                })),
                execution_result(json!({
                    "models": {
                        "gemini-2.5-pro": {
                            "displayName": "Gemini 2.5 Pro",
                            "quotaInfo": {
                                "remainingFraction": 0.25
                            }
                        }
                    }
                })),
            ],
        );

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("fetch should succeed");

        assert_eq!(summary.succeeded, 1);
        let updated = state.key("key-antigravity");
        assert_eq!(updated.allowed_models, Some(json!(["gemini-2.5-pro"])));
        assert_eq!(
            updated
                .upstream_metadata
                .as_ref()
                .and_then(|value| value.get("antigravity"))
                .and_then(|value| value.get("quota_by_model"))
                .and_then(|value| value.get("gemini-2.5-pro"))
                .and_then(|value| value.get("reset_time")),
            Some(&json!("2026-04-12T00:00:00Z"))
        );
    }

    #[tokio::test]
    async fn antigravity_failed_models_still_persist_account_observation_without_whitelist_change()
    {
        let provider = sample_provider("provider-antigravity", "antigravity");
        let endpoint = sample_endpoint(
            "endpoint-antigravity",
            "provider-antigravity",
            "gemini:generate_content",
        );
        let mut key = sample_key(
            "key-antigravity",
            "provider-antigravity",
            "oauth",
            &["gemini:generate_content"],
        );
        key.allowed_models = Some(json!(["existing-model"]));
        let transport = sample_transport(
            "antigravity",
            "provider-antigravity",
            "endpoint-antigravity",
            "key-antigravity",
            "gemini:generate_content",
            "oauth",
            Some(r#"{"project_id":"project-1"}"#),
        );
        let mut rejection = execution_result(
            json!({"error":{"status":"UNAUTHENTICATED","message":"invalid token"}}),
        );
        rejection.status_code = 401;
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-antigravity".into(),
                    "endpoint-antigravity".into(),
                    "key-antigravity".into(),
                ),
                transport,
            )]),
            vec![
                execution_result(
                    json!({"cloudaicompanionProject":"project-1", "paidTier":{"id":"g1-ultra-tier"}}),
                ),
                rejection,
            ],
        );
        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("worker should record failure");
        assert_eq!(summary.failed, 1);
        let stored = state.key("key-antigravity");
        assert_eq!(stored.allowed_models, Some(json!(["existing-model"])));
        assert_eq!(
            stored
                .upstream_metadata
                .as_ref()
                .and_then(|m| m.pointer("/antigravity/subscription_tier")),
            Some(&json!("ultra"))
        );
        assert_eq!(
            stored
                .upstream_metadata
                .as_ref()
                .and_then(|m| m.pointer("/antigravity/account_info_status")),
            Some(&json!("success"))
        );
        assert!(stored.last_models_fetch_error.is_some());
    }

    #[tokio::test]
    async fn model_fetch_fetches_windsurf_model_configs_and_persists_allowed_models() {
        let provider = sample_provider("provider-windsurf", "windsurf");
        let endpoint = StoredProviderCatalogEndpoint::new(
            "endpoint-windsurf-chat".to_string(),
            "provider-windsurf".to_string(),
            "openai:chat".to_string(),
            None,
            None,
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://server.codeium.com".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build");
        let key = sample_key(
            "key-windsurf",
            "provider-windsurf",
            "api_key",
            &["openai:chat"],
        );
        let mut transport = sample_transport(
            "windsurf",
            "provider-windsurf",
            "endpoint-windsurf-chat",
            "key-windsurf",
            "openai:chat",
            "api_key",
            Some(r#"{"provider_type":"windsurf"}"#),
        );
        transport.endpoint.base_url = "https://server.codeium.com".to_string();
        transport.key.decrypted_api_key = "devin-session-token$abc".to_string();
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-windsurf".to_string(),
                    "endpoint-windsurf-chat".to_string(),
                    "key-windsurf".to_string(),
                ),
                transport,
            )]),
            vec![execution_result(json!({
                "clientModelConfigs": [
                    {
                        "modelUid": "claude-sonnet-4-6",
                        "label": "Claude Sonnet 4.6",
                        "provider": "anthropic",
                        "supportsImages": true,
                        "creditMultiplier": 4
                    },
                    {
                        "modelUid": "gpt-5.4",
                        "label": "GPT-5.4",
                        "provider": "openai"
                    }
                ],
                "defaultOverrideModelConfig": {
                    "modelUid": "claude-sonnet-4-6"
                }
            }))],
        );

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("fetch should succeed");

        assert_eq!(summary.succeeded, 1);
        let plans = state.executed_plans.lock().expect("executed plans mutex");
        assert_eq!(plans.len(), 1);
        assert_eq!(
            plans[0].url,
            "https://server.codeium.com/exa.api_server_pb.ApiServerService/GetCascadeModelConfigs"
        );
        assert_eq!(plans[0].method, "POST");
        assert_eq!(plans[0].provider_api_format, "windsurf:model_configs");
        assert_eq!(
            plans[0]
                .body
                .json_body
                .as_ref()
                .and_then(|body| body.get("metadata"))
                .and_then(|metadata| metadata.get("apiKey")),
            Some(&json!("devin-session-token$abc"))
        );
        drop(plans);

        let updated = state.key("key-windsurf");
        assert_eq!(
            updated.allowed_models,
            Some(json!(["claude-sonnet-4-6", "gpt-5.4"]))
        );
        assert_eq!(
            updated
                .upstream_metadata
                .as_ref()
                .and_then(|value| value.get("windsurf"))
                .and_then(|value| value.get("allowed_models_count")),
            Some(&json!(2))
        );
        assert_eq!(
            updated
                .upstream_metadata
                .as_ref()
                .and_then(|value| value.get("windsurf"))
                .and_then(|value| value.get("default_model_uid")),
            Some(&json!("claude-sonnet-4-6"))
        );
        let cached = state.cached_models.lock().expect("cache mutex");
        let cached_models = cached
            .get(&("provider-windsurf".to_string(), "key-windsurf".to_string()))
            .expect("cached models should be written");
        assert_eq!(
            cached_models[0]["api_formats"],
            json!(["openai:chat", "openai:responses", "claude:messages"])
        );
    }

    #[tokio::test]
    async fn model_fetch_failure_keeps_existing_allowed_models() {
        let provider = sample_provider("provider-openai", "openai");
        let endpoint = sample_endpoint(
            "endpoint-openai-responses",
            "provider-openai",
            "openai:responses",
        );
        let mut key = sample_key(
            "key-openai-responses",
            "provider-openai",
            "api_key",
            &["openai:responses"],
        );
        key.allowed_models = Some(json!(["gpt-old"]));
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::new(),
            vec![],
        );

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("fetch should finish");

        assert_eq!(summary.succeeded, 0);
        assert_eq!(summary.skipped, 1);
        let updated = state.key("key-openai-responses");
        assert_eq!(updated.allowed_models, Some(json!(["gpt-old"])));
        assert_eq!(
            updated.last_models_fetch_error.as_deref(),
            Some("Provider transport snapshot unavailable")
        );
    }

    // 上游独立回归与本地空目录/精确 Endpoint 对账回归并存。
    #[tokio::test]
    async fn model_fetch_isolates_malformed_legacy_key_from_healthy_key() {
        let provider = sample_provider("provider-openai", "openai");
        let endpoint = sample_endpoint(
            "endpoint-openai-responses",
            "provider-openai",
            "openai:responses",
        );
        let mut malformed = sample_key(
            "key-openai-malformed",
            "provider-openai",
            "api_key",
            &["openai:responses"],
        );
        malformed.encrypted_api_key = Some("legacy-plaintext-or-corrupt".to_string());
        malformed.allowed_models = Some(json!(["legacy-model"]));
        malformed.last_models_fetch_error = Some("previous error".to_string());
        let malformed_ciphertext = malformed.encrypted_api_key.clone();
        let healthy = sample_key(
            "key-openai-healthy",
            "provider-openai",
            "api_key",
            &["openai:responses"],
        );
        let healthy_transport = sample_transport(
            "openai",
            "provider-openai",
            "endpoint-openai-responses",
            "key-openai-healthy",
            "openai:responses",
            "api_key",
            None,
        );
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![malformed, healthy],
            HashMap::from([(
                (
                    "provider-openai".to_string(),
                    "endpoint-openai-responses".to_string(),
                    "key-openai-healthy".to_string(),
                ),
                healthy_transport,
            )]),
            vec![execution_result(json!({
                "data": [{"id": "gpt-healthy"}]
            }))],
        )
        .with_transport_errors(HashMap::from([(
            (
                "provider-openai".to_string(),
                "endpoint-openai-responses".to_string(),
                "key-openai-malformed".to_string(),
            ),
            "provider_api_keys.api_key is not an authenticated ciphertext".to_string(),
        )]));

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("one malformed key must not abort the cycle");

        assert_eq!(summary.attempted, 2);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.succeeded, 1);
        let malformed_after = state.key("key-openai-malformed");
        assert_eq!(malformed_after.encrypted_api_key, malformed_ciphertext);
        assert_eq!(
            malformed_after.allowed_models,
            Some(json!(["legacy-model"]))
        );
        assert_eq!(
            malformed_after.last_models_fetch_error.as_deref(),
            Some("previous error")
        );
        assert_eq!(
            state.key("key-openai-healthy").allowed_models,
            Some(json!(["gpt-healthy"]))
        );
    }

    #[test]
    fn sanitized_model_fetch_provider_and_endpoint_drop_transport_secrets() {
        let mut provider = sample_provider("provider-sanitize", "openai");
        provider.proxy = Some(json!({"url": "http://user:pass@example.test"}));
        provider.config = Some(json!({"api_key": "provider-secret"}));
        let sanitized_provider = super::sanitize_model_fetch_provider(provider);
        assert_eq!(sanitized_provider.proxy, None);
        assert_eq!(sanitized_provider.config, None);

        let mut endpoint =
            sample_endpoint("endpoint-sanitize", "provider-sanitize", "openai:responses");
        endpoint.header_rules = Some(json!({"authorization": "Bearer endpoint-secret"}));
        endpoint.body_rules = Some(json!({"token": "endpoint-secret"}));
        endpoint.config = Some(json!({"password": "endpoint-secret"}));
        endpoint.format_acceptance_config = Some(json!({"secret": "endpoint-secret"}));
        endpoint.proxy = Some(json!({"url": "http://user:pass@example.test"}));
        let sanitized_endpoint = super::sanitize_model_fetch_endpoint(endpoint);
        assert_eq!(sanitized_endpoint.header_rules, None);
        assert_eq!(sanitized_endpoint.body_rules, None);
        assert_eq!(sanitized_endpoint.config, None);
        assert_eq!(sanitized_endpoint.format_acceptance_config, None);
        assert_eq!(sanitized_endpoint.proxy, None);
        assert_eq!(sanitized_endpoint.id, "endpoint-sanitize");
        assert_eq!(sanitized_endpoint.api_format, "openai:responses");
    }

    #[tokio::test]
    async fn model_fetch_failure_does_not_persist_upstream_error_body_credentials() {
        const UPSTREAM_SECRET: &str = "upstream-secret-token-value";
        let provider = sample_provider("provider-openai", "openai");
        let endpoint = sample_endpoint(
            "endpoint-openai-responses",
            "provider-openai",
            "openai:responses",
        );
        let key = sample_key(
            "key-openai-responses",
            "provider-openai",
            "api_key",
            &["openai:responses"],
        );
        let transport = sample_transport(
            "openai",
            "provider-openai",
            "endpoint-openai-responses",
            "key-openai-responses",
            "openai:responses",
            "api_key",
            None,
        );
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-openai".to_string(),
                    "endpoint-openai-responses".to_string(),
                    "key-openai-responses".to_string(),
                ),
                transport,
            )]),
            vec![execution_result_with_status(
                401,
                json!({
                    "error": {
                        "message": format!(
                            "Authorization: Bearer {UPSTREAM_SECRET}; api_key=query-secret; \
                             config=/srv/provider/private.json"
                        )
                    }
                }),
            )],
        );

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("fetch should finish with a projected failure");

        assert_eq!(summary.failed, 1);
        let persisted = state
            .key("key-openai-responses")
            .last_models_fetch_error
            .expect("safe failure should be persisted");
        assert_eq!(
            persisted,
            "Upstream models fetch authentication failed (status 401)"
        );
        for secret in [
            UPSTREAM_SECRET,
            "query-secret",
            "/srv/provider/private.json",
            "Bearer",
            "api_key",
        ] {
            assert!(!persisted.contains(secret));
        }
    }

    #[tokio::test]
    async fn model_fetch_success_with_empty_catalog_persists_empty_whitelist() {
        let provider = sample_provider("provider-openai", "openai");
        let endpoint = sample_endpoint("endpoint-openai-chat", "provider-openai", "openai:chat");
        let key = sample_key(
            "key-openai-chat",
            "provider-openai",
            "api_key",
            &["openai:chat"],
        );
        let transport = sample_transport(
            "openai",
            "provider-openai",
            "endpoint-openai-chat",
            "key-openai-chat",
            "openai:chat",
            "api_key",
            None,
        );
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-openai".to_string(),
                    "endpoint-openai-chat".to_string(),
                    "key-openai-chat".to_string(),
                ),
                transport,
            )]),
            vec![execution_result(json!({ "data": [] }))],
        );

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("empty upstream catalog should still be a successful fetch");

        assert_eq!(summary.succeeded, 1);
        let updated = state.key("key-openai-chat");
        assert_eq!(updated.allowed_models, Some(json!([])));
        assert_eq!(updated.last_models_fetch_error, None);
    }

    #[tokio::test]
    async fn full_model_fetch_empty_catalog_reconciles_successful_endpoint_only() {
        let provider = sample_provider("provider-empty", "custom");
        let successful_endpoint =
            sample_endpoint("endpoint-empty", "provider-empty", "openai:chat");
        let failed_endpoint =
            sample_endpoint("endpoint-failed", "provider-empty", "claude:messages");
        let key = sample_key(
            "key-empty",
            "provider-empty",
            "api_key",
            &["openai:chat", "claude:messages"],
        );
        let state = TestState::new(
            vec![provider],
            vec![successful_endpoint, failed_endpoint],
            vec![key],
            HashMap::from([
                (
                    (
                        "provider-empty".to_string(),
                        "endpoint-empty".to_string(),
                        "key-empty".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-empty",
                        "endpoint-empty",
                        "key-empty",
                        "openai:chat",
                        "api_key",
                        None,
                    ),
                ),
                (
                    (
                        "provider-empty".to_string(),
                        "endpoint-failed".to_string(),
                        "key-empty".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-empty",
                        "endpoint-failed",
                        "key-empty",
                        "claude:messages",
                        "api_key",
                        None,
                    ),
                ),
            ]),
            vec![
                execution_result(json!({ "data": [] })),
                execution_error_result(503, json!({"error": {"message": "catalog unavailable"}})),
            ],
        )
        .with_provider_models(vec![sample_provider_model(
            "model-stale",
            "provider-empty",
            "stale-model",
        )]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("empty authoritative catalog should reconcile bindings");

        assert_eq!(summary.succeeded, 1);
        let syncs = state.binding_syncs.lock().expect("binding syncs mutex");
        assert!(syncs
            .iter()
            .any(|(model_id, endpoint_ids, replace, scope)| {
                model_id == "model-stale"
                    && endpoint_ids.is_empty()
                    && *replace
                    && scope == &["endpoint-empty".to_string()]
            }));
        assert!(!syncs.iter().any(|(_, _, replace, scope)| {
            *replace
                && scope
                    .iter()
                    .any(|endpoint_id| endpoint_id == "endpoint-failed")
        }));
    }

    #[tokio::test]
    async fn full_model_fetch_reconciles_bindings_from_each_successful_endpoint_only() {
        let provider = sample_provider("provider-mixed", "custom");
        let openai_endpoint = sample_endpoint("endpoint-openai", "provider-mixed", "openai:chat");
        let claude_endpoint =
            sample_endpoint("endpoint-claude", "provider-mixed", "claude:messages");
        let key = sample_key(
            "key-mixed",
            "provider-mixed",
            "api_key",
            &["openai:chat", "claude:messages"],
        );
        let openai_transport = sample_transport(
            "custom",
            "provider-mixed",
            "endpoint-openai",
            "key-mixed",
            "openai:chat",
            "api_key",
            None,
        );
        let claude_transport = sample_transport(
            "custom",
            "provider-mixed",
            "endpoint-claude",
            "key-mixed",
            "claude:messages",
            "api_key",
            None,
        );
        let state = TestState::new(
            vec![provider],
            vec![openai_endpoint, claude_endpoint],
            vec![key],
            HashMap::from([
                (
                    (
                        "provider-mixed".to_string(),
                        "endpoint-openai".to_string(),
                        "key-mixed".to_string(),
                    ),
                    openai_transport,
                ),
                (
                    (
                        "provider-mixed".to_string(),
                        "endpoint-claude".to_string(),
                        "key-mixed".to_string(),
                    ),
                    claude_transport,
                ),
            ]),
            vec![
                execution_result(json!({"data": [{"id": "gpt-5"}]})),
                execution_error_result(
                    503,
                    json!({"error": {"message": "claude catalog unavailable"}}),
                ),
            ],
        )
        .with_provider_models(vec![
            sample_provider_model("model-gpt", "provider-mixed", "gpt-5"),
            sample_provider_model("model-claude", "provider-mixed", "claude-opus"),
        ]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("full fetch should succeed");

        assert_eq!(summary.succeeded, 1);
        let syncs = state.binding_syncs.lock().expect("binding syncs mutex");
        assert!(syncs
            .iter()
            .any(|(model_id, endpoint_ids, replace, scope)| {
                model_id == "model-gpt"
                    && endpoint_ids == &["endpoint-openai".to_string()]
                    && *replace
                    && scope == &["endpoint-openai".to_string()]
            }));
        assert!(syncs
            .iter()
            .any(|(model_id, endpoint_ids, replace, scope)| {
                model_id == "model-claude"
                    && endpoint_ids.is_empty()
                    && *replace
                    && scope == &["endpoint-openai".to_string()]
            }));
    }

    #[tokio::test]
    async fn full_model_fetch_does_not_replace_an_endpoint_when_another_key_fails() {
        let provider = sample_provider("provider-shared", "custom");
        let endpoint = sample_endpoint("endpoint-shared", "provider-shared", "openai:chat");
        let successful_key = sample_key(
            "key-success",
            "provider-shared",
            "api_key",
            &["openai:chat"],
        );
        let failed_key = sample_key("key-failed", "provider-shared", "api_key", &["openai:chat"]);
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![successful_key, failed_key],
            HashMap::from([
                (
                    (
                        "provider-shared".to_string(),
                        "endpoint-shared".to_string(),
                        "key-success".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-shared",
                        "endpoint-shared",
                        "key-success",
                        "openai:chat",
                        "api_key",
                        None,
                    ),
                ),
                (
                    (
                        "provider-shared".to_string(),
                        "endpoint-shared".to_string(),
                        "key-failed".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-shared",
                        "endpoint-shared",
                        "key-failed",
                        "openai:chat",
                        "api_key",
                        None,
                    ),
                ),
            ]),
            vec![
                execution_result(json!({"data": [{"id": "gpt-5"}]})),
                execution_error_result(503, json!({"error": {"message": "catalog unavailable"}})),
            ],
        )
        .with_provider_models(vec![sample_provider_model(
            "model-gpt",
            "provider-shared",
            "gpt-5",
        )]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("full fetch should finish");

        assert_eq!(summary.succeeded, 1);
        assert_eq!(summary.failed, 1);
        let syncs = state.binding_syncs.lock().expect("binding syncs mutex");
        assert!(syncs
            .iter()
            .any(|(model_id, endpoint_ids, replace, scope)| {
                model_id == "model-gpt"
                    && endpoint_ids == &["endpoint-shared".to_string()]
                    && !replace
                    && scope.is_empty()
            }));
        assert!(!syncs.iter().any(|(_, _, replace, _)| *replace));
    }

    #[tokio::test]
    async fn full_model_fetch_does_not_replace_partially_failed_endpoint_from_another_key() {
        let provider = sample_provider("provider-partial", "custom");
        let openai_endpoint = sample_endpoint("endpoint-openai", "provider-partial", "openai:chat");
        let claude_endpoint =
            sample_endpoint("endpoint-claude", "provider-partial", "claude:messages");
        let mixed_key = sample_key(
            "key-mixed",
            "provider-partial",
            "api_key",
            &["openai:chat", "claude:messages"],
        );
        let claude_key = sample_key(
            "key-claude",
            "provider-partial",
            "api_key",
            &["claude:messages"],
        );
        let state = TestState::new(
            vec![provider],
            vec![openai_endpoint, claude_endpoint],
            vec![mixed_key, claude_key],
            HashMap::from([
                (
                    (
                        "provider-partial".to_string(),
                        "endpoint-openai".to_string(),
                        "key-mixed".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-partial",
                        "endpoint-openai",
                        "key-mixed",
                        "openai:chat",
                        "api_key",
                        None,
                    ),
                ),
                (
                    (
                        "provider-partial".to_string(),
                        "endpoint-claude".to_string(),
                        "key-mixed".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-partial",
                        "endpoint-claude",
                        "key-mixed",
                        "claude:messages",
                        "api_key",
                        None,
                    ),
                ),
                (
                    (
                        "provider-partial".to_string(),
                        "endpoint-claude".to_string(),
                        "key-claude".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-partial",
                        "endpoint-claude",
                        "key-claude",
                        "claude:messages",
                        "api_key",
                        None,
                    ),
                ),
            ]),
            vec![
                execution_result(json!({"data": [{"id": "gpt-5"}]})),
                execution_error_result(
                    503,
                    json!({"error": {"message": "claude catalog unavailable"}}),
                ),
                execution_result(json!({"data": [{"id": "claude-opus"}]})),
            ],
        )
        .with_provider_models(vec![
            sample_provider_model("model-gpt", "provider-partial", "gpt-5"),
            sample_provider_model("model-claude", "provider-partial", "claude-opus"),
        ]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("full fetch should finish");

        assert_eq!(summary.succeeded, 2);
        let syncs = state.binding_syncs.lock().expect("binding syncs mutex");
        assert!(syncs
            .iter()
            .any(|(model_id, endpoint_ids, replace, scope)| {
                model_id == "model-gpt"
                    && endpoint_ids == &["endpoint-openai".to_string()]
                    && *replace
                    && scope == &["endpoint-openai".to_string()]
            }));
        assert!(!syncs.iter().any(|(_, _, replace, scope)| {
            *replace
                && scope
                    .iter()
                    .any(|endpoint_id| endpoint_id == "endpoint-claude")
        }));
    }

    #[tokio::test]
    async fn full_model_fetch_merges_endpoint_bindings_across_model_aliases() {
        let provider = sample_provider("provider-alias", "custom");
        let first_endpoint = sample_endpoint("endpoint-primary", "provider-alias", "openai:chat");
        let second_endpoint =
            sample_endpoint("endpoint-alias", "provider-alias", "claude:messages");
        let key = sample_key(
            "key-alias",
            "provider-alias",
            "api_key",
            &["openai:chat", "claude:messages"],
        );
        let state = TestState::new(
            vec![provider],
            vec![first_endpoint, second_endpoint],
            vec![key],
            HashMap::from([
                (
                    (
                        "provider-alias".to_string(),
                        "endpoint-primary".to_string(),
                        "key-alias".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-alias",
                        "endpoint-primary",
                        "key-alias",
                        "openai:chat",
                        "api_key",
                        None,
                    ),
                ),
                (
                    (
                        "provider-alias".to_string(),
                        "endpoint-alias".to_string(),
                        "key-alias".to_string(),
                    ),
                    sample_transport(
                        "custom",
                        "provider-alias",
                        "endpoint-alias",
                        "key-alias",
                        "claude:messages",
                        "api_key",
                        None,
                    ),
                ),
            ]),
            vec![
                execution_result(json!({"data": [{"id": "primary-name"}]})),
                execution_result(json!({"data": [{"id": "alias-name"}]})),
            ],
        )
        .with_provider_models(vec![sample_provider_model_with_alias(
            "model-alias",
            "provider-alias",
            "primary-name",
            "alias-name",
        )]);

        perform_model_fetch_once_with_state(&state)
            .await
            .expect("alias fetch should succeed");

        let syncs = state.binding_syncs.lock().expect("binding syncs mutex");
        assert!(syncs.iter().any(|(model_id, endpoint_ids, replace, _)| {
            model_id == "model-alias"
                && endpoint_ids == &["endpoint-alias".to_string(), "endpoint-primary".to_string()]
                && *replace
        }));
    }

    #[tokio::test]
    async fn preset_catalog_fetch_does_not_replace_existing_automatic_bindings() {
        let provider = sample_provider("provider-claude-code", "claude_code");
        let endpoint = sample_endpoint(
            "endpoint-claude-messages",
            "provider-claude-code",
            "claude:messages",
        );
        let key = sample_key(
            "key-claude-code",
            "provider-claude-code",
            "oauth",
            &["claude:messages"],
        );
        let transport = sample_transport(
            "claude_code",
            "provider-claude-code",
            "endpoint-claude-messages",
            "key-claude-code",
            "claude:messages",
            "oauth",
            None,
        );
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-claude-code".to_string(),
                    "endpoint-claude-messages".to_string(),
                    "key-claude-code".to_string(),
                ),
                transport,
            )]),
            Vec::new(),
        )
        .with_provider_models(vec![sample_provider_model(
            "model-claude-opus",
            "provider-claude-code",
            "claude-opus-4-6",
        )]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("preset fetch should succeed");

        assert_eq!(summary.succeeded, 1);
        let syncs = state.binding_syncs.lock().expect("binding syncs mutex");
        assert!(syncs.iter().any(|(model_id, endpoint_ids, replace, _)| {
            model_id == "model-claude-opus"
                && endpoint_ids == &["endpoint-claude-messages".to_string()]
                && !*replace
        }));
        assert!(syncs.iter().all(|(_, _, replace, _)| !*replace));
    }

    #[tokio::test]
    async fn codex_model_discovery_persists_raw_hidden_ids_without_enrichment() {
        let provider = sample_provider("provider-codex", "codex");
        let endpoints = vec![
            sample_endpoint(
                "endpoint-codex-responses",
                "provider-codex",
                "openai:responses",
            ),
            sample_endpoint("endpoint-codex-image", "provider-codex", "openai:image"),
        ];
        let mut key = sample_key(
            "key-codex",
            "provider-codex",
            "oauth",
            &["openai:responses", "openai:image"],
        );
        key.locked_models = Some(json!(["gpt-6.1-sol"]));
        key.upstream_metadata = Some(json!({
            "codex": {
                "plan_type": "plus"
            }
        }));
        let transport = sample_transport(
            "codex",
            "provider-codex",
            "endpoint-codex-responses",
            "key-codex",
            "openai:responses",
            "oauth",
            Some(r#"{"provider_type":"codex","plan_type":"plus"}"#),
        );
        let state = TestState::new(
            vec![provider],
            endpoints,
            vec![key],
            HashMap::from([(
                (
                    "provider-codex".to_string(),
                    "endpoint-codex-responses".to_string(),
                    "key-codex".to_string(),
                ),
                transport,
            )]),
            vec![execution_result(json!({
                "models": [
                    {
                        "slug": "gpt-basic-hidden",
                        "display_name": "GPT Basic Hidden",
                        "visibility": "hide"
                    }
                ]
            }))],
        )
        .with_provider_models(vec![sample_provider_model(
            "provider-model-image",
            "provider-codex",
            "gpt-image-2",
        )])
        .with_model_bindings(vec![StoredModelEndpointBinding::new(
            "provider-model-image".to_string(),
            "endpoint-codex-image".to_string(),
            "discovered".to_string(),
            true,
            None,
            None,
        )
        .expect("image binding should build")]);

        let summary = perform_model_fetch_once_with_state(&state)
            .await
            .expect("codex hidden catalog fetch should succeed");
        assert_eq!(summary.succeeded, 1);

        let updated = state.key("key-codex");
        assert_eq!(
            updated.allowed_models,
            Some(json!(["gpt-6.1-sol", "gpt-basic-hidden", "gpt-image-2"]))
        );
        let metadata = updated
            .upstream_metadata
            .as_ref()
            .expect("upstream metadata should persist");
        assert_eq!(metadata["codex"]["plan_type"], json!("plus"));
        let catalog_cards = metadata["codex_models"]["cards"]
            .as_object()
            .expect("codex_models cards should exist");
        assert!(catalog_cards.contains_key("gpt-basic-hidden"));
        assert!(
            catalog_cards.contains_key("gpt-5.4"),
            "hidden-only catalog still populates bundled execution cards"
        );
        assert!(!catalog_cards.contains_key("gpt-image-2"));
        assert_eq!(
            metadata.get("codex_model_discovery"),
            Some(&json!({
                "model_ids": ["gpt-basic-hidden"]
            }))
        );
    }

    #[tokio::test]
    async fn codex_model_discovery_replaces_removed_models_and_preserves_lkg_on_errors() {
        let provider = sample_provider("provider-codex", "codex");
        let endpoint = sample_endpoint(
            "endpoint-codex-responses",
            "provider-codex",
            "openai:responses",
        );
        let mut key = sample_key(
            "key-codex",
            "provider-codex",
            "oauth",
            &["openai:responses"],
        );
        key.locked_models = Some(json!(["gpt-6.1-sol"]));
        let transport = sample_transport(
            "codex",
            "provider-codex",
            "endpoint-codex-responses",
            "key-codex",
            "openai:responses",
            "oauth",
            None,
        );
        let state = TestState::new(
            vec![provider],
            vec![endpoint],
            vec![key],
            HashMap::from([(
                (
                    "provider-codex".to_string(),
                    "endpoint-codex-responses".to_string(),
                    "key-codex".to_string(),
                ),
                transport,
            )]),
            vec![
                execution_result(json!({
                    "models": [
                        {"slug": "gpt-basic-test"},
                        {"slug": "gpt-6.1-sol"}
                    ]
                })),
                execution_error_result(500, json!({"error": {"message": "upstream failure"}})),
                execution_result(json!({
                    "models": [
                        {"slug": "gpt-basic-test"}
                    ]
                })),
                execution_result(json!({
                    "models": []
                })),
            ],
        );

        let initial = perform_model_fetch_once_with_state(&state)
            .await
            .expect("initial codex fetch should succeed");
        assert_eq!(initial.succeeded, 1);
        let after_initial = state.key("key-codex");
        assert_eq!(
            after_initial.allowed_models,
            Some(json!(["gpt-6.1-sol", "gpt-basic-test"]))
        );
        assert_eq!(
            after_initial
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            Some(&json!({
                "model_ids": ["gpt-basic-test", "gpt-6.1-sol"]
            }))
        );

        let http_failure = perform_model_fetch_once_with_state(&state)
            .await
            .expect("failed codex fetch should complete cycle");
        assert_eq!(http_failure.failed, 1);
        let after_http_failure = state.key("key-codex");
        assert_eq!(
            after_http_failure.last_models_fetch_error.as_deref(),
            Some("Upstream models fetch failed (status 500)")
        );
        assert_eq!(
            after_http_failure.allowed_models,
            Some(json!(["gpt-6.1-sol", "gpt-basic-test"]))
        );
        assert_eq!(
            after_http_failure
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            Some(&json!({
                "model_ids": ["gpt-basic-test", "gpt-6.1-sol"]
            }))
        );

        let replacement = perform_model_fetch_once_with_state(&state)
            .await
            .expect("replacement codex fetch should succeed");
        assert_eq!(replacement.succeeded, 1);
        let after_replacement = state.key("key-codex");
        assert_eq!(after_replacement.last_models_fetch_error, None);
        assert_eq!(
            after_replacement.allowed_models,
            Some(json!(["gpt-6.1-sol", "gpt-basic-test"]))
        );
        assert_eq!(
            after_replacement
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            Some(&json!({
                "model_ids": ["gpt-basic-test"]
            }))
        );

        let empty_native = perform_model_fetch_once_with_state(&state)
            .await
            .expect("empty native models array should record fetch failure");
        assert_eq!(empty_native.failed, 1);
        let after_empty_native = state.key("key-codex");
        assert_eq!(
            after_empty_native.allowed_models,
            Some(json!(["gpt-6.1-sol", "gpt-basic-test"]))
        );
        assert_eq!(
            after_empty_native
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            Some(&json!({
                "model_ids": ["gpt-basic-test"]
            }))
        );
    }

    #[tokio::test]
    async fn codex_model_discovery_clears_on_empty_data_and_skips_no_endpoint_presets() {
        let preset_provider = sample_provider("provider-codex-preset", "codex");
        let preset_key = sample_key(
            "key-preset-no-endpoint",
            "provider-codex-preset",
            "oauth",
            &["openai:responses"],
        );

        let provider = sample_provider("provider-codex", "codex");
        let endpoints = vec![
            sample_endpoint(
                "endpoint-codex-responses",
                "provider-codex",
                "openai:responses",
            ),
            sample_endpoint("endpoint-codex-image", "provider-codex", "openai:image"),
        ];
        let image_only_preset_key = sample_key(
            "key-preset-image-only",
            "provider-codex",
            "oauth",
            &["openai:image"],
        );
        let mut remote_key = sample_key(
            "key-remote",
            "provider-codex",
            "oauth",
            &["openai:responses"],
        );
        remote_key.locked_models = Some(json!(["gpt-locked"]));

        let image_transport = sample_transport(
            "codex",
            "provider-codex",
            "endpoint-codex-image",
            "key-preset-image-only",
            "openai:image",
            "oauth",
            Some(r#"{"provider_type":"codex","plan_type":"plus"}"#),
        );
        let remote_transport = sample_transport(
            "codex",
            "provider-codex",
            "endpoint-codex-responses",
            "key-remote",
            "openai:responses",
            "oauth",
            None,
        );
        let state = TestState::new(
            vec![preset_provider, provider],
            endpoints,
            vec![preset_key, image_only_preset_key, remote_key],
            HashMap::from([
                (
                    (
                        "provider-codex".to_string(),
                        "endpoint-codex-image".to_string(),
                        "key-preset-image-only".to_string(),
                    ),
                    image_transport,
                ),
                (
                    (
                        "provider-codex".to_string(),
                        "endpoint-codex-responses".to_string(),
                        "key-remote".to_string(),
                    ),
                    remote_transport,
                ),
            ]),
            vec![
                execution_result(json!({
                    "models": [
                        {"slug": "gpt-basic-test"}
                    ]
                })),
                execution_result(json!({
                    "data": []
                })),
            ],
        )
        .with_provider_models(vec![sample_provider_model(
            "provider-model-image",
            "provider-codex",
            "gpt-image-2",
        )])
        .with_model_bindings(vec![StoredModelEndpointBinding::new(
            "provider-model-image".to_string(),
            "endpoint-codex-image".to_string(),
            "discovered".to_string(),
            true,
            None,
            None,
        )
        .expect("image binding should build")]);

        let first_batch = perform_model_fetch_once_with_state(&state)
            .await
            .expect("preset and remote codex batch should succeed");
        assert_eq!(first_batch.succeeded, 3);

        let updated_no_endpoint = state.key("key-preset-no-endpoint");
        let no_endpoint_allowed =
            aether_model_fetch::json_string_list(updated_no_endpoint.allowed_models.as_ref());
        assert!(no_endpoint_allowed.contains(&"gpt-5.4".to_string()));
        assert!(updated_no_endpoint
            .upstream_metadata
            .as_ref()
            .and_then(|metadata| metadata["codex_models"]["cards"].as_object())
            .is_some());
        assert_eq!(
            updated_no_endpoint
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            None
        );

        let updated_image_only = state.key("key-preset-image-only");
        let image_only_allowed =
            aether_model_fetch::json_string_list(updated_image_only.allowed_models.as_ref());
        assert!(image_only_allowed.contains(&"gpt-5.4".to_string()));
        assert!(image_only_allowed.contains(&"gpt-image-2".to_string()));
        assert_eq!(
            updated_image_only
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            None
        );

        let updated_remote = state.key("key-remote");
        assert_eq!(
            updated_remote
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            Some(&json!({
                "model_ids": ["gpt-basic-test"]
            }))
        );

        let target_keys = BTreeSet::from(["key-remote".to_string()]);
        let empty_compatible =
            perform_model_fetch_for_keys_with_state(&state, "provider-codex", &target_keys)
                .await
                .expect("compatible empty data fetch should succeed");
        assert_eq!(empty_compatible.succeeded, 1);

        let after_empty_compatible = state.key("key-remote");
        assert_eq!(after_empty_compatible.last_models_fetch_error, None);
        assert_eq!(
            after_empty_compatible.allowed_models,
            Some(json!(["gpt-locked"]))
        );
        assert!(after_empty_compatible
            .upstream_metadata
            .as_ref()
            .and_then(|metadata| metadata["codex_models"]["cards"].get("gpt-5.4"))
            .is_some());
        assert_eq!(
            after_empty_compatible
                .upstream_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("codex_model_discovery")),
            Some(&json!({
                "model_ids": []
            }))
        );
    }
}

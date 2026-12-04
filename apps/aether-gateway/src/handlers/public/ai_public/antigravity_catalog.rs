use std::collections::{BTreeMap, BTreeSet};

use aether_admin::provider::pool::{admin_pool_is_oauth_invalid, admin_pool_key_is_known_banned};
use aether_data_contracts::repository::candidate_selection::StoredPoolKeyCandidateRowsQuery;
use aether_data_contracts::repository::provider_catalog::StoredProviderCatalogKey;
use aether_provider_pool::{
    antigravity_discovered_model_ids, provider_pool_key_model_quota_hard_blocked,
    resolve_provider_pool_key_thinking_model,
};
use aether_provider_transport::antigravity::antigravity_request_thinking_level;
use axum::{
    body::Body,
    http::{request::Parts, Response, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::{json, Map, Value};

use crate::ai_serving::{resolve_tunnel_scheduler_affinity_context, PlannerAppState};
use crate::clock::{current_unix_secs, request_distribution_seed};
use crate::control::GatewayControlDecision;
use crate::data::candidate_selection::auth_snapshot_constraints;
use crate::handlers::shared::provider_pool::read_admin_provider_pool_key_cooldown_reason;
use crate::orchestration::AntigravityModelQuotaCandidate;
use crate::scheduler::candidate::{
    list_selectable_candidates_with_skip_reasons_for_request_operation, CandidateSchedulingContext,
    SchedulerThinkingSelection,
};
use crate::scheduler::state::{SchedulerModelQuotaState, SchedulerRuntimeState};
use crate::{AppState, GatewayError};

const FORMAT: &str = "gemini:generate_content";
const PROVIDER: &str = "antigravity";

pub(super) async fn response(
    state: &AppState,
    parts: &Parts,
    decision: &GatewayControlDecision,
    kind: &str,
) -> Response<Body> {
    match catalog(state, parts, decision, kind).await {
        Ok(Some(payload)) => Json(payload).into_response(),
        Ok(None) => super::build_ai_public_error_response(
            StatusCode::UNAUTHORIZED,
            super::AI_PUBLIC_UNAUTHORIZED_DETAIL,
        ),
        Err(GatewayError::Client { status, message }) => {
            super::build_ai_public_error_response(status, message)
        }
        Err(_) => super::build_ai_public_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Antigravity catalog unavailable",
        ),
    }
}

async fn catalog(
    state: &AppState,
    parts: &Parts,
    decision: &GatewayControlDecision,
    kind: &str,
) -> Result<Option<Value>, GatewayError> {
    let Some(auth) = decision
        .auth_context
        .as_ref()
        .filter(|auth| auth.access_allowed && auth.local_rejection.is_none())
    else {
        return Ok(None);
    };
    let now = current_unix_secs();
    let Some(snapshot) = state
        .data
        .read_auth_api_key_snapshot_strong(&auth.user_id, &auth.api_key_id, now)
        .await
        .map_err(|e| GatewayError::Internal(e.to_string()))?
        .filter(|s| s.currently_usable)
    else {
        return Ok(None);
    };
    let constraints = auth_snapshot_constraints(&snapshot);
    let mut members = Vec::new();
    if aether_scheduler_core::auth_constraints_allow_api_format(Some(&constraints), FORMAT) {
        for row in state
            .list_minimal_candidate_selection_rows_for_api_format(FORMAT)
            .await?
        {
            if !row.provider_type.eq_ignore_ascii_case(PROVIDER)
                || !aether_scheduler_core::auth_constraints_allow_provider(
                    Some(&constraints),
                    &row.provider_id,
                    &row.provider_name,
                    &row.provider_type,
                )
            {
                continue;
            }
            if row.routing_facts.provider_pool_enabled {
                // The listing row represents a group, not its first account's entitlements.
                members.extend(
                    state
                        .list_pool_key_candidate_rows_for_group(&StoredPoolKeyCandidateRowsQuery {
                            api_format: FORMAT.into(),
                            provider_id: row.provider_id,
                            endpoint_id: row.endpoint_id,
                            model_id: row.model_id,
                            selected_provider_model_name: row.model_provider_model_name,
                            order: Default::default(),
                            offset: 0,
                            limit: u32::MAX,
                        })
                        .await?,
                );
            } else {
                members.push(row);
            }
        }
    }
    members.retain(|row| {
        row.provider_is_active
            && row.endpoint_is_active
            && row.model_is_active
            && row.model_is_available
            && row.key_is_active
            && row.key_supports_api_format(FORMAT)
            && row.supports_streaming()
    });
    let key_ids = members
        .iter()
        .map(|row| row.key_id.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let pooled_keys: BTreeSet<_> = members
        .iter()
        .filter(|row| row.routing_facts.provider_pool_enabled)
        .map(|row| row.key_id.as_str())
        .collect();
    let records = state
        .data
        .list_provider_catalog_keys_by_ids_strong(&key_ids)
        .await
        .map_err(|e| GatewayError::Internal(e.to_string()))?;
    let mut keys = BTreeMap::new();
    for key in &records {
        if !key.is_active
            || admin_pool_key_is_known_banned(key)
            || admin_pool_is_oauth_invalid(key, now)
        {
            continue;
        }
        if pooled_keys.contains(key.id.as_str())
            && read_admin_provider_pool_key_cooldown_reason(
                state.runtime_state.as_ref(),
                &key.provider_id,
                &key.id,
            )
            .await
            .map_err(|e| GatewayError::Internal(e.to_string()))?
            .is_some()
        {
            continue;
        }
        keys.insert(key.id.as_str(), key);
    }
    // Keep the witness (account and route) for every ID until all access checks pass.
    let mut by_model = BTreeMap::<&str, Vec<_>>::new();
    for row in &members {
        let Some(&key) = keys
            .get(row.key_id.as_str())
            .filter(|key| key.provider_id == row.provider_id)
        else {
            continue;
        };
        let Some(ids) = antigravity_discovered_model_ids(key) else {
            continue;
        };
        for id in ids {
            if aether_scheduler_core::row_supports_requested_model(row, id, FORMAT)
                && !provider_pool_key_model_quota_hard_blocked(key, PROVIDER, id)
            {
                by_model.entry(id).or_default().push((row, key));
            }
        }
    }
    let mut witnesses = Vec::new();
    let planner = PlannerAppState::new(state);
    for (id, members) in by_model {
        let body = json!({"model":id,"request":{}});
        let routing = match resolve_tunnel_scheduler_affinity_context(
            state,
            parts,
            decision,
            id.to_owned(),
            &body,
            FORMAT,
        )
        .await
        {
            Ok(Some(routing)) => routing,
            Ok(None) => return Ok(None),
            // Routing rules can reject an individual requested model.
            Err(GatewayError::Client {
                status: StatusCode::BAD_REQUEST,
                ..
            }) => continue,
            Err(error) => return Err(error),
        };
        if routing.requested_model != id {
            continue;
        }
        let level = antigravity_request_thinking_level(FORMAT, &body, id);
        let required = planner
            .resolve_request_candidate_required_capabilities(
                &auth.user_id,
                &auth.api_key_id,
                Some(id),
                None,
                None,
            )
            .await;
        let (candidates, _) = list_selectable_candidates_with_skip_reasons_for_request_operation(
            state.data.as_ref(),
            state,
            FORMAT,
            id,
            true,
            required.as_ref(),
            Some(&snapshot),
            routing.client_session_affinity.as_ref(),
            CandidateSchedulingContext {
                now_unix_secs: now,
                load_balance_seed: request_distribution_seed(),
            },
            false,
            None,
            Default::default(),
            level.map(|level| SchedulerThinkingSelection {
                requested_model: id,
                level,
            }),
        )
        .await?;
        for (row, key) in members {
            if routing.routing_overlay.as_ref().is_some_and(|overlay| {
                !overlay.provider_allowed(&row.provider_id) || !overlay.key_allowed(&row.key_id)
            }) {
                continue;
            }
            if !candidates.iter().any(|c| {
                c.provider_id == row.provider_id
                    && c.endpoint_id == row.endpoint_id
                    && c.model_id == row.model_id
                    && (c.routing_facts.provider_pool_enabled || c.key_id == row.key_id)
            }) {
                continue;
            }
            let Some((selected, _)) =
                aether_scheduler_core::resolve_provider_model_name(row, id, FORMAT)
            else {
                continue;
            };
            if resolve_provider_pool_key_thinking_model(key, PROVIDER, id, &selected, level)
                .is_some_and(|resolved| resolved.eq_ignore_ascii_case(id))
            {
                witnesses.push(AntigravityModelQuotaCandidate {
                    key,
                    provider_type: PROVIDER,
                    model: id,
                });
            }
        }
    }
    let states = state
        .read_antigravity_model_quota_blocked(&witnesses, now)
        .await?;
    let mut ids = BTreeSet::new();
    let mut accounts = BTreeMap::new();
    for (witness, state) in witnesses.into_iter().zip(states) {
        if state == SchedulerModelQuotaState::Available {
            ids.insert(witness.model);
            accounts.insert(&witness.key.id, witness.key);
        }
    }
    if kind == "retrieve_user_quota_summary" {
        // Normalized groups are account-wide, with no trustworthy per-model membership.
        let groups = (accounts.len() == 1)
            .then(|| accounts.values().next().copied())
            .flatten()
            .filter(|key| {
                antigravity_discovered_model_ids(key)
                    .is_some_and(|mut all| all.all(|id| ids.contains(id)))
            })
            .and_then(quota_groups);
        return groups
            .map(|groups| Some(json!({"description":"", "groups":groups})))
            .ok_or_else(|| GatewayError::Client {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: "Antigravity quota summary unavailable".into(),
            });
    }
    let default = ids.first();
    if kind == "fetch_user_info" {
        let mut settings = json!({});
        if let Some(id) = default {
            settings["preferredModelId"] = json!(id);
        }
        return Ok(Some(json!({"userSettings":settings})));
    }
    let models: Map<_, _> = ids
        .iter()
        .map(|id| (id.to_string(), json!({"displayName":id})))
        .collect();
    let mut payload = json!({
        "models": models,
        "agentModelSorts": [{"displayName": "Available", "groups": [{"modelIds": ids}]}],
        "audioTranscriptionModelIds": [], "commandModelIds": [], "commitMessageModelIds": [],
        "deprecatedModelIds": {}, "experimentIds": [], "imageGenerationModelIds": [],
        "mqueryModelIds": [], "tabModelIds": [], "tieredModelIds": {}, "webSearchModelIds": []
    });
    if let Some(id) = default {
        payload["defaultAgentModelId"] = json!(id);
    }
    Ok(Some(payload))
}

fn quota_groups(key: &StoredProviderCatalogKey) -> Option<Vec<Value>> {
    let meta = key.upstream_metadata.as_ref()?.get(PROVIDER)?;
    if meta.get("updated_at")?.as_u64()? != meta.get("quota_groups_updated_at")?.as_u64()? {
        return None;
    }
    let groups = meta.get("quota_groups")?.as_array()?;
    if groups.is_empty() {
        return None;
    }
    groups
        .iter()
        .map(|group| {
            let buckets = group.get("buckets")?.as_array()?;
            if buckets.is_empty() {
                return None;
            }
            let buckets: Vec<_> = buckets
                .iter()
                .map(|bucket| {
                    let mut out = json!({"bucketId":bucket.get("bucket_id")?.as_str()?});
                    if bucket.get("disabled").and_then(Value::as_bool) == Some(true)
                        || bucket.get("is_included").and_then(Value::as_bool) == Some(false)
                    {
                        out["disabled"] = json!(true);
                    } else {
                        let fraction = bucket.get("remaining_fraction")?.as_f64()?;
                        if !(0.0..=1.0).contains(&fraction) {
                            return None;
                        }
                        out["remainingFraction"] = json!(fraction);
                    }
                    if let Some(window) = bucket.get("window").and_then(Value::as_str) {
                        out["window"] = json!(window);
                    }
                    if let Some(reset) = bucket
                        .get("reset_time")
                        .filter(|v| v.is_string() || v.is_number())
                    {
                        out["resetTime"] = reset.clone();
                    }
                    Some(out)
                })
                .collect::<Option<_>>()?;
            let mut out =
                json!({"displayName":group.get("display_name")?.as_str()?,"buckets":buckets});
            if let Some(id) = group.get("group_id").and_then(Value::as_str) {
                out["groupId"] = json!(id);
            }
            Some(out)
        })
        .collect()
}

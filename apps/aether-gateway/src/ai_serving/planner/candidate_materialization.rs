use aether_ai_serving::{
    ai_candidate_extra_data_with_ranking, ai_should_persist_available_candidate_for_pool_key,
    ai_should_persist_skipped_candidate_for_pool_membership,
    run_ai_available_candidate_persistence, run_ai_candidate_materialization,
    run_ai_skipped_candidate_persistence, AiAvailableCandidatePersistencePort,
    AiCandidateMaterializationOutcome, AiCandidateMaterializationPort,
    AiCandidatePreselectionOutcome, AiSkippedCandidatePersistencePort,
};
use aether_dispatch_core::{DispatchSequence, DispatchSequenceItem};
use aether_routing_core::{
    rank_vector_for_candidate, CandidateKind, ResolvedRoutingPolicy, RoutingCandidateFacts,
    RoutingCandidateTrace, RoutingDecisionTrace, RoutingExecutionPolicy,
};
use aether_scheduler_core::{
    ClientSessionAffinity, SchedulerMinimalCandidateSelectionCandidate, SchedulerRankingOutcome,
};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeSet, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;
use uuid::Uuid;

use crate::ai_serving::planner::candidate_affinity_cache::remember_scheduler_affinity_for_candidate_with_routing_policy_at_epoch;
use crate::ai_serving::planner::candidate_ranking::scheduler_ordering_config_for_routing_policy;
use crate::ai_serving::planner::candidate_resolution::{
    hydrate_ranked_local_execution_candidate, resolve_and_rank_logical_local_candidate_snapshots,
    resolve_and_rank_logical_local_execution_candidates, EligibleLocalExecutionCandidate,
    LocalExecutionCandidateKind, RankedLocalExecutionCandidate, SkippedLocalExecutionCandidate,
    UnmaterializedSkippedLocalExecutionCandidate,
};
use crate::ai_serving::planner::candidate_source::{
    LocalCandidatePreselectionKeyMode, LocalCandidatePreselectionPageCursor,
};
use crate::ai_serving::planner::materialization_policy::LocalCandidatePersistencePolicy;
use crate::ai_serving::planner::pool_scheduler::PoolKeyCursor;
use crate::ai_serving::planner::runtime_miss::record_local_runtime_candidate_skip_reason;
use crate::ai_serving::planner::CandidateFailureDiagnostic;
use crate::ai_serving::transport::antigravity::AntigravityThinkingLevel;
use crate::ai_serving::{GatewayAuthApiKeySnapshot, PlannerAppState};
use crate::cache::{
    candidate_page_cache_stale_ttl, candidate_page_cache_ttl_from_env,
    record_candidate_page_resolve_cache_follower_wait, record_candidate_page_resolve_cache_hit,
    record_candidate_page_resolve_cache_load, record_candidate_page_resolve_cache_miss,
    CacheLoadObserver, CandidateResolvedPageCacheKey, CandidateResolvedPageSnapshot,
};
use crate::clock::current_unix_ms;
use crate::dispatch::refs::dispatch_ref_for_local_candidate;
use crate::handlers::shared::provider_pool::admin_provider_pool_config_from_config_value;
use crate::orchestration::{ExecutionAttemptIdentity, POOL_KEY_RETRY_INDEX_STRIDE};
use crate::scheduler::candidate::is_auth_api_key_concurrency_limit_skip_reason;
use crate::scheduler::config::SchedulerSchedulingMode;
use crate::stage_metrics::observe_gateway_stage_ms;
use crate::{AppState, GatewayError};

const AUTH_API_KEY_CONCURRENCY_WAIT_BUDGET: Duration = Duration::from_millis(100);
const AUTH_API_KEY_CONCURRENCY_RETRY_DELAY: Duration = Duration::from_millis(10);
/// 运行时能力隔离丢弃候选时写入请求级运行时诊断的原因。
///
/// 隔离缓存只记录键（模型/端点/密钥/格式/模式/操作），不保存触发隔离的原始
/// 静态失败原因，因此丢弃点只能记录实际观测到的隔离状态本身，而不是臆造的
/// 通用原因；静态原因已在首次隔离时由跳过持久化路径记录过。
pub(crate) const ENDPOINT_CAPABILITY_QUARANTINED_SKIP_REASON: &str =
    "endpoint_capability_quarantined";

pub(crate) fn is_static_endpoint_capability_skip_reason(reason: &str) -> bool {
    matches!(
        reason.trim(),
        "transport_unsupported"
            | "transport_api_format_unsupported"
            | "transport_operation_unsupported"
            | "upstream_url_missing"
    )
}

fn quarantine_static_endpoint_capability_skips(
    state: &AppState,
    client_api_format: &str,
    require_streaming: bool,
    request_operation: Option<&str>,
    skipped_candidates: &[SkippedLocalExecutionCandidate],
) {
    for skipped in skipped_candidates {
        if is_static_endpoint_capability_skip_reason(skipped.skip_reason) {
            state.quarantine_endpoint_capability(
                &skipped.candidate.model_id,
                &skipped.candidate.endpoint_id,
                &skipped.candidate.key_id,
                client_api_format,
                require_streaming,
                request_operation,
            );
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LocalExecutionCandidateAttempt {
    pub(crate) eligible: EligibleLocalExecutionCandidate,
    pub(crate) candidate_index: u32,
    pub(crate) retry_index: u32,
    pub(crate) candidate_id: String,
}

pub(crate) struct LocalExecutionCandidateAttemptSource<'a> {
    items: VecDeque<LocalExecutionCandidateAttemptSourceItem<'a>>,
    retired_persisted_static_attempts: Vec<LocalExecutionCandidateAttempt>,
    static_attempts_are_persisted: bool,
    skipped_provider_ids: BTreeSet<String>,
    skipped_endpoint_ids: BTreeSet<String>,
    skipped_credential_ids: BTreeSet<String>,
    state: Option<&'a AppState>,
    client_api_format: Option<String>,
    require_streaming: bool,
    request_operation: Option<String>,
    /// 运行时诊断启用的请求 trace；仅当持久化策略开启 runtime miss 诊断时存在。
    runtime_miss_trace_id: Option<String>,
}

type DecorateSkippedCandidateFn<'a> = Arc<
    dyn Fn(SkippedLocalExecutionCandidate) -> SkippedLocalExecutionCandidate + Send + Sync + 'a,
>;

#[async_trait]
pub(crate) trait LocalExecutionAttemptSource<T>: Send {
    async fn next_execution_attempt(&mut self) -> Result<Option<T>, GatewayError>;

    /// Returns the request-scoped execution behaviour selected by routing.
    /// Execution wrappers use this snapshot before consuming the first
    /// attempt, avoiding a second lookup against mutable system settings.
    fn routing_execution_policy(&self) -> Option<RoutingExecutionPolicy> {
        None
    }

    async fn drain_execution_attempts(&mut self) -> Result<Vec<T>, GatewayError>;

    async fn skip_credential(&mut self, key_id: &str) -> Result<(), GatewayError>;

    async fn skip_endpoint(&mut self, endpoint_id: &str) -> Result<(), GatewayError>;

    async fn skip_provider(&mut self, provider_id: &str) -> Result<(), GatewayError>;
}

enum LocalExecutionCandidateAttemptSourceItem<'a> {
    Static {
        attempts: DispatchSequence<LocalExecutionCandidateAttempt>,
    },
    Pool {
        cursor: PoolKeyCursor<'a>,
        candidate_index: u32,
        pending_attempts: DispatchSequence<LocalExecutionCandidateAttempt>,
        pool_exhaustion_persistence: Option<PoolGroupExhaustionPersistenceContext>,
    },
    RequestedModelPage {
        cursor: Box<RequestedModelAttemptPageCursor<'a>>,
    },
}

impl<'a> LocalExecutionCandidateAttemptSource<'a> {
    pub(crate) fn from_static_attempts_for_image_bridge(
        state: &'a AppState,
        client_api_format: &str,
        require_streaming: bool,
        request_operation: Option<&str>,
        attempts: Vec<LocalExecutionCandidateAttempt>,
    ) -> Self {
        let mut items = VecDeque::new();
        // 图像桥接候选已预先落库；按候选分组，避免跳过一个凭据时误删整个后备链。
        for attempts in group_static_attempts_by_dispatch_candidate(attempts) {
            items.push_back(LocalExecutionCandidateAttemptSourceItem::Static {
                attempts: dispatch_sequence_from_attempts(attempts),
            });
        }
        Self {
            items,
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: true,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: Some(state),
            client_api_format: Some(client_api_format.to_ascii_lowercase()),
            require_streaming,
            request_operation: request_operation.map(ToOwned::to_owned),
            // 图像桥接候选已预持久化，隔离丢弃沿用其自身终态记账，不接入请求级诊断。
            runtime_miss_trace_id: None,
        }
    }

    pub(crate) async fn next_attempt(
        &mut self,
    ) -> Result<Option<LocalExecutionCandidateAttempt>, GatewayError> {
        loop {
            let state = self.state;
            let client_api_format = self.client_api_format.as_deref();
            let require_streaming = self.require_streaming;
            let Some(front) = self.items.front_mut() else {
                return Ok(None);
            };
            match front {
                LocalExecutionCandidateAttemptSourceItem::Static { attempts } => {
                    if dispatch_sequence_candidate_is_skipped(
                        attempts,
                        &self.skipped_provider_ids,
                        &self.skipped_endpoint_ids,
                        &self.skipped_credential_ids,
                    ) {
                        if self.static_attempts_are_persisted {
                            self.retired_persisted_static_attempts
                                .extend(pending_attempts_from_dispatch_sequence(attempts));
                        }
                        self.items.pop_front();
                        continue;
                    }
                    if let Some(attempt) = next_attempt_from_dispatch_sequence(attempts) {
                        if dispatch_sequence_exhausted(attempts) {
                            self.items.pop_front();
                        }
                        if self.attempt_is_runtime_quarantined(&attempt) {
                            self.record_runtime_quarantine_skip();
                            if self.static_attempts_are_persisted {
                                self.retired_persisted_static_attempts.push(attempt);
                            }
                            continue;
                        }
                        return Ok(Some(attempt));
                    }
                    self.items.pop_front();
                }
                LocalExecutionCandidateAttemptSourceItem::Pool {
                    cursor,
                    candidate_index,
                    pending_attempts,
                    pool_exhaustion_persistence,
                } => {
                    if self.skipped_provider_ids.contains(cursor.provider_id())
                        || self.skipped_endpoint_ids.contains(cursor.endpoint_id())
                    {
                        self.items.pop_front();
                        continue;
                    }
                    if dispatch_sequence_candidate_is_skipped(
                        pending_attempts,
                        &self.skipped_provider_ids,
                        &self.skipped_endpoint_ids,
                        &self.skipped_credential_ids,
                    ) {
                        *pending_attempts = DispatchSequence::new(Vec::new());
                    }
                    if let Some(attempt) = next_attempt_from_dispatch_sequence(pending_attempts) {
                        if self.attempt_is_runtime_quarantined(&attempt) {
                            self.record_runtime_quarantine_skip();
                            continue;
                        }
                        return Ok(Some(attempt));
                    }
                    let Some(candidate) = cursor.next_key().await else {
                        if let Some(skipped) = cursor.exhausted_group_skipped_candidate() {
                            persist_pool_group_exhaustion_skipped_candidate(
                                pool_exhaustion_persistence.as_ref(),
                                *candidate_index,
                                skipped,
                            )
                            .await;
                        }
                        cursor.log_exhausted();
                        let _ = cursor.take_skipped_candidates();
                        self.items.pop_front();
                        continue;
                    };
                    if candidate_is_skipped(
                        &candidate,
                        &self.skipped_provider_ids,
                        &self.skipped_endpoint_ids,
                        &self.skipped_credential_ids,
                    ) {
                        continue;
                    }
                    *pending_attempts = dispatch_sequence_from_attempts(
                        build_unpersisted_local_execution_candidate_attempts(
                            candidate,
                            *candidate_index,
                        )
                        .into(),
                    );
                }
                LocalExecutionCandidateAttemptSourceItem::RequestedModelPage { cursor } => {
                    for provider_id in &self.skipped_provider_ids {
                        cursor.skip_provider(provider_id);
                    }
                    for endpoint_id in &self.skipped_endpoint_ids {
                        cursor.skip_endpoint(endpoint_id);
                    }
                    for key_id in &self.skipped_credential_ids {
                        cursor.skip_credential(key_id);
                    }
                    let Some(attempt) = cursor.next_attempt().await? else {
                        self.items.pop_front();
                        continue;
                    };
                    if self.attempt_is_runtime_quarantined(&attempt) {
                        self.record_runtime_quarantine_skip();
                        continue;
                    }
                    return Ok(Some(attempt));
                }
            }
        }
    }

    fn attempt_is_runtime_quarantined(&self, attempt: &LocalExecutionCandidateAttempt) -> bool {
        attempt_is_runtime_quarantined(
            self.state,
            self.client_api_format.as_deref(),
            self.require_streaming,
            self.request_operation.as_deref(),
            attempt,
        )
    }

    /// 运行时隔离丢弃尝试时写入请求级跳过诊断；同一尝试只会被一个门禁丢弃，因此只记一次。
    fn record_runtime_quarantine_skip(&self) {
        record_endpoint_capability_quarantine_skip(
            self.state,
            self.runtime_miss_trace_id.as_deref(),
        );
    }

    pub(crate) fn drain_static_attempts(&mut self) -> Vec<LocalExecutionCandidateAttempt> {
        if !self.static_attempts_are_persisted {
            // 懒加载候选尚未落库，无需为了 unused 终态额外物化剩余候选。
            self.items.clear();
            return Vec::new();
        }

        let mut drained = std::mem::take(&mut self.retired_persisted_static_attempts);
        for item in self.items.drain(..) {
            if let LocalExecutionCandidateAttemptSourceItem::Static { attempts } = item {
                drained.extend(pending_attempts_from_dispatch_sequence(&attempts));
            }
        }
        drained
    }

    pub(crate) fn skip_provider(&mut self, provider_id: &str) {
        let provider_id = provider_id.trim();
        if provider_id.is_empty() {
            return;
        }
        self.skipped_provider_ids.insert(provider_id.to_string());
        for item in &mut self.items {
            if let LocalExecutionCandidateAttemptSourceItem::RequestedModelPage { cursor } = item {
                cursor.skip_provider(provider_id);
            }
        }
    }

    pub(crate) fn skip_endpoint(&mut self, endpoint_id: &str) {
        let endpoint_id = endpoint_id.trim();
        if endpoint_id.is_empty() {
            return;
        }
        self.skipped_endpoint_ids.insert(endpoint_id.to_string());
        for item in &mut self.items {
            if let LocalExecutionCandidateAttemptSourceItem::RequestedModelPage { cursor } = item {
                cursor.skip_endpoint(endpoint_id);
            }
        }
    }

    pub(crate) fn skip_credential(&mut self, key_id: &str) {
        let key_id = key_id.trim();
        if key_id.is_empty() {
            return;
        }
        self.skipped_credential_ids.insert(key_id.to_string());
        for item in &mut self.items {
            if let LocalExecutionCandidateAttemptSourceItem::RequestedModelPage { cursor } = item {
                cursor.skip_credential(key_id);
            }
        }
    }
}

fn attempt_is_runtime_quarantined(
    state: Option<&AppState>,
    client_api_format: Option<&str>,
    require_streaming: bool,
    request_operation: Option<&str>,
    attempt: &LocalExecutionCandidateAttempt,
) -> bool {
    let (Some(state), Some(client_api_format)) = (state, client_api_format) else {
        return false;
    };
    state.endpoint_capability_is_quarantined(
        &attempt.eligible.candidate.model_id,
        &attempt.eligible.candidate.endpoint_id,
        &attempt.eligible.candidate.key_id,
        client_api_format,
        require_streaming,
        request_operation,
    )
}

/// 把运行时能力隔离丢弃同步到请求级 runtime miss 诊断；trace 缺失（策略未启用
/// 诊断或图像桥接源）时保持原有静默语义。
fn record_endpoint_capability_quarantine_skip(
    state: Option<&AppState>,
    runtime_miss_trace_id: Option<&str>,
) {
    let (Some(state), Some(trace_id)) = (state, runtime_miss_trace_id) else {
        return;
    };
    record_local_runtime_candidate_skip_reason(
        state,
        trace_id,
        ENDPOINT_CAPABILITY_QUARANTINED_SKIP_REASON,
    );
}

impl LocalExecutionCandidateAttempt {
    pub(crate) fn attempt_identity(&self) -> ExecutionAttemptIdentity {
        ExecutionAttemptIdentity::new(self.candidate_index, self.retry_index)
            .with_pool_key_index(self.eligible.orchestration.pool_key_index)
    }
}

fn effective_retry_index(retry_index: u32, pool_key_index: Option<u32>) -> u32 {
    pool_key_index
        .and_then(|index| {
            index
                .checked_mul(POOL_KEY_RETRY_INDEX_STRIDE)
                .and_then(|base| base.checked_add(retry_index))
        })
        .unwrap_or(retry_index)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalAvailableCandidatePersistenceContext<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) api_key_id: &'a str,
    pub(crate) required_capabilities: Option<&'a Value>,
    pub(crate) error_context: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalSkippedCandidatePersistenceContext<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) api_key_id: &'a str,
    pub(crate) required_capabilities: Option<&'a Value>,
    pub(crate) error_context: &'static str,
    pub(crate) record_runtime_miss_diagnostic: bool,
}

#[derive(Clone)]
struct PoolGroupExhaustionPersistenceContext {
    app: AppState,
    trace_id: String,
    user_id: String,
    api_key_id: String,
    required_capabilities: Option<Value>,
    error_context: &'static str,
    client_api_format: String,
    routing_policy: Option<ResolvedRoutingPolicy>,
}

impl PoolGroupExhaustionPersistenceContext {
    fn new(
        app: AppState,
        trace_id: &str,
        context: LocalSkippedCandidatePersistenceContext<'_>,
        client_api_format: &str,
        routing_policy: Option<&ResolvedRoutingPolicy>,
    ) -> Self {
        Self {
            app,
            trace_id: trace_id.to_string(),
            user_id: context.user_id.to_string(),
            api_key_id: context.api_key_id.to_string(),
            required_capabilities: context.required_capabilities.cloned(),
            error_context: context.error_context,
            client_api_format: client_api_format.to_string(),
            routing_policy: routing_policy.cloned(),
        }
    }
}

pub(crate) use aether_ai_serving::AiCandidateResolutionMode as LocalCandidateResolutionMode;

struct GatewayLocalCandidateMaterializationPort<'a, F, G> {
    state: PlannerAppState<'a>,
    trace_id: &'a str,
    client_api_format: &'a str,
    require_streaming: bool,
    request_operation: Option<&'a str>,
    requested_model: Option<&'a str>,
    auth_snapshot: Option<&'a GatewayAuthApiKeySnapshot>,
    client_session_affinity: Option<&'a ClientSessionAffinity>,
    required_capabilities: Option<&'a Value>,
    routing_policy: Option<&'a ResolvedRoutingPolicy>,
    sticky_session_token: Option<&'a str>,
    request_auth_channel: Option<&'a str>,
    persistence_policy: LocalCandidatePersistencePolicy<'a>,
    resolution_mode: LocalCandidateResolutionMode,
    /// 调用方冻结的指令策略语义：Some 表示按该快照解析指令基座，None 表示不做指令路由。
    model_directive_policy: Option<&'a crate::system_features::ModelDirectivePolicySnapshot>,
    /// 请求级 Antigravity thinking 档位；Pool 成员必须逐账号解析。
    thinking_level: Option<AntigravityThinkingLevel>,
    scheduler_cache_affinity_enabled: bool,
    build_available_extra_data: F,
    decorate_skipped_candidate: G,
}

struct GatewayAvailableCandidatePersistencePort<'a, F> {
    state: PlannerAppState<'a>,
    trace_id: &'a str,
    user_id: &'a str,
    api_key_id: &'a str,
    required_capabilities: Option<&'a Value>,
    error_context: &'static str,
    created_at_unix_ms: u64,
    build_extra_data: F,
}

struct GatewaySkippedCandidatePersistencePort<'a> {
    state: &'a AppState,
    trace_id: &'a str,
    user_id: &'a str,
    api_key_id: &'a str,
    required_capabilities: Option<&'a Value>,
    error_context: &'static str,
    record_runtime_miss_diagnostic: bool,
}

#[async_trait]
impl<F, G> AiCandidateMaterializationPort for GatewayLocalCandidateMaterializationPort<'_, F, G>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
    G: Fn(SkippedLocalExecutionCandidate) -> SkippedLocalExecutionCandidate + Send + Sync,
{
    type Candidate = SchedulerMinimalCandidateSelectionCandidate;
    type Eligible = EligibleLocalExecutionCandidate;
    type Skipped = SkippedLocalExecutionCandidate;
    type Attempt = LocalExecutionCandidateAttempt;
    type Error = Infallible;

    async fn resolve_and_rank_candidates(
        &self,
        candidates: Vec<Self::Candidate>,
    ) -> Result<(Vec<Self::Eligible>, Vec<Self::Skipped>), Self::Error> {
        let (candidates, skipped_candidates) = resolve_and_rank_logical_local_execution_candidates(
            self.state,
            candidates,
            self.client_api_format,
            self.requested_model,
            self.auth_snapshot,
            self.client_session_affinity,
            self.required_capabilities,
            self.routing_policy,
            self.sticky_session_token,
            self.request_auth_channel,
            self.resolution_mode,
        )
        .await;
        quarantine_static_endpoint_capability_skips(
            self.state.app(),
            self.client_api_format,
            self.require_streaming,
            self.request_operation,
            &skipped_candidates,
        );
        Ok((candidates, skipped_candidates))
    }

    fn decorate_skipped_candidate(&self, skipped: Self::Skipped) -> Self::Skipped {
        (self.decorate_skipped_candidate)(skipped)
    }

    fn remember_first_candidate_affinity(&self, candidates: &[Self::Eligible]) {
        if !self.scheduler_cache_affinity_enabled {
            return;
        }
        remember_first_local_candidate_affinity(
            self.state,
            self.auth_snapshot,
            self.client_session_affinity,
            self.client_api_format,
            self.requested_model,
            self.routing_policy,
            candidates,
        );
    }

    async fn persist_available_candidates(
        &self,
        candidates: Vec<Self::Eligible>,
    ) -> Result<Vec<Self::Attempt>, Self::Error> {
        Ok(materialize_logical_local_execution_candidate_attempts(
            self.state,
            self.trace_id,
            self.persistence_policy.available,
            self.persistence_policy
                .skipped
                .record_runtime_miss_diagnostic,
            candidates,
            self.routing_policy,
            self.client_api_format,
            self.sticky_session_token,
            self.requested_model,
            self.request_operation,
            self.model_directive_policy,
            self.thinking_level,
            self.request_auth_channel,
            &self.build_available_extra_data,
        )
        .await)
    }

    async fn persist_skipped_candidates(
        &self,
        starting_candidate_index: u32,
        skipped_candidates: Vec<Self::Skipped>,
    ) -> Result<(), Self::Error> {
        let skipped_candidates = attach_routing_trace_to_skipped_candidates(
            self.routing_policy,
            self.client_api_format,
            starting_candidate_index,
            skipped_candidates,
        );
        persist_skipped_local_execution_candidates_with_context(
            self.state.app(),
            self.trace_id,
            self.persistence_policy.skipped,
            starting_candidate_index,
            skipped_candidates,
        )
        .await;
        Ok(())
    }
}

#[async_trait]
impl<F> AiAvailableCandidatePersistencePort for GatewayAvailableCandidatePersistencePort<'_, F>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    type Candidate = EligibleLocalExecutionCandidate;
    type Attempt = LocalExecutionCandidateAttempt;
    type ExtraData = Value;
    type Error = Infallible;

    fn build_extra_data(&self, candidate: &Self::Candidate) -> Option<Self::ExtraData> {
        available_candidate_extra_data_with_dispatch_ref(candidate, &self.build_extra_data)
    }

    fn generate_candidate_id(&self) -> String {
        Uuid::new_v4().to_string()
    }

    fn should_persist_available_candidate(&self, candidate: &Self::Candidate) -> bool {
        should_persist_available_local_candidate(candidate)
    }

    async fn persist_available_candidate(
        &self,
        candidate: &Self::Candidate,
        candidate_index: u32,
        retry_index: u32,
        generated_candidate_id: &str,
        extra_data: Option<Self::ExtraData>,
    ) -> Result<String, Self::Error> {
        Ok(self
            .state
            .persist_available_local_candidate(
                self.trace_id,
                self.user_id,
                self.api_key_id,
                &candidate.candidate,
                candidate_index,
                effective_retry_index(retry_index, candidate.orchestration.pool_key_index),
                generated_candidate_id,
                self.required_capabilities,
                extra_data,
                self.created_at_unix_ms,
                self.error_context,
            )
            .await)
    }

    fn build_attempt(
        &self,
        candidate: Self::Candidate,
        candidate_index: u32,
        retry_index: u32,
        candidate_id: String,
    ) -> Self::Attempt {
        let retry_index =
            effective_retry_index(retry_index, candidate.orchestration.pool_key_index);
        LocalExecutionCandidateAttempt {
            eligible: candidate,
            candidate_index,
            retry_index,
            candidate_id,
        }
    }
}

#[async_trait]
impl AiSkippedCandidatePersistencePort for GatewaySkippedCandidatePersistencePort<'_> {
    type Skipped = SkippedLocalExecutionCandidate;
    type ExtraData = Value;
    type Error = Infallible;

    fn should_persist_skipped_candidate(&self, candidate: &Self::Skipped) -> bool {
        should_persist_skipped_local_candidate(candidate)
    }

    fn build_extra_data(&self, candidate: &Self::Skipped) -> Option<Self::ExtraData> {
        ai_candidate_extra_data_with_ranking(
            candidate.extra_data.clone(),
            candidate.ranking.as_ref(),
        )
    }

    fn generate_candidate_id(&self) -> String {
        Uuid::new_v4().to_string()
    }

    async fn persist_skipped_candidate(
        &self,
        candidate: &Self::Skipped,
        candidate_index: u32,
        generated_candidate_id: &str,
        extra_data: Option<Self::ExtraData>,
    ) -> Result<(), Self::Error> {
        persist_skipped_local_execution_candidate(
            self.state,
            self.trace_id,
            self.user_id,
            self.api_key_id,
            &candidate.candidate,
            candidate_index,
            generated_candidate_id,
            self.required_capabilities,
            candidate.skip_reason,
            extra_data,
            self.error_context,
            self.record_runtime_miss_diagnostic,
        )
        .await;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn materialize_local_execution_candidates_with_serving<F, G>(
    state: PlannerAppState<'_>,
    trace_id: &str,
    client_api_format: &str,
    require_streaming: bool,
    request_operation: Option<&str>,
    requested_model: Option<&str>,
    auth_snapshot: Option<&GatewayAuthApiKeySnapshot>,
    client_session_affinity: Option<&ClientSessionAffinity>,
    required_capabilities: Option<&Value>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    sticky_session_token: Option<&str>,
    request_auth_channel: Option<&str>,
    persistence_policy: LocalCandidatePersistencePolicy<'_>,
    candidates: Vec<SchedulerMinimalCandidateSelectionCandidate>,
    preselection_skipped: Vec<SkippedLocalExecutionCandidate>,
    resolution_mode: LocalCandidateResolutionMode,
    model_directive_policy: Option<&crate::system_features::ModelDirectivePolicySnapshot>,
    thinking_level: Option<AntigravityThinkingLevel>,
    build_available_extra_data: F,
    decorate_skipped_candidate: G,
) -> AiCandidateMaterializationOutcome<LocalExecutionCandidateAttempt>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
    G: Fn(SkippedLocalExecutionCandidate) -> SkippedLocalExecutionCandidate + Send + Sync,
{
    let scheduler_cache_affinity_enabled =
        scheduler_cache_affinity_enabled(state, routing_policy).await;
    quarantine_static_endpoint_capability_skips(
        state.app(),
        client_api_format,
        require_streaming,
        request_operation,
        &preselection_skipped,
    );
    let port = GatewayLocalCandidateMaterializationPort {
        state,
        trace_id,
        client_api_format,
        require_streaming,
        request_operation,
        requested_model,
        auth_snapshot,
        client_session_affinity,
        required_capabilities,
        routing_policy,
        sticky_session_token,
        request_auth_channel,
        persistence_policy,
        resolution_mode,
        model_directive_policy,
        thinking_level,
        scheduler_cache_affinity_enabled,
        build_available_extra_data,
        decorate_skipped_candidate,
    };

    match run_ai_candidate_materialization(&port, candidates, preselection_skipped).await {
        Ok(outcome) => outcome,
        Err(error) => match error {},
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_local_execution_candidate_attempt_source_with_serving<'a, F, G>(
    state: PlannerAppState<'a>,
    trace_id: &str,
    client_api_format: &str,
    require_streaming: bool,
    request_operation: Option<&str>,
    requested_model: Option<&str>,
    auth_snapshot: Option<&GatewayAuthApiKeySnapshot>,
    client_session_affinity: Option<&ClientSessionAffinity>,
    required_capabilities: Option<&Value>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    sticky_session_token: Option<&str>,
    request_auth_channel: Option<&str>,
    persistence_policy: LocalCandidatePersistencePolicy<'_>,
    candidates: Vec<SchedulerMinimalCandidateSelectionCandidate>,
    preselection_skipped: Vec<SkippedLocalExecutionCandidate>,
    resolution_mode: LocalCandidateResolutionMode,
    model_directive_policy: Option<&crate::system_features::ModelDirectivePolicySnapshot>,
    thinking_level: Option<AntigravityThinkingLevel>,
    build_available_extra_data: F,
    decorate_skipped_candidate: G,
) -> (LocalExecutionCandidateAttemptSource<'a>, usize)
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
    G: Fn(SkippedLocalExecutionCandidate) -> SkippedLocalExecutionCandidate + Send + Sync,
{
    // 逐账号模型解析使用调用方冻结的指令策略语义；显式关闭指令的静态路径传 None，
    // 保持原始请求名，绝不从全局配置推断。
    let scheduler_cache_affinity_enabled =
        scheduler_cache_affinity_enabled(state, routing_policy).await;
    let _ = build_available_extra_data;
    let (candidates, resolved_skipped) = resolve_and_rank_logical_local_execution_candidates(
        state,
        candidates,
        client_api_format,
        requested_model,
        auth_snapshot,
        client_session_affinity,
        required_capabilities,
        routing_policy,
        sticky_session_token,
        request_auth_channel,
        resolution_mode,
    )
    .await;
    quarantine_static_endpoint_capability_skips(
        state.app(),
        client_api_format,
        require_streaming,
        request_operation,
        &resolved_skipped,
    );
    let skipped_candidate_count = preselection_skipped.len() + resolved_skipped.len();
    let skipped_candidates = preselection_skipped
        .into_iter()
        .chain(resolved_skipped)
        .map(decorate_skipped_candidate)
        .collect::<Vec<_>>();
    let candidate_count = candidates.len() + skipped_candidate_count;

    if scheduler_cache_affinity_enabled {
        remember_first_local_candidate_affinity(
            state,
            auth_snapshot,
            client_session_affinity,
            client_api_format,
            requested_model,
            routing_policy,
            &candidates,
        );
    }
    persist_skipped_local_execution_candidates_with_context(
        state.app(),
        trace_id,
        persistence_policy.skipped,
        u32::try_from(candidates.len()).unwrap_or(u32::MAX),
        attach_routing_trace_to_skipped_candidates(
            routing_policy,
            client_api_format,
            u32::try_from(candidates.len()).unwrap_or(u32::MAX),
            skipped_candidates,
        ),
    )
    .await;

    let (items, _) = build_logical_candidate_items(
        state,
        candidates,
        0,
        Some(trace_id),
        persistence_policy.skipped.record_runtime_miss_diagnostic,
        sticky_session_token,
        requested_model,
        request_operation,
        model_directive_policy,
        thinking_level,
        request_auth_channel,
        routing_policy,
        Some(PoolGroupExhaustionPersistenceContext::new(
            state.app().clone(),
            trace_id,
            persistence_policy.skipped,
            client_api_format,
            routing_policy,
        )),
    );

    (
        LocalExecutionCandidateAttemptSource {
            items,
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: Some(state.app()),
            client_api_format: Some(client_api_format.to_ascii_lowercase()),
            require_streaming,
            request_operation: request_operation.map(ToOwned::to_owned),
            runtime_miss_trace_id: persistence_policy
                .skipped
                .record_runtime_miss_diagnostic
                .then(|| trace_id.to_string()),
        },
        candidate_count,
    )
}

/// 与预选同源的指令路由模型：复用 `resolve_model_directive_routing_model` 的单一实现，
/// 仅在指令策略对该格式生效时返回基座模型；策略关闭或非指令名返回空，调用方沿用
/// 原始请求名，绝不自行剥离后缀。
fn model_directive_routing_model_for(
    policy: &crate::system_features::ModelDirectivePolicySnapshot,
    candidate_api_format: &str,
    requested_model: &str,
) -> Option<String> {
    super::candidate_source::resolve_model_directive_routing_model(
        policy,
        candidate_api_format,
        requested_model,
    )
}

fn build_logical_candidate_items<'a>(
    state: PlannerAppState<'a>,
    candidates: Vec<EligibleLocalExecutionCandidate>,
    starting_candidate_index: u32,
    trace_id: Option<&str>,
    record_runtime_miss_diagnostic: bool,
    sticky_session_token: Option<&str>,
    requested_model: Option<&str>,
    request_operation: Option<&str>,
    model_directive_policy: Option<&crate::system_features::ModelDirectivePolicySnapshot>,
    thinking_level: Option<AntigravityThinkingLevel>,
    request_auth_channel: Option<&str>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    pool_exhaustion_persistence: Option<PoolGroupExhaustionPersistenceContext>,
) -> (VecDeque<LocalExecutionCandidateAttemptSourceItem<'a>>, u32) {
    let mut items = VecDeque::new();
    let mut next_candidate_index = starting_candidate_index;
    for candidate in candidates {
        let candidate_index = next_candidate_index;
        next_candidate_index = next_candidate_index.saturating_add(1);
        match candidate.kind {
            LocalExecutionCandidateKind::SingleKey => {
                let attempts = build_unpersisted_local_execution_candidate_attempts(
                    candidate,
                    candidate_index,
                );
                if !attempts.is_empty() {
                    items.push_back(LocalExecutionCandidateAttemptSourceItem::Static {
                        attempts: dispatch_sequence_from_attempts(attempts.into()),
                    });
                }
            }
            LocalExecutionCandidateKind::PoolGroup => {
                // 逐账号模型解析使用与预选一致的指令路由模型快照（每组格式各自解析）。
                let routing_model = model_directive_policy.zip(requested_model).and_then(
                    |(policy, requested_model)| {
                        model_directive_routing_model_for(
                            policy,
                            candidate.candidate.endpoint_api_format.as_str(),
                            requested_model,
                        )
                    },
                );
                let cursor = PoolKeyCursor::new_with_routing_policy(
                    state,
                    candidate,
                    sticky_session_token,
                    requested_model,
                    request_auth_channel,
                    routing_policy,
                )
                .with_request_operation(request_operation)
                .with_routing_model(routing_model.as_deref())
                .with_thinking_level(thinking_level);
                let cursor = if let Some(trace_id) = trace_id {
                    cursor
                        .with_diagnostic_request_id(Some(trace_id))
                        .with_runtime_miss_diagnostic(trace_id, record_runtime_miss_diagnostic)
                } else {
                    cursor
                };
                items.push_back(LocalExecutionCandidateAttemptSourceItem::Pool {
                    cursor,
                    candidate_index,
                    pending_attempts: DispatchSequence::new(Vec::new()),
                    pool_exhaustion_persistence: pool_exhaustion_persistence.clone(),
                });
            }
        }
    }
    (items, next_candidate_index)
}

/// 构造请求模型的分页尝试源；同格式模式仅扫描客户端格式，其他文本模式保留跨格式后备链。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_lazy_requested_model_execution_candidate_attempt_source_with_serving<
    'a,
    F,
    G,
>(
    state: PlannerAppState<'a>,
    model_directive_policy: &crate::system_features::ModelDirectivePolicySnapshot,
    trace_id: &str,
    client_api_format: &str,
    requested_model: &str,
    request_operation: Option<&str>,
    require_streaming: bool,
    auth_snapshot: &GatewayAuthApiKeySnapshot,
    client_session_affinity: Option<&ClientSessionAffinity>,
    required_capabilities: Option<&Value>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    sticky_session_token: Option<&str>,
    request_auth_channel: Option<&str>,
    persistence_policy: LocalCandidatePersistencePolicy<'_>,
    use_api_format_alias_match: bool,
    key_mode: LocalCandidatePreselectionKeyMode,
    same_format_only: bool,
    resolution_mode: LocalCandidateResolutionMode,
    thinking_level: Option<AntigravityThinkingLevel>,
    build_available_extra_data: F,
    decorate_skipped_candidate: G,
) -> (LocalExecutionCandidateAttemptSource<'a>, usize)
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync + 'a,
    G: Fn(SkippedLocalExecutionCandidate) -> SkippedLocalExecutionCandidate + Send + Sync + 'a,
{
    let scheduler_cache_affinity_enabled =
        scheduler_cache_affinity_enabled(state, routing_policy).await;
    let _ = build_available_extra_data;
    let decorate_skipped_candidate = Arc::new(decorate_skipped_candidate);
    let record_runtime_miss_diagnostic = persistence_policy.skipped.record_runtime_miss_diagnostic;
    let mut page_cursor = LocalCandidatePreselectionPageCursor::new(
        state,
        model_directive_policy,
        client_api_format,
        requested_model,
        request_operation,
        require_streaming,
        required_capabilities,
        auth_snapshot,
        routing_policy,
        client_session_affinity,
        request_auth_channel,
        use_api_format_alias_match,
        key_mode,
        sticky_session_token.is_none(),
        Some(trace_id),
    )
    .await
    .with_thinking_level(thinking_level);
    if same_format_only {
        page_cursor.restrict_to_client_api_format();
    }
    let mut cursor = RequestedModelAttemptPageCursor {
        state,
        trace_id: trace_id.to_string(),
        client_api_format: client_api_format.to_string(),
        requested_model: requested_model.to_string(),
        auth_snapshot: auth_snapshot.clone(),
        client_session_affinity: client_session_affinity.cloned(),
        required_capabilities: required_capabilities.cloned(),
        routing_policy: routing_policy.cloned(),
        sticky_session_token: sticky_session_token.map(str::to_string),
        request_auth_channel: request_auth_channel.map(str::to_string),
        skipped_user_id: persistence_policy.skipped.user_id.to_string(),
        skipped_api_key_id: persistence_policy.skipped.api_key_id.to_string(),
        skipped_required_capabilities: persistence_policy.skipped.required_capabilities.cloned(),
        skipped_error_context: persistence_policy.skipped.error_context,
        record_runtime_miss_diagnostic,
        resolution_mode,
        decorate_skipped_candidate,
        model_directive_policy: model_directive_policy.clone(),
        thinking_level,
        page_cursor,
        pending_ranked_candidates: VecDeque::new(),
        pending_items: VecDeque::new(),
        skipped_provider_ids: BTreeSet::new(),
        skipped_endpoint_ids: BTreeSet::new(),
        skipped_credential_ids: BTreeSet::new(),
        candidate_count: 0,
        next_candidate_index: 0,
        remembered_affinity: false,
        scheduler_cache_affinity_enabled,
        require_streaming,
        auth_api_key_concurrency_wait_deadline: None,
        deferred_error: None,
    };
    if let Err(error) = cursor.load_next_page().await {
        cursor.deferred_error = Some(error);
    }
    let candidate_count = cursor.candidate_count;
    let mut items = VecDeque::new();
    if !cursor.pending_ranked_candidates.is_empty()
        || !cursor.pending_items.is_empty()
        || cursor.deferred_error.is_some()
    {
        items.push_back(
            LocalExecutionCandidateAttemptSourceItem::RequestedModelPage {
                cursor: Box::new(cursor),
            },
        );
    }
    (
        LocalExecutionCandidateAttemptSource {
            items,
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: Some(state.app()),
            client_api_format: Some(client_api_format.to_ascii_lowercase()),
            require_streaming,
            request_operation: request_operation.map(ToOwned::to_owned),
            runtime_miss_trace_id: record_runtime_miss_diagnostic.then(|| trace_id.to_string()),
        },
        candidate_count,
    )
}

#[derive(Debug, Clone)]
/// 已分配全局候选序号但尚未读取 transport 的待尝试项。
struct PendingRankedLocalExecutionCandidate {
    /// transport-free 的全局排序候选。
    candidate: RankedLocalExecutionCandidate,
    /// 持久化与执行诊断使用的稳定候选序号。
    candidate_index: u32,
}

struct RequestedModelAttemptPageCursor<'a> {
    state: PlannerAppState<'a>,
    trace_id: String,
    client_api_format: String,
    requested_model: String,
    auth_snapshot: GatewayAuthApiKeySnapshot,
    client_session_affinity: Option<ClientSessionAffinity>,
    required_capabilities: Option<Value>,
    routing_policy: Option<ResolvedRoutingPolicy>,
    sticky_session_token: Option<String>,
    request_auth_channel: Option<String>,
    skipped_user_id: String,
    skipped_api_key_id: String,
    skipped_required_capabilities: Option<Value>,
    skipped_error_context: &'static str,
    record_runtime_miss_diagnostic: bool,
    resolution_mode: LocalCandidateResolutionMode,
    decorate_skipped_candidate: DecorateSkippedCandidateFn<'a>,
    /// 惰性源构建时固定的指令策略快照；池组逐账号模型解析使用它，不逐页重读。
    model_directive_policy: crate::system_features::ModelDirectivePolicySnapshot,
    /// 请求级 thinking 档位；档位敏感请求绕过解析页缓存。
    thinking_level: Option<AntigravityThinkingLevel>,
    page_cursor: LocalCandidatePreselectionPageCursor<'a>,
    /// 全局排序后的轻量候选；仅弹出当前项后才允许 hydration。
    pending_ranked_candidates: VecDeque<PendingRankedLocalExecutionCandidate>,
    pending_items: VecDeque<LocalExecutionCandidateAttemptSourceItem<'a>>,
    skipped_provider_ids: BTreeSet<String>,
    skipped_endpoint_ids: BTreeSet<String>,
    skipped_credential_ids: BTreeSet<String>,
    candidate_count: usize,
    next_candidate_index: u32,
    remembered_affinity: bool,
    scheduler_cache_affinity_enabled: bool,
    require_streaming: bool,
    auth_api_key_concurrency_wait_deadline: Option<Instant>,
    deferred_error: Option<GatewayError>,
}

impl<'a> RequestedModelAttemptPageCursor<'a> {
    fn skip_provider(&mut self, provider_id: &str) {
        self.skipped_provider_ids.insert(provider_id.to_string());
    }

    fn skip_endpoint(&mut self, endpoint_id: &str) {
        self.skipped_endpoint_ids.insert(endpoint_id.to_string());
    }

    fn skip_credential(&mut self, key_id: &str) {
        self.skipped_credential_ids.insert(key_id.to_string());
    }

    async fn next_attempt(
        &mut self,
    ) -> Result<Option<LocalExecutionCandidateAttempt>, GatewayError> {
        if let Some(error) = self.deferred_error.take() {
            return Err(error);
        }
        loop {
            let runtime_miss_trace_id = self
                .record_runtime_miss_diagnostic
                .then_some(self.trace_id.as_str());
            if let Some(attempt) = pop_attempt_from_items(
                &mut self.pending_items,
                &self.skipped_provider_ids,
                &self.skipped_endpoint_ids,
                &self.skipped_credential_ids,
                Some(self.state.app()),
                Some(&self.client_api_format),
                self.require_streaming,
                self.page_cursor.resolved_page_cache_request_operation(),
                runtime_miss_trace_id,
            )
            .await
            {
                return Ok(Some(attempt));
            }
            if let Some(pending) = self.pop_next_ranked_candidate() {
                match hydrate_ranked_local_execution_candidate(
                    self.state,
                    pending.candidate,
                    &self.client_api_format,
                    Some(&self.requested_model),
                    self.routing_policy.as_ref(),
                    self.request_auth_channel.as_deref(),
                    self.resolution_mode,
                )
                .await
                {
                    Ok(candidate) => {
                        self.push_hydrated_candidate(candidate, pending.candidate_index);
                    }
                    Err(skipped) => {
                        self.persist_hydration_skip(pending.candidate_index, skipped)
                            .await;
                    }
                }
                continue;
            }
            if !self.load_next_page().await? {
                return Ok(None);
            }
        }
    }

    /// 弹出下一个未被请求级跳过或能力隔离命中的轻量候选，不触发 transport 读取。
    fn pop_next_ranked_candidate(&mut self) -> Option<PendingRankedLocalExecutionCandidate> {
        while let Some(pending) = self.pending_ranked_candidates.pop_front() {
            let candidate = &pending.candidate.candidate;
            if self.skipped_provider_ids.contains(&candidate.provider_id)
                || self.skipped_endpoint_ids.contains(&candidate.endpoint_id)
                || self.skipped_credential_ids.contains(&candidate.key_id)
            {
                continue;
            }
            if self.state.app().endpoint_capability_is_quarantined(
                &candidate.model_id,
                &candidate.endpoint_id,
                &candidate.key_id,
                &self.client_api_format,
                self.require_streaming,
                self.page_cursor.resolved_page_cache_request_operation(),
            ) {
                self.record_endpoint_capability_quarantine_skip();
                continue;
            }
            return Some(pending);
        }
        None
    }

    fn record_endpoint_capability_quarantine_skip(&self) {
        if !self.record_runtime_miss_diagnostic {
            return;
        }
        record_local_runtime_candidate_skip_reason(
            self.state.app(),
            &self.trace_id,
            ENDPOINT_CAPABILITY_QUARANTINED_SKIP_REASON,
        );
    }

    /// 将唯一已 hydration 的候选接入原有 SingleKey/Pool 尝试序列。
    fn push_hydrated_candidate(
        &mut self,
        candidate: EligibleLocalExecutionCandidate,
        candidate_index: u32,
    ) {
        if self.scheduler_cache_affinity_enabled && !self.remembered_affinity {
            remember_first_local_candidate_affinity(
                self.state,
                Some(&self.auth_snapshot),
                self.client_session_affinity.as_ref(),
                &self.client_api_format,
                Some(&self.requested_model),
                self.routing_policy.as_ref(),
                std::slice::from_ref(&candidate),
            );
            self.remembered_affinity = true;
        }
        let (items, _) = build_logical_candidate_items(
            self.state,
            vec![candidate],
            candidate_index,
            Some(&self.trace_id),
            self.record_runtime_miss_diagnostic,
            self.sticky_session_token.as_deref(),
            Some(&self.requested_model),
            self.page_cursor.resolved_page_cache_request_operation(),
            Some(&self.model_directive_policy),
            self.thinking_level,
            self.request_auth_channel.as_deref(),
            self.routing_policy.as_ref(),
            Some(PoolGroupExhaustionPersistenceContext {
                app: self.state.app().clone(),
                trace_id: self.trace_id.clone(),
                user_id: self.skipped_user_id.clone(),
                api_key_id: self.skipped_api_key_id.clone(),
                required_capabilities: self.skipped_required_capabilities.clone(),
                error_context: self.skipped_error_context,
                client_api_format: self.client_api_format.clone(),
                routing_policy: self.routing_policy.clone(),
            }),
        );
        self.pending_items.extend(items);
    }

    /// 持久化选中候选在完整 transport 门禁中的失败，并继续既有全局后备顺序。
    async fn persist_hydration_skip(
        &self,
        candidate_index: u32,
        skipped: SkippedLocalExecutionCandidate,
    ) {
        quarantine_static_endpoint_capability_skips(
            self.state.app(),
            &self.client_api_format,
            self.require_streaming,
            self.page_cursor.resolved_page_cache_request_operation(),
            std::slice::from_ref(&skipped),
        );
        let skipped = (self.decorate_skipped_candidate)(skipped);
        persist_skipped_local_execution_candidates_with_context(
            self.state.app(),
            &self.trace_id,
            LocalSkippedCandidatePersistenceContext {
                user_id: self.skipped_user_id.as_str(),
                api_key_id: self.skipped_api_key_id.as_str(),
                required_capabilities: self.skipped_required_capabilities.as_ref(),
                error_context: self.skipped_error_context,
                record_runtime_miss_diagnostic: self.record_runtime_miss_diagnostic,
            },
            candidate_index,
            attach_routing_trace_to_skipped_candidates(
                self.routing_policy.as_ref(),
                &self.client_api_format,
                candidate_index,
                vec![skipped],
            ),
        )
        .await;
    }

    async fn load_next_page(&mut self) -> Result<bool, GatewayError> {
        loop {
            let page_started_at = std::time::Instant::now();
            let page = match self.page_cursor.next_page().await {
                Ok(Some(page)) => page,
                Ok(None) => {
                    observe_gateway_stage_ms(
                        "candidate_page_load",
                        page_started_at.elapsed().as_millis() as u64,
                    );
                    return Ok(false);
                }
                Err(error) => {
                    observe_gateway_stage_ms(
                        "candidate_page_load",
                        page_started_at.elapsed().as_millis() as u64,
                    );
                    return Err(error);
                }
            };
            observe_gateway_stage_ms(
                "candidate_page_load",
                page_started_at.elapsed().as_millis() as u64,
            );

            if page_is_exact_auth_api_key_concurrency_limited(&page) {
                if self.wait_for_auth_api_key_concurrency_retry().await? {
                    continue;
                }
                self.persist_final_auth_api_key_concurrency_skips(page.skipped_candidates)
                    .await;
                return Ok(false);
            }

            let resolve_started_at = std::time::Instant::now();
            let (candidates, resolved_skipped, resolved_from_cache) =
                resolve_priority_candidate_page_with_cache(self, page.candidates).await;
            observe_gateway_stage_ms(
                "candidate_page_resolve",
                resolve_started_at.elapsed().as_millis() as u64,
            );
            let page_skipped_count = page.skipped_candidates.len();
            let skipped_candidates = page
                .skipped_candidates
                .into_iter()
                .chain(
                    resolved_skipped
                        .into_iter()
                        .map(UnmaterializedSkippedLocalExecutionCandidate::into_skipped),
                )
                .map(|skipped| (self.decorate_skipped_candidate)(skipped))
                .collect::<Vec<_>>();
            let fresh_skipped_slice = if resolved_from_cache {
                &skipped_candidates[..page_skipped_count]
            } else {
                &skipped_candidates[..]
            };
            if !fresh_skipped_slice.is_empty() {
                let observed_at_ms = current_unix_ms();
                let skip_diagnostics = fresh_skipped_slice
                    .iter()
                    .filter(|skipped| !skipped.candidate.routing_facts.provider_pool_enabled)
                    .filter_map(|skipped| {
                        crate::key_diagnostics::build_scheduling_skip_diagnostic_from_skipped_candidate(
                            skipped,
                            Some(self.trace_id.as_str()),
                            Some(self.requested_model.as_str()),
                            observed_at_ms,
                        )
                    })
                    .collect::<Vec<_>>();
                if !skip_diagnostics.is_empty() {
                    crate::key_diagnostics::record_provider_key_diagnostics(
                        self.state.app(),
                        &skip_diagnostics,
                        "candidate_page_skip",
                    )
                    .await;
                }
            }
            let skipped_candidate_count = skipped_candidates.len();
            self.candidate_count = self
                .candidate_count
                .saturating_add(candidates.len() + skipped_candidate_count);
            let starting_candidate_index = self.next_candidate_index;
            let ranked_candidate_count = candidates.len();
            self.next_candidate_index = self
                .next_candidate_index
                .saturating_add(u32::try_from(ranked_candidate_count).unwrap_or(u32::MAX))
                .saturating_add(u32::try_from(skipped_candidate_count).unwrap_or(u32::MAX));
            self.pending_ranked_candidates
                .extend(
                    candidates
                        .into_iter()
                        .enumerate()
                        .map(|(offset, candidate)| PendingRankedLocalExecutionCandidate {
                            candidate,
                            candidate_index: starting_candidate_index
                                .saturating_add(u32::try_from(offset).unwrap_or(u32::MAX)),
                        }),
                );
            if !self.pending_ranked_candidates.is_empty() {
                return Ok(true);
            }
            let skipped_starting_candidate_index = starting_candidate_index;
            let skipped_persistence = LocalSkippedCandidatePersistenceContext {
                user_id: self.skipped_user_id.as_str(),
                api_key_id: self.skipped_api_key_id.as_str(),
                required_capabilities: self.skipped_required_capabilities.as_ref(),
                error_context: self.skipped_error_context,
                record_runtime_miss_diagnostic: self.record_runtime_miss_diagnostic,
            };
            persist_skipped_local_execution_candidates_with_context(
                self.state.app(),
                &self.trace_id,
                skipped_persistence,
                skipped_starting_candidate_index,
                attach_routing_trace_to_skipped_candidates(
                    self.routing_policy.as_ref(),
                    &self.client_api_format,
                    skipped_starting_candidate_index,
                    skipped_candidates,
                ),
            )
            .await;
        }
    }

    async fn wait_for_auth_api_key_concurrency_retry(&mut self) -> Result<bool, GatewayError> {
        let now = Instant::now();
        let deadline = *self
            .auth_api_key_concurrency_wait_deadline
            .get_or_insert(now + AUTH_API_KEY_CONCURRENCY_WAIT_BUDGET);
        if !crate::scheduler::candidate::wait_for_auth_api_key_concurrency_retry(
            self.state.app(),
            Some(&self.auth_snapshot),
            deadline,
            AUTH_API_KEY_CONCURRENCY_RETRY_DELAY,
        )
        .await?
        {
            return Ok(false);
        }
        self.page_cursor.restart_scan();
        Ok(true)
    }

    async fn persist_final_auth_api_key_concurrency_skips(
        &mut self,
        skipped_candidates: Vec<SkippedLocalExecutionCandidate>,
    ) {
        let skipped_candidates = skipped_candidates
            .into_iter()
            .map(|skipped| (self.decorate_skipped_candidate)(skipped))
            .collect::<Vec<_>>();
        let skipped_candidate_count = skipped_candidates.len();
        self.candidate_count = self.candidate_count.saturating_add(skipped_candidate_count);
        let skipped_persistence = LocalSkippedCandidatePersistenceContext {
            user_id: self.skipped_user_id.as_str(),
            api_key_id: self.skipped_api_key_id.as_str(),
            required_capabilities: self.skipped_required_capabilities.as_ref(),
            error_context: self.skipped_error_context,
            record_runtime_miss_diagnostic: self.record_runtime_miss_diagnostic,
        };
        persist_skipped_local_execution_candidates_with_context(
            self.state.app(),
            &self.trace_id,
            skipped_persistence,
            self.next_candidate_index,
            attach_routing_trace_to_skipped_candidates(
                self.routing_policy.as_ref(),
                &self.client_api_format,
                self.next_candidate_index,
                skipped_candidates,
            ),
        )
        .await;
        self.next_candidate_index = self
            .next_candidate_index
            .saturating_add(u32::try_from(skipped_candidate_count).unwrap_or(u32::MAX));
    }
}

fn page_is_exact_auth_api_key_concurrency_limited(
    page: &AiCandidatePreselectionOutcome<
        SchedulerMinimalCandidateSelectionCandidate,
        SkippedLocalExecutionCandidate,
    >,
) -> bool {
    page.candidates.is_empty()
        && !page.skipped_candidates.is_empty()
        && page
            .skipped_candidates
            .iter()
            .all(|skipped| is_auth_api_key_concurrency_limit_skip_reason(skipped.skip_reason))
}

async fn pop_attempt_from_items(
    items: &mut VecDeque<LocalExecutionCandidateAttemptSourceItem<'_>>,
    skipped_provider_ids: &BTreeSet<String>,
    skipped_endpoint_ids: &BTreeSet<String>,
    skipped_credential_ids: &BTreeSet<String>,
    state: Option<&AppState>,
    client_api_format: Option<&str>,
    require_streaming: bool,
    request_operation: Option<&str>,
    runtime_miss_trace_id: Option<&str>,
) -> Option<LocalExecutionCandidateAttempt> {
    loop {
        let front = items.front_mut()?;
        match front {
            LocalExecutionCandidateAttemptSourceItem::Static { attempts } => {
                if dispatch_sequence_candidate_is_skipped(
                    attempts,
                    skipped_provider_ids,
                    skipped_endpoint_ids,
                    skipped_credential_ids,
                ) {
                    items.pop_front();
                    continue;
                }
                if let Some(attempt) = next_attempt_from_dispatch_sequence(attempts) {
                    if dispatch_sequence_exhausted(attempts) {
                        items.pop_front();
                    }
                    if attempt_is_runtime_quarantined(
                        state,
                        client_api_format,
                        require_streaming,
                        request_operation,
                        &attempt,
                    ) {
                        record_endpoint_capability_quarantine_skip(state, runtime_miss_trace_id);
                        continue;
                    }
                    return Some(attempt);
                }
                items.pop_front();
            }
            LocalExecutionCandidateAttemptSourceItem::Pool {
                cursor,
                candidate_index,
                pending_attempts,
                pool_exhaustion_persistence,
            } => {
                if skipped_provider_ids.contains(cursor.provider_id())
                    || skipped_endpoint_ids.contains(cursor.endpoint_id())
                {
                    items.pop_front();
                    continue;
                }
                if dispatch_sequence_candidate_is_skipped(
                    pending_attempts,
                    skipped_provider_ids,
                    skipped_endpoint_ids,
                    skipped_credential_ids,
                ) {
                    *pending_attempts = DispatchSequence::new(Vec::new());
                }
                if let Some(attempt) = next_attempt_from_dispatch_sequence(pending_attempts) {
                    if attempt_is_runtime_quarantined(
                        state,
                        client_api_format,
                        require_streaming,
                        request_operation,
                        &attempt,
                    ) {
                        record_endpoint_capability_quarantine_skip(state, runtime_miss_trace_id);
                        continue;
                    }
                    return Some(attempt);
                }
                let Some(candidate) = cursor.next_key().await else {
                    if let Some(skipped) = cursor.exhausted_group_skipped_candidate() {
                        persist_pool_group_exhaustion_skipped_candidate(
                            pool_exhaustion_persistence.as_ref(),
                            *candidate_index,
                            skipped,
                        )
                        .await;
                    }
                    cursor.log_exhausted();
                    let _ = cursor.take_skipped_candidates();
                    items.pop_front();
                    continue;
                };
                if candidate_is_skipped(
                    &candidate,
                    skipped_provider_ids,
                    skipped_endpoint_ids,
                    skipped_credential_ids,
                ) {
                    continue;
                }
                *pending_attempts = dispatch_sequence_from_attempts(
                    build_unpersisted_local_execution_candidate_attempts(
                        candidate,
                        *candidate_index,
                    )
                    .into(),
                );
            }
            LocalExecutionCandidateAttemptSourceItem::RequestedModelPage { .. } => {
                items.pop_front();
            }
        }
    }
}

async fn scheduler_cache_affinity_enabled(
    state: PlannerAppState<'_>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
) -> bool {
    scheduler_ordering_config_for_routing_policy(routing_policy).scheduling_mode
        == SchedulerSchedulingMode::CacheAffinity
}

pub(crate) fn remember_first_local_candidate_affinity(
    state: PlannerAppState<'_>,
    auth_snapshot: Option<&GatewayAuthApiKeySnapshot>,
    client_session_affinity: Option<&ClientSessionAffinity>,
    client_api_format: &str,
    requested_model: Option<&str>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    candidates: &[EligibleLocalExecutionCandidate],
) {
    let Some(first_candidate) = candidates.first() else {
        return;
    };
    let affinity_requested_model = requested_model
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(first_candidate.candidate.global_model_name.as_str());
    remember_scheduler_affinity_for_candidate_with_routing_policy_at_epoch(
        state,
        auth_snapshot,
        client_session_affinity,
        client_api_format,
        affinity_requested_model,
        &first_candidate.candidate,
        routing_policy,
        first_candidate.orchestration.scheduler_affinity_epoch,
    );
}

async fn resolve_priority_candidate_page_with_cache(
    cursor: &RequestedModelAttemptPageCursor<'_>,
    page_candidates: Vec<SchedulerMinimalCandidateSelectionCandidate>,
) -> (
    Vec<RankedLocalExecutionCandidate>,
    Vec<UnmaterializedSkippedLocalExecutionCandidate>,
    bool,
) {
    if !should_cache_resolved_candidate_page(cursor) {
        let (candidates, resolved_skipped) = resolve_and_rank_logical_local_candidate_snapshots(
            cursor.state,
            page_candidates,
            &cursor.client_api_format,
            Some(&cursor.requested_model),
            Some(&cursor.auth_snapshot),
            cursor.client_session_affinity.as_ref(),
            cursor.required_capabilities.as_ref(),
            cursor.routing_policy.as_ref(),
            cursor.request_auth_channel.as_deref(),
        )
        .await;
        return (candidates, resolved_skipped, false);
    }

    let key = CandidateResolvedPageCacheKey::new(
        &cursor.requested_model,
        cursor.page_cursor.resolved_page_cache_request_operation(),
        &cursor.client_api_format,
        true,
        &cursor.auth_snapshot,
        cursor.required_capabilities.as_ref(),
        cursor.routing_policy.as_ref(),
        cursor.request_auth_channel.as_deref(),
        cursor.state.app().scheduler_affinity_epoch(),
        cursor.page_cursor.resolved_page_cache_preselection_mode(),
        cursor
            .page_cursor
            .resolved_page_cache_use_api_format_alias_match(),
        cursor.client_session_affinity.as_ref(),
        cursor
            .page_cursor
            .resolved_page_cache_model_directive_policy_hash(),
        cursor.resolution_mode,
    );
    let page_candidates_for_fallback = page_candidates;
    let app = cursor.state.app();
    let cache = app.candidate_resolved_page_cache.clone();
    let ttl = candidate_page_cache_ttl_from_env();
    let stale_ttl = candidate_page_cache_stale_ttl(ttl);
    // Keep request-owned planner inputs borrowed until the cache tells us a
    // cold load or stale refresh is actually needed. Fresh hits must not pay
    // for deep copies of candidate pages and auth/routing snapshots.
    let client_api_format = cursor.client_api_format.as_str();
    let requested_model = cursor.requested_model.as_str();
    let auth_snapshot = &cursor.auth_snapshot;
    let client_session_affinity = cursor.client_session_affinity.as_ref();
    let required_capabilities = cursor.required_capabilities.as_ref();
    let routing_policy = cursor.routing_policy.as_ref();
    let request_auth_channel = cursor.request_auth_channel.as_deref();
    let resolution_mode = cursor.resolution_mode;
    let loaded_fresh = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let loaded_fresh_for_cold = loaded_fresh.clone();
    let cached = cache
        .get_or_load_once_stale_while_revalidating(
            key,
            ttl,
            stale_ttl,
            || {
                loaded_fresh_for_cold.store(true, std::sync::atomic::Ordering::Release);
                resolve_candidate_page_snapshot(
                    (*app).clone(),
                    page_candidates_for_fallback.clone(),
                    client_api_format.to_owned(),
                    requested_model.to_owned(),
                    auth_snapshot.clone(),
                    client_session_affinity.cloned(),
                    required_capabilities.cloned(),
                    routing_policy.cloned(),
                    request_auth_channel.map(ToOwned::to_owned),
                    resolution_mode,
                )
            },
            || {
                resolve_candidate_page_snapshot(
                    (*app).clone(),
                    page_candidates_for_fallback.clone(),
                    client_api_format.to_owned(),
                    requested_model.to_owned(),
                    auth_snapshot.clone(),
                    client_session_affinity.cloned(),
                    required_capabilities.cloned(),
                    routing_policy.cloned(),
                    request_auth_channel.map(ToOwned::to_owned),
                    resolution_mode,
                )
            },
            CacheLoadObserver::new()
                .on_hit(record_candidate_page_resolve_cache_hit)
                .on_miss(record_candidate_page_resolve_cache_miss)
                .on_load(record_candidate_page_resolve_cache_load)
                .on_follower_wait(record_candidate_page_resolve_cache_follower_wait),
        )
        .await
        .unwrap_or(None);

    match cached {
        Some(snapshot) => (
            snapshot.candidates.clone(),
            snapshot.resolved_skipped.clone(),
            !loaded_fresh.load(std::sync::atomic::Ordering::Acquire),
        ),
        None => {
            if page_candidates_for_fallback.is_empty() {
                return (Vec::new(), Vec::new(), false);
            }
            let (candidates, resolved_skipped) =
                resolve_and_rank_logical_local_candidate_snapshots(
                    cursor.state,
                    page_candidates_for_fallback,
                    &cursor.client_api_format,
                    Some(&cursor.requested_model),
                    Some(&cursor.auth_snapshot),
                    cursor.client_session_affinity.as_ref(),
                    cursor.required_capabilities.as_ref(),
                    cursor.routing_policy.as_ref(),
                    cursor.request_auth_channel.as_deref(),
                )
                .await;
            (candidates, resolved_skipped, false)
        }
    }
}

async fn resolve_candidate_page_snapshot(
    app: AppState,
    page_candidates: Vec<SchedulerMinimalCandidateSelectionCandidate>,
    client_api_format: String,
    requested_model: String,
    auth_snapshot: GatewayAuthApiKeySnapshot,
    client_session_affinity: Option<ClientSessionAffinity>,
    required_capabilities: Option<Value>,
    routing_policy: Option<ResolvedRoutingPolicy>,
    request_auth_channel: Option<String>,
    _resolution_mode: LocalCandidateResolutionMode,
) -> Result<Option<Arc<CandidateResolvedPageSnapshot>>, GatewayError> {
    let state = PlannerAppState::new(&app);
    let (candidates, resolved_skipped) = resolve_and_rank_logical_local_candidate_snapshots(
        state,
        page_candidates,
        &client_api_format,
        Some(&requested_model),
        Some(&auth_snapshot),
        client_session_affinity.as_ref(),
        required_capabilities.as_ref(),
        routing_policy.as_ref(),
        request_auth_channel.as_deref(),
    )
    .await;
    Ok(Some(Arc::new(CandidateResolvedPageSnapshot {
        candidates,
        resolved_skipped,
    })))
}

fn should_cache_resolved_candidate_page(cursor: &RequestedModelAttemptPageCursor<'_>) -> bool {
    // 路由聚合页包含按请求动态计算的全局排序与后备链，继续按合同绕过 resolved-page 缓存；
    // 无路由策略时缓存值也只包含未 hydration 的轻量候选。
    // 动态档位请求的候选模型随账号变化，缓存会跨档位泄漏，因此同样绕过。
    cursor.thinking_level.is_none()
        && cursor.routing_policy.is_none()
        && cursor.sticky_session_token.is_none()
        && cursor
            .page_cursor
            .should_cache_current_priority_resolved_page()
}

fn should_persist_available_local_candidate(eligible: &EligibleLocalExecutionCandidate) -> bool {
    ai_should_persist_available_candidate_for_pool_key(eligible.orchestration.pool_key_index)
}

fn should_persist_skipped_local_candidate(candidate: &SkippedLocalExecutionCandidate) -> bool {
    let is_pool_candidate = candidate
        .transport
        .as_ref()
        .map(|transport| {
            admin_provider_pool_config_from_config_value(transport.provider.config.as_ref())
                .is_some()
        })
        .unwrap_or(candidate.candidate.routing_facts.provider_pool_enabled);
    ai_should_persist_skipped_candidate_for_pool_membership(is_pool_candidate)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_available_local_execution_candidates<F>(
    state: PlannerAppState<'_>,
    trace_id: &str,
    user_id: &str,
    api_key_id: &str,
    required_capabilities: Option<&Value>,
    candidates: Vec<EligibleLocalExecutionCandidate>,
    error_context: &'static str,
    build_extra_data: F,
) -> Vec<LocalExecutionCandidateAttempt>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    let port = GatewayAvailableCandidatePersistencePort {
        state,
        trace_id,
        user_id,
        api_key_id,
        required_capabilities,
        error_context,
        created_at_unix_ms: current_unix_ms(),
        build_extra_data,
    };

    match run_ai_available_candidate_persistence(&port, candidates).await {
        Ok(attempts) => attempts,
        Err(error) => match error {},
    }
}

pub(crate) async fn persist_available_local_execution_candidates_with_context<F>(
    state: PlannerAppState<'_>,
    trace_id: &str,
    context: LocalAvailableCandidatePersistenceContext<'_>,
    candidates: Vec<EligibleLocalExecutionCandidate>,
    build_extra_data: F,
) -> Vec<LocalExecutionCandidateAttempt>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    persist_available_local_execution_candidates(
        state,
        trace_id,
        context.user_id,
        context.api_key_id,
        context.required_capabilities,
        candidates,
        context.error_context,
        build_extra_data,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn materialize_logical_local_execution_candidate_attempts<F>(
    state: PlannerAppState<'_>,
    trace_id: &str,
    context: LocalAvailableCandidatePersistenceContext<'_>,
    record_runtime_miss_diagnostic: bool,
    candidates: Vec<EligibleLocalExecutionCandidate>,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    client_api_format: &str,
    sticky_session_token: Option<&str>,
    requested_model: Option<&str>,
    request_operation: Option<&str>,
    model_directive_policy: Option<&crate::system_features::ModelDirectivePolicySnapshot>,
    thinking_level: Option<AntigravityThinkingLevel>,
    request_auth_channel: Option<&str>,
    build_extra_data: &F,
) -> Vec<LocalExecutionCandidateAttempt>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    let mut attempts = Vec::new();

    for (candidate_index, candidate) in candidates.into_iter().enumerate() {
        let candidate_index = u32::try_from(candidate_index).unwrap_or(u32::MAX);
        match candidate.kind {
            LocalExecutionCandidateKind::SingleKey => {
                attempts.extend(
                    persist_available_local_execution_candidate_at_index(
                        state,
                        trace_id,
                        context,
                        candidate,
                        candidate_index,
                        routing_policy,
                        client_api_format,
                        build_extra_data,
                    )
                    .await,
                );
            }
            LocalExecutionCandidateKind::PoolGroup => {
                // 逐账号模型解析使用调用方冻结的指令策略语义（每组格式各自解析）；
                // None 表示不做指令路由，保持原始请求名。
                let routing_model = model_directive_policy.zip(requested_model).and_then(
                    |(policy, requested_model)| {
                        model_directive_routing_model_for(
                            policy,
                            candidate.candidate.endpoint_api_format.as_str(),
                            requested_model,
                        )
                    },
                );
                let mut cursor = PoolKeyCursor::new_with_routing_policy(
                    state,
                    candidate,
                    sticky_session_token,
                    requested_model,
                    request_auth_channel,
                    routing_policy,
                )
                .with_request_operation(request_operation)
                .with_routing_model(routing_model.as_deref())
                .with_thinking_level(thinking_level)
                .with_diagnostic_request_id(Some(trace_id))
                .with_runtime_miss_diagnostic(trace_id, record_runtime_miss_diagnostic);
                let attempt_count_before_pool = attempts.len();
                while let Some(candidate) = cursor.next_key().await {
                    attempts.extend(build_unpersisted_local_execution_candidate_attempts(
                        candidate,
                        candidate_index,
                    ));
                }
                let _ = cursor.take_skipped_candidates();
                if attempts.len() == attempt_count_before_pool {
                    let skipped = cursor.exhausted_group_skipped_candidate();
                    cursor.log_exhausted();
                    if let Some(skipped) = skipped {
                        let pool_exhaustion_context = PoolGroupExhaustionPersistenceContext::new(
                            state.app().clone(),
                            trace_id,
                            LocalSkippedCandidatePersistenceContext {
                                user_id: context.user_id,
                                api_key_id: context.api_key_id,
                                required_capabilities: context.required_capabilities,
                                error_context: context.error_context,
                                record_runtime_miss_diagnostic: false,
                            },
                            client_api_format,
                            routing_policy,
                        );
                        persist_pool_group_exhaustion_skipped_candidate(
                            Some(&pool_exhaustion_context),
                            candidate_index,
                            skipped,
                        )
                        .await;
                    }
                }
            }
        }
    }

    attempts
}

/// 将一个可用候选按固定索引持久化为单次初始尝试；同 Key 重试不在此预展开。
async fn persist_available_local_execution_candidate_at_index<F>(
    state: PlannerAppState<'_>,
    trace_id: &str,
    context: LocalAvailableCandidatePersistenceContext<'_>,
    candidate: EligibleLocalExecutionCandidate,
    candidate_index: u32,
    routing_policy: Option<&ResolvedRoutingPolicy>,
    client_api_format: &str,
    build_extra_data: &F,
) -> Vec<LocalExecutionCandidateAttempt>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    // 每个候选只物化一次；失败后由执行循环按需派生同 Key 重试。
    let extra_data = ai_candidate_extra_data_with_ranking(
        available_candidate_base_extra_data_with_dispatch_ref(&candidate, build_extra_data),
        candidate.ranking.as_ref(),
    );
    let extra_data = attach_routing_trace_to_extra_data(
        routing_policy,
        client_api_format,
        &candidate.candidate,
        candidate.kind,
        candidate.ranking.as_ref(),
        None,
        Some(candidate_index),
        extra_data,
    );
    let retry_index = effective_retry_index(0, candidate.orchestration.pool_key_index);
    let generated_candidate_id = Uuid::new_v4().to_string();
    let candidate_id = if should_persist_available_local_candidate(&candidate) {
        state
            .persist_available_local_candidate(
                trace_id,
                context.user_id,
                context.api_key_id,
                &candidate.candidate,
                candidate_index,
                retry_index,
                generated_candidate_id.as_str(),
                context.required_capabilities,
                extra_data,
                current_unix_ms(),
                context.error_context,
            )
            .await
    } else {
        generated_candidate_id
    };

    vec![LocalExecutionCandidateAttempt {
        eligible: candidate,
        candidate_index,
        retry_index,
        candidate_id,
    }]
}

fn available_candidate_extra_data_with_dispatch_ref<F>(
    candidate: &EligibleLocalExecutionCandidate,
    build_extra_data: &F,
) -> Option<Value>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    ai_candidate_extra_data_with_ranking(
        available_candidate_base_extra_data_with_dispatch_ref(candidate, build_extra_data),
        candidate.ranking.as_ref(),
    )
}

fn available_candidate_base_extra_data_with_dispatch_ref<F>(
    candidate: &EligibleLocalExecutionCandidate,
    build_extra_data: &F,
) -> Option<Value>
where
    F: Fn(&EligibleLocalExecutionCandidate) -> Option<Value> + Send + Sync,
{
    let dispatch_ref = serde_json::to_value(dispatch_ref_for_local_candidate(candidate)).ok()?;
    let mut object = match build_extra_data(candidate) {
        Some(Value::Object(object)) => object,
        Some(value) => {
            let mut object = serde_json::Map::new();
            object.insert("extra".to_string(), value);
            object
        }
        None => serde_json::Map::new(),
    };
    object.insert("dispatch_ref".to_string(), dispatch_ref);
    Some(Value::Object(object))
}

fn attach_routing_trace_to_skipped_candidates(
    routing_policy: Option<&ResolvedRoutingPolicy>,
    client_api_format: &str,
    starting_candidate_index: u32,
    skipped_candidates: Vec<SkippedLocalExecutionCandidate>,
) -> Vec<SkippedLocalExecutionCandidate> {
    skipped_candidates
        .into_iter()
        .enumerate()
        .map(|(offset, skipped)| {
            let selected_order =
                starting_candidate_index.saturating_add(u32::try_from(offset).unwrap_or(u32::MAX));
            attach_routing_trace_to_skipped_candidate(
                routing_policy,
                client_api_format,
                selected_order,
                skipped,
            )
        })
        .collect()
}

fn attach_routing_trace_to_skipped_candidate(
    routing_policy: Option<&ResolvedRoutingPolicy>,
    client_api_format: &str,
    selected_order: u32,
    mut skipped_candidate: SkippedLocalExecutionCandidate,
) -> SkippedLocalExecutionCandidate {
    let is_pool_candidate = skipped_candidate
        .transport
        .as_ref()
        .map(|transport| {
            admin_provider_pool_config_from_config_value(transport.provider.config.as_ref())
                .is_some()
        })
        .unwrap_or(
            skipped_candidate
                .candidate
                .routing_facts
                .provider_pool_enabled,
        );
    let kind = if is_pool_candidate {
        LocalExecutionCandidateKind::PoolGroup
    } else {
        LocalExecutionCandidateKind::SingleKey
    };
    skipped_candidate.extra_data = attach_routing_trace_to_extra_data(
        routing_policy,
        client_api_format,
        &skipped_candidate.candidate,
        kind,
        skipped_candidate.ranking.as_ref(),
        Some(skipped_candidate.skip_reason),
        Some(selected_order),
        skipped_candidate.extra_data,
    );
    skipped_candidate
}

#[allow(clippy::too_many_arguments)]
fn attach_routing_trace_to_extra_data(
    routing_policy: Option<&ResolvedRoutingPolicy>,
    client_api_format: &str,
    candidate: &SchedulerMinimalCandidateSelectionCandidate,
    kind: LocalExecutionCandidateKind,
    ranking: Option<&SchedulerRankingOutcome>,
    skip_reason: Option<&'static str>,
    selected_order: Option<u32>,
    extra_data: Option<Value>,
) -> Option<Value> {
    let Some(policy) = routing_policy else {
        return extra_data;
    };
    let routing_trace = routing_trace_for_candidate(
        policy,
        client_api_format,
        candidate,
        kind,
        ranking,
        skip_reason,
        selected_order,
    );
    Some(merge_routing_trace_into_extra_data(
        extra_data,
        routing_trace,
    ))
}

fn merge_routing_trace_into_extra_data(
    extra_data: Option<Value>,
    routing_trace: RoutingDecisionTrace,
) -> Value {
    let mut object = match extra_data {
        Some(Value::Object(object)) => object,
        Some(value) => {
            let mut object = serde_json::Map::new();
            object.insert("extra".to_string(), value);
            object
        }
        None => serde_json::Map::new(),
    };
    object.insert(
        "routing_trace".to_string(),
        serde_json::json!(routing_trace),
    );
    Value::Object(object)
}

/// 生成候选应用路由覆盖前后的排序轨迹，包含实际 API 格式维度。
fn routing_trace_for_candidate(
    policy: &ResolvedRoutingPolicy,
    client_api_format: &str,
    candidate: &SchedulerMinimalCandidateSelectionCandidate,
    kind: LocalExecutionCandidateKind,
    ranking: Option<&SchedulerRankingOutcome>,
    skip_reason: Option<&'static str>,
    selected_order: Option<u32>,
) -> RoutingDecisionTrace {
    let candidate_kind = routing_candidate_kind(kind);
    let mut trace = crate::routing::build_routing_trace_seed(policy, client_api_format);
    trace.global_candidates.push(RoutingCandidateTrace {
        candidate_kind,
        provider_id: candidate.provider_id.clone(),
        endpoint_id: candidate.endpoint_id.clone(),
        model_id: candidate.model_id.clone(),
        key_id: match candidate_kind {
            CandidateKind::Provider => Some(candidate.key_id.clone()),
            CandidateKind::PoolGroup => None,
        },
        ranking_vector: rank_vector_for_candidate(
            &policy.ranking_overlay,
            &RoutingCandidateFacts {
                candidate_kind,
                provider_id: candidate.provider_id.clone(),
                endpoint_id: candidate.endpoint_id.clone(),
                model_id: candidate.model_id.clone(),
                key_id: match candidate_kind {
                    CandidateKind::Provider => Some(candidate.key_id.clone()),
                    CandidateKind::PoolGroup => None,
                },
                api_format: Some(candidate.endpoint_api_format.clone()),
                provider_priority: candidate.provider_priority,
                key_priority: candidate
                    .key_global_priority_for_format
                    .unwrap_or(candidate.key_internal_priority),
            },
        ),
        skip_reason: skip_reason.map(str::to_string),
        selected_order,
    });
    if let Some(ranking) = ranking {
        trace.runtime_facts.cache_affinity_hit = ranking.promoted_by == Some("cached_affinity");
    }
    trace
}

fn routing_candidate_kind(kind: LocalExecutionCandidateKind) -> CandidateKind {
    match kind {
        LocalExecutionCandidateKind::SingleKey => CandidateKind::Provider,
        LocalExecutionCandidateKind::PoolGroup => CandidateKind::PoolGroup,
    }
}

fn dispatch_sequence_from_attempts(
    attempts: Vec<LocalExecutionCandidateAttempt>,
) -> DispatchSequence<LocalExecutionCandidateAttempt> {
    DispatchSequence::new(
        attempts
            .into_iter()
            .map(|attempt| DispatchSequenceItem {
                candidate_index: attempt.candidate_index,
                retry_index: attempt.retry_index,
                candidate: attempt,
                mark: aether_dispatch_core::DispatchSequenceMark::Pending,
            })
            .collect(),
    )
}

fn group_static_attempts_by_dispatch_candidate(
    attempts: Vec<LocalExecutionCandidateAttempt>,
) -> Vec<Vec<LocalExecutionCandidateAttempt>> {
    let mut groups: Vec<Vec<LocalExecutionCandidateAttempt>> = Vec::new();
    for attempt in attempts {
        let belongs_to_current_group =
            groups
                .last()
                .and_then(|group| group.last())
                .is_some_and(|current| {
                    current.candidate_index == attempt.candidate_index
                        && current.eligible.candidate.provider_id
                            == attempt.eligible.candidate.provider_id
                        && current.eligible.candidate.endpoint_id
                            == attempt.eligible.candidate.endpoint_id
                        && current.eligible.candidate.key_id == attempt.eligible.candidate.key_id
                });
        if belongs_to_current_group {
            groups
                .last_mut()
                .expect("current static attempt group should exist")
                .push(attempt);
        } else {
            groups.push(vec![attempt]);
        }
    }
    groups
}

fn pending_attempts_from_dispatch_sequence(
    sequence: &DispatchSequence<LocalExecutionCandidateAttempt>,
) -> Vec<LocalExecutionCandidateAttempt> {
    sequence
        .items()
        .iter()
        .filter(|item| item.mark == aether_dispatch_core::DispatchSequenceMark::Pending)
        .map(|item| item.candidate.clone())
        .collect()
}

fn next_attempt_from_dispatch_sequence(
    sequence: &mut DispatchSequence<LocalExecutionCandidateAttempt>,
) -> Option<LocalExecutionCandidateAttempt> {
    let attempt = sequence.next()?.candidate.clone();
    let _ = sequence.mark_succeeded();
    Some(attempt)
}

fn dispatch_sequence_candidate_is_skipped(
    sequence: &DispatchSequence<LocalExecutionCandidateAttempt>,
    skipped_provider_ids: &BTreeSet<String>,
    skipped_endpoint_ids: &BTreeSet<String>,
    skipped_credential_ids: &BTreeSet<String>,
) -> bool {
    sequence.peek_current().is_some_and(|item| {
        candidate_is_skipped(
            &item.candidate.eligible,
            skipped_provider_ids,
            skipped_endpoint_ids,
            skipped_credential_ids,
        )
    })
}

fn candidate_is_skipped(
    candidate: &EligibleLocalExecutionCandidate,
    skipped_provider_ids: &BTreeSet<String>,
    skipped_endpoint_ids: &BTreeSet<String>,
    skipped_credential_ids: &BTreeSet<String>,
) -> bool {
    skipped_provider_ids.contains(&candidate.candidate.provider_id)
        || skipped_endpoint_ids.contains(&candidate.candidate.endpoint_id)
        || skipped_credential_ids.contains(&candidate.candidate.key_id)
}

fn dispatch_sequence_exhausted(
    sequence: &mut DispatchSequence<LocalExecutionCandidateAttempt>,
) -> bool {
    sequence.next().is_none()
}

/// 为无需持久化的候选只构造一个初始尝试，重试由执行循环延迟派生。
fn build_unpersisted_local_execution_candidate_attempts(
    candidate: EligibleLocalExecutionCandidate,
    candidate_index: u32,
) -> VecDeque<LocalExecutionCandidateAttempt> {
    // 每个候选只预建一次；失败后由执行循环按需派生同 Key 重试。
    let retry_index = effective_retry_index(0, candidate.orchestration.pool_key_index);
    VecDeque::from([LocalExecutionCandidateAttempt {
        eligible: candidate,
        candidate_index,
        retry_index,
        candidate_id: Uuid::new_v4().to_string(),
    }])
}

async fn persist_pool_group_exhaustion_skipped_candidate(
    context: Option<&PoolGroupExhaustionPersistenceContext>,
    candidate_index: u32,
    skipped: SkippedLocalExecutionCandidate,
) {
    let Some(context) = context else {
        return;
    };
    let skipped = attach_routing_trace_to_skipped_candidate(
        context.routing_policy.as_ref(),
        &context.client_api_format,
        candidate_index,
        skipped,
    );
    let extra_data =
        ai_candidate_extra_data_with_ranking(skipped.extra_data.clone(), skipped.ranking.as_ref());
    let candidate_id = Uuid::new_v4().to_string();
    persist_skipped_local_execution_candidate(
        &context.app,
        &context.trace_id,
        &context.user_id,
        &context.api_key_id,
        &skipped.candidate,
        candidate_index,
        candidate_id.as_str(),
        context.required_capabilities.as_ref(),
        skipped.skip_reason,
        extra_data,
        context.error_context,
        false,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_skipped_local_execution_candidate(
    state: &AppState,
    trace_id: &str,
    user_id: &str,
    api_key_id: &str,
    candidate: &SchedulerMinimalCandidateSelectionCandidate,
    candidate_index: u32,
    candidate_id: &str,
    required_capabilities: Option<&Value>,
    skip_reason: &'static str,
    extra_data: Option<Value>,
    error_context: &'static str,
    record_runtime_miss_diagnostic: bool,
) {
    if record_runtime_miss_diagnostic {
        record_local_runtime_candidate_skip_reason(state, trace_id, skip_reason);
    }

    PlannerAppState::new(state)
        .persist_skipped_local_candidate(
            trace_id,
            user_id,
            api_key_id,
            candidate,
            candidate_index,
            0,
            candidate_id,
            required_capabilities,
            skip_reason,
            extra_data,
            current_unix_ms(),
            error_context,
        )
        .await;
}

pub(crate) async fn mark_skipped_local_execution_candidate(
    state: &AppState,
    trace_id: &str,
    context: LocalSkippedCandidatePersistenceContext<'_>,
    candidate: &SchedulerMinimalCandidateSelectionCandidate,
    candidate_index: u32,
    candidate_id: &str,
    skip_reason: &'static str,
) {
    persist_skipped_local_execution_candidate(
        state,
        trace_id,
        context.user_id,
        context.api_key_id,
        candidate,
        candidate_index,
        candidate_id,
        context.required_capabilities,
        skip_reason,
        None,
        context.error_context,
        context.record_runtime_miss_diagnostic,
    )
    .await;
}

pub(crate) async fn mark_skipped_local_execution_candidate_with_extra_data(
    state: &AppState,
    trace_id: &str,
    context: LocalSkippedCandidatePersistenceContext<'_>,
    candidate: &SchedulerMinimalCandidateSelectionCandidate,
    candidate_index: u32,
    candidate_id: &str,
    skip_reason: &'static str,
    extra_data: Option<Value>,
) {
    persist_skipped_local_execution_candidate(
        state,
        trace_id,
        context.user_id,
        context.api_key_id,
        candidate,
        candidate_index,
        candidate_id,
        context.required_capabilities,
        skip_reason,
        extra_data,
        context.error_context,
        context.record_runtime_miss_diagnostic,
    )
    .await;
}

pub(crate) async fn mark_skipped_local_execution_candidate_with_failure_diagnostic(
    state: &AppState,
    trace_id: &str,
    context: LocalSkippedCandidatePersistenceContext<'_>,
    candidate: &SchedulerMinimalCandidateSelectionCandidate,
    candidate_index: u32,
    candidate_id: &str,
    skip_reason: &'static str,
    diagnostic: CandidateFailureDiagnostic,
) {
    mark_skipped_local_execution_candidate_with_extra_data(
        state,
        trace_id,
        context,
        candidate,
        candidate_index,
        candidate_id,
        skip_reason,
        Some(diagnostic.to_extra_data()),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_skipped_local_execution_candidates(
    state: &AppState,
    trace_id: &str,
    user_id: &str,
    api_key_id: &str,
    required_capabilities: Option<&Value>,
    starting_candidate_index: u32,
    skipped_candidates: Vec<SkippedLocalExecutionCandidate>,
    error_context: &'static str,
    record_runtime_miss_diagnostic: bool,
) {
    let port = GatewaySkippedCandidatePersistencePort {
        state,
        trace_id,
        user_id,
        api_key_id,
        required_capabilities,
        error_context,
        record_runtime_miss_diagnostic,
    };

    match run_ai_skipped_candidate_persistence(&port, starting_candidate_index, skipped_candidates)
        .await
    {
        Ok(()) => {}
        Err(error) => match error {},
    }
}

pub(crate) async fn persist_skipped_local_execution_candidates_with_context(
    state: &AppState,
    trace_id: &str,
    context: LocalSkippedCandidatePersistenceContext<'_>,
    starting_candidate_index: u32,
    skipped_candidates: Vec<SkippedLocalExecutionCandidate>,
) {
    persist_skipped_local_execution_candidates(
        state,
        trace_id,
        context.user_id,
        context.api_key_id,
        context.required_capabilities,
        starting_candidate_index,
        skipped_candidates,
        context.error_context,
        context.record_runtime_miss_diagnostic,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use aether_crypto::DEVELOPMENT_ENCRYPTION_KEY;
    use aether_data::repository::auth::InMemoryAuthApiKeySnapshotRepository;
    use aether_data::repository::auth::StoredAuthApiKeySnapshot;
    use aether_data::repository::candidate_selection::InMemoryMinimalCandidateSelectionReadRepository;
    use aether_data::repository::candidates::InMemoryRequestCandidateRepository;
    use aether_data::repository::provider_catalog::InMemoryProviderCatalogReadRepository;
    use aether_data_contracts::repository::candidate_selection::StoredMinimalCandidateSelectionRow;
    use aether_data_contracts::repository::candidates::RequestCandidateStatus;
    use aether_data_contracts::repository::provider_catalog::{
        ProviderCatalogKeyListQuery, ProviderCatalogReadRepository, StoredProviderCatalogEndpoint,
        StoredProviderCatalogKey, StoredProviderCatalogKeyMaintenanceSummary,
        StoredProviderCatalogKeyPage, StoredProviderCatalogKeyStats, StoredProviderCatalogProvider,
    };
    use aether_data_contracts::DataLayerError;
    use aether_provider_transport::snapshot::{
        GatewayProviderTransportEndpoint, GatewayProviderTransportKey,
        GatewayProviderTransportProvider,
    };
    use aether_routing_core::{
        MutationPlan, RankingOverlay, ResolvedRoutingPolicy, RoutingSchedulingMode,
        RoutingSetPriorityMode,
    };
    use aether_scheduler_core::{
        build_scheduler_affinity_cache_key_for_api_key_id,
        SchedulerMinimalCandidateSelectionCandidate, SchedulerPriorityMode, SchedulerRankingMode,
        SchedulerRankingOutcome,
    };
    use serde_json::json;

    use super::*;
    use crate::ai_serving::planner::runtime_miss::apply_local_runtime_candidate_terminal_reason;
    use crate::data::GatewayDataState;
    use crate::orchestration::LocalExecutionCandidateMetadata;
    use crate::scheduler::affinity::SCHEDULER_AFFINITY_TTL;
    use crate::LocalExecutionRuntimeMissDiagnostic;

    /// 统计 transport hydration 的普通 Key 读取，同时让预选强读保持独立计数。
    struct CountingProviderCatalogReadRepository {
        inner: InMemoryProviderCatalogReadRepository,
        transport_key_reads: Arc<AtomicUsize>,
        missing_transport_key_ids: BTreeSet<String>,
    }

    #[async_trait]
    impl ProviderCatalogReadRepository for CountingProviderCatalogReadRepository {
        async fn list_providers(
            &self,
            active_only: bool,
        ) -> Result<Vec<StoredProviderCatalogProvider>, DataLayerError> {
            self.inner.list_providers(active_only).await
        }

        async fn list_providers_by_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogProvider>, DataLayerError> {
            self.inner.list_providers_by_ids(provider_ids).await
        }

        async fn list_endpoints_by_ids(
            &self,
            endpoint_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogEndpoint>, DataLayerError> {
            self.inner.list_endpoints_by_ids(endpoint_ids).await
        }

        async fn list_endpoints_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogEndpoint>, DataLayerError> {
            self.inner
                .list_endpoints_by_provider_ids(provider_ids)
                .await
        }

        async fn list_keys_by_ids(
            &self,
            key_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogKey>, DataLayerError> {
            self.transport_key_reads.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .inner
                .list_keys_by_ids(key_ids)
                .await?
                .into_iter()
                .filter(|key| !self.missing_transport_key_ids.contains(&key.id))
                .collect())
        }

        async fn list_keys_by_ids_strong(
            &self,
            key_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogKey>, DataLayerError> {
            self.inner.list_keys_by_ids(key_ids).await
        }

        async fn list_keys_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogKey>, DataLayerError> {
            self.inner.list_keys_by_provider_ids(provider_ids).await
        }

        async fn list_key_summaries_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogKey>, DataLayerError> {
            self.inner
                .list_key_summaries_by_provider_ids(provider_ids)
                .await
        }

        async fn list_key_maintenance_summaries_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogKeyMaintenanceSummary>, DataLayerError> {
            self.inner
                .list_key_maintenance_summaries_by_provider_ids(provider_ids)
                .await
        }

        async fn list_auth_maintenance_candidates_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<
            Vec<
                aether_data_contracts::repository::provider_catalog::StoredProviderCatalogAuthMaintenanceCandidate,
            >,
            DataLayerError,
        >{
            self.inner
                .list_auth_maintenance_candidates_by_provider_ids(provider_ids)
                .await
        }

        async fn list_keys_page(
            &self,
            query: &ProviderCatalogKeyListQuery,
        ) -> Result<StoredProviderCatalogKeyPage, DataLayerError> {
            self.inner.list_keys_page(query).await
        }

        async fn list_key_stats_by_provider_ids(
            &self,
            provider_ids: &[String],
        ) -> Result<Vec<StoredProviderCatalogKeyStats>, DataLayerError> {
            self.inner
                .list_key_stats_by_provider_ids(provider_ids)
                .await
        }
    }

    fn sample_candidate(key_id: &str) -> SchedulerMinimalCandidateSelectionCandidate {
        SchedulerMinimalCandidateSelectionCandidate {
            provider_id: "provider-1".to_string(),
            provider_name: "provider-1".to_string(),
            provider_type: "codex".to_string(),
            provider_priority: 10,
            endpoint_id: "endpoint-1".to_string(),
            endpoint_api_format: "openai:chat".to_string(),
            key_id: key_id.to_string(),
            key_name: key_id.to_string(),
            key_auth_type: "api_key".to_string(),
            key_internal_priority: 10,
            key_global_priority_for_format: Some(10),
            key_capabilities: None,
            routing_facts: Default::default(),
            model_id: "model-1".to_string(),
            global_model_id: "global-model-1".to_string(),
            global_model_name: "gpt-5".to_string(),
            selected_provider_model_name: "gpt-5".to_string(),
            supports_streaming: true,
            mapping_matched_model: None,
        }
    }

    /// 构造分页仓储使用的轻量候选行，确保真实 attempt source 测试不预装 transport。
    fn sample_candidate_row(key_id: &str, priority: i32) -> StoredMinimalCandidateSelectionRow {
        let mut routing_facts = aether_data_contracts::repository::candidate_selection::StoredMinimalCandidateRoutingFacts::default();
        routing_facts.key_auth_type_for_endpoint_format = "api_key".to_string();
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-1".to_string(),
            provider_name: "provider-1".to_string(),
            provider_type: "custom".to_string(),
            provider_priority: 0,
            provider_is_active: true,
            endpoint_id: "endpoint-1".to_string(),
            endpoint_api_format: "openai:chat".to_string(),
            endpoint_api_family: Some("openai".to_string()),
            endpoint_kind: Some("chat".to_string()),
            endpoint_is_active: true,
            key_id: key_id.to_string(),
            key_name: key_id.to_string(),
            key_auth_type: "api_key".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["openai:chat".to_string()]),
            key_allowed_models: None,
            key_capabilities: None,
            key_internal_priority: priority,
            key_global_priority_by_format: Some(json!({"openai:chat": priority})),
            routing_facts,
            model_id: "model-1".to_string(),
            global_model_id: "global-model-1".to_string(),
            global_model_name: "gpt-5".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gpt-5".to_string(),
            model_provider_model_mappings: None,
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_transport(
        key_id: &str,
        provider_config: Option<serde_json::Value>,
    ) -> Arc<crate::ai_serving::GatewayProviderTransportSnapshot> {
        Arc::new(crate::ai_serving::GatewayProviderTransportSnapshot {
            provider: GatewayProviderTransportProvider {
                id: "provider-1".to_string(),
                name: "provider-1".to_string(),
                provider_type: "codex".to_string(),
                website: None,
                is_active: true,
                keep_priority_on_conversion: false,
                enable_format_conversion: false,
                concurrent_limit: None,
                max_retries: None,
                proxy: None,
                request_timeout_secs: None,
                stream_first_byte_timeout_secs: None,
                config: provider_config,
            },
            endpoint: GatewayProviderTransportEndpoint {
                id: "endpoint-1".to_string(),
                provider_id: "provider-1".to_string(),
                api_format: "openai:chat".to_string(),
                api_family: Some("openai".to_string()),
                endpoint_kind: Some("chat".to_string()),
                is_active: true,
                base_url: "https://example.com".to_string(),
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
                provider_id: "provider-1".to_string(),
                name: key_id.to_string(),
                auth_type: "api_key".to_string(),
                is_active: true,
                api_formats: Some(vec!["openai:chat".to_string()]),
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
                decrypted_auth_config: None,
            },
        })
    }

    /// 构造带可选 Pool Key 索引的最小可用候选，供物化数量测试复用。
    fn sample_eligible(
        key_id: &str,
        pool_key_index: Option<u32>,
    ) -> EligibleLocalExecutionCandidate {
        EligibleLocalExecutionCandidate {
            kind: LocalExecutionCandidateKind::SingleKey,
            candidate: sample_candidate(key_id),
            transport: sample_transport(
                key_id,
                pool_key_index.map(|_| json!({ "pool_advanced": {} })),
            ),
            provider_api_format: "openai:chat".to_string(),
            orchestration: LocalExecutionCandidateMetadata {
                candidate_group_id: pool_key_index.map(|_| "pool-group".to_string()),
                pool_key_index,
                pool_key_lease: None,
                scheduler_affinity_epoch: None,
                // 此处只验证持久化形状，不启用同 Key 重试。
                sticky_key_attempts: Some(1),
            },
            ranking: None,
        }
    }

    fn sample_auth_snapshot() -> GatewayAuthApiKeySnapshot {
        GatewayAuthApiKeySnapshot::from_stored(
            StoredAuthApiKeySnapshot::new(
                "user-1".to_string(),
                "alice".to_string(),
                Some("alice@example.com".to_string()),
                "user".to_string(),
                "local".to_string(),
                true,
                false,
                None,
                None,
                None,
                "api-key-1".to_string(),
                Some("default".to_string()),
                true,
                false,
                false,
                Some(60),
                Some(5),
                Some(4_102_444_800),
                None,
                None,
                None,
            )
            .expect("stored auth snapshot should build"),
            0,
        )
    }

    fn no_extra_data(_: &EligibleLocalExecutionCandidate) -> Option<Value> {
        None
    }

    fn identity_skipped_candidate(
        candidate: SkippedLocalExecutionCandidate,
    ) -> SkippedLocalExecutionCandidate {
        candidate
    }

    /// 以逐 Key 绑定的凭据验证 2,048 条候选排序不读取 transport，失效首项仅在尝试时 hydration 后回退。
    #[tokio::test]
    async fn routed_ranking_hydrates_only_selected_candidates_in_fallback_order() {
        const CANDIDATE_COUNT: usize = 2_048;
        let provider = StoredProviderCatalogProvider::new(
            "provider-1".to_string(),
            "provider-1".to_string(),
            Some("https://provider.example".to_string()),
            "custom".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(true, false, false, None, None, None, None, None, None);
        let endpoint = StoredProviderCatalogEndpoint::new(
            "endpoint-1".to_string(),
            "provider-1".to_string(),
            "openai:chat".to_string(),
            Some("openai".to_string()),
            Some("chat".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://provider.example/v1".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build");
        // 只读候选夹具直接使用当前绑定格式，避免裸 Fernet 强读要求凭据迁移写入。
        let credential_state = AppState::new()
            .expect("credential state should build")
            .with_data_state_for_tests(
                GatewayDataState::disabled()
                    .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY),
            );
        let mut catalog_keys = Vec::with_capacity(CANDIDATE_COUNT);
        let mut rows = Vec::with_capacity(CANDIDATE_COUNT);
        for index in 0..CANDIDATE_COUNT {
            let key_id = format!("key-{index:04}");
            let encrypted_key = credential_state
                .seal_provider_catalog_key_api_key("provider-1", &key_id, "secret")
                .expect("test key should encrypt with its catalog binding");
            let mut key = StoredProviderCatalogKey::new(
                key_id.clone(),
                "provider-1".to_string(),
                key_id.clone(),
                "api_key".to_string(),
                None,
                true,
            )
            .expect("key should build")
            .with_transport_fields(
                Some(json!(["openai:chat"])),
                encrypted_key,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .expect("key transport should build");
            key.internal_priority = i32::try_from(index).expect("test index should fit i32");
            catalog_keys.push(key);

            rows.push(sample_candidate_row(
                &key_id,
                i32::try_from(index).expect("test index should fit i32"),
            ));
        }

        let transport_key_reads = Arc::new(AtomicUsize::new(0));
        let repository: Arc<dyn ProviderCatalogReadRepository> =
            Arc::new(CountingProviderCatalogReadRepository {
                inner: InMemoryProviderCatalogReadRepository::seed(
                    vec![provider],
                    vec![endpoint],
                    catalog_keys,
                ),
                transport_key_reads: Arc::clone(&transport_key_reads),
                missing_transport_key_ids: BTreeSet::from(["key-0000".to_string()]),
            });
        let candidate_repository: Arc<
            dyn aether_data_contracts::repository::candidate_selection::MinimalCandidateSelectionReadRepository,
        > = Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(rows));
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_provider_catalog_and_minimal_candidate_selection_for_tests(
                    repository,
                    candidate_repository,
                )
                .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY),
            );
        let state = PlannerAppState::new(&app);
        let routing_policy = ResolvedRoutingPolicy {
            billing_multiplier: 1.0,
            group_name: None,
            group_id: Some("routing-group-memory".to_string()),
            group_version: Some(1),
            selection_source: "test".to_string(),
            requested_model: "gpt-5".to_string(),
            resolved_model: "gpt-5".to_string(),
            priority_mode: RoutingSetPriorityMode::Provider,
            scheduling_mode: RoutingSchedulingMode::FixedOrder,
            keep_priority_on_conversion: false,
            sticky_key_attempts: 1,
            execution_policy: Default::default(),
            ranking_overlay: RankingOverlay::default(),
            mutation_plan: MutationPlan::default(),
            pool_policy_overrides: Default::default(),
            matched_rules: Vec::new(),
        };

        let auth_snapshot = sample_auth_snapshot();
        let model_directive_policy =
            crate::system_features::ModelDirectivePolicySnapshot::load(&app).await;
        let (mut source, candidate_count) =
            build_lazy_requested_model_execution_candidate_attempt_source_with_serving(
                state,
                &model_directive_policy,
                "trace-routed-lazy-hydration",
                "openai:chat",
                "gpt-5",
                None,
                false,
                &auth_snapshot,
                None,
                None,
                Some(&routing_policy),
                None,
                None,
                LocalCandidatePersistencePolicy {
                    available: LocalAvailableCandidatePersistenceContext {
                        user_id: "user-1",
                        api_key_id: "api-key-1",
                        required_capabilities: None,
                        error_context: "test available candidate persistence",
                    },
                    skipped: LocalSkippedCandidatePersistenceContext {
                        user_id: "user-1",
                        api_key_id: "api-key-1",
                        required_capabilities: None,
                        error_context: "test skipped candidate persistence",
                        record_runtime_miss_diagnostic: false,
                    },
                },
                false,
                LocalCandidatePreselectionKeyMode::ProviderEndpointKeyModel,
                false,
                LocalCandidateResolutionMode::Standard,
                None,
                no_extra_data,
                identity_skipped_candidate,
            )
            .await;
        // 预选错误会延迟到 next_attempt；仅计数失败时展示原错误，成功时不提前 hydration。
        assert_eq!(
            candidate_count,
            CANDIDATE_COUNT,
            "candidate loading failed before ranking: {:?}",
            source.next_attempt().await.map(|attempt| attempt.is_some()),
        );
        assert_eq!(transport_key_reads.load(Ordering::SeqCst), 0);

        let attempt = source
            .next_attempt()
            .await
            .expect("real attempt source should remain usable")
            .expect("fallback candidate should hydrate");
        assert_eq!(attempt.eligible.candidate.key_id, "key-0001");
        assert_eq!(transport_key_reads.load(Ordering::SeqCst), 2);
        assert!(source.drain_static_attempts().is_empty());
        assert_eq!(transport_key_reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn planner_static_skips_write_exact_quarantine_key() {
        let app = AppState::new().expect("state should build");
        let skipped = SkippedLocalExecutionCandidate {
            candidate: sample_candidate("key-1"),
            skip_reason: "transport_operation_unsupported",
            transport: None,
            ranking: None,
            extra_data: None,
        };

        quarantine_static_endpoint_capability_skips(
            &app,
            "gemini:files",
            true,
            Some("gemini_files_download"),
            &[skipped],
        );

        assert!(app.endpoint_capability_is_quarantined(
            "model-1",
            "endpoint-1",
            "key-1",
            "gemini:files",
            true,
            Some("gemini_files_download"),
        ));
        assert!(!app.endpoint_capability_is_quarantined(
            "model-1",
            "endpoint-1",
            "key-1",
            "gemini:files",
            false,
            Some("gemini_files_download"),
        ));
        assert!(!app.endpoint_capability_is_quarantined(
            "model-1",
            "endpoint-1",
            "key-1",
            "gemini:files",
            true,
            Some("gemini_files_upload"),
        ));
        assert!(!app.endpoint_capability_is_quarantined(
            "model-1",
            "endpoint-1",
            "key-2",
            "gemini:files",
            true,
            Some("gemini_files_download"),
        ));
    }

    #[tokio::test]
    async fn auth_concurrency_wait_paged_scan_retries_once_at_original_deadline() {
        let now = current_unix_ms();
        let active = serde_json::from_value(json!({
            "id": "active-candidate",
            "request_id": "active-request",
            "api_key_id": "api-key-1",
            "candidate_index": 0,
            "retry_index": 0,
            "status": "pending",
            "is_cached": false,
            "created_at_unix_ms": now,
            "started_at_unix_ms": now
        }))
        .expect("active candidate should build");
        let repository = Arc::new(InMemoryRequestCandidateRepository::seed([active]));
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_request_candidate_repository_for_tests(repository),
            );
        let mut auth_snapshot = sample_auth_snapshot();
        auth_snapshot.api_key_concurrent_limit = Some(1);
        let page_cursor = LocalCandidatePreselectionPageCursor::new(
            PlannerAppState::new(&app),
            &crate::system_features::ModelDirectivePolicySnapshot::default(),
            "openai:chat",
            "gpt-5",
            None,
            true,
            None,
            &auth_snapshot,
            None,
            None,
            None,
            false,
            LocalCandidatePreselectionKeyMode::ProviderEndpointKeyModel,
            true,
            Some("trace-auth-wait"),
        )
        .await;
        let mut cursor = RequestedModelAttemptPageCursor {
            state: PlannerAppState::new(&app),
            trace_id: "trace-auth-wait".to_string(),
            client_api_format: "openai:chat".to_string(),
            requested_model: "gpt-5".to_string(),
            auth_snapshot,
            client_session_affinity: None,
            required_capabilities: None,
            routing_policy: None,
            sticky_session_token: None,
            request_auth_channel: None,
            skipped_user_id: "user-1".to_string(),
            skipped_api_key_id: "api-key-1".to_string(),
            skipped_required_capabilities: None,
            skipped_error_context: "test auth wait",
            record_runtime_miss_diagnostic: false,
            resolution_mode: LocalCandidateResolutionMode::Standard,
            decorate_skipped_candidate: Arc::new(identity_skipped_candidate),
            model_directive_policy: crate::system_features::ModelDirectivePolicySnapshot::default(),
            thinking_level: None,
            page_cursor,
            pending_ranked_candidates: VecDeque::new(),
            pending_items: VecDeque::new(),
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            candidate_count: 0,
            next_candidate_index: 0,
            remembered_affinity: false,
            scheduler_cache_affinity_enabled: false,
            require_streaming: false,
            auth_api_key_concurrency_wait_deadline: None,
            deferred_error: None,
        };

        let started = Instant::now();
        let mut scan_restarts = 0;
        while cursor
            .wait_for_auth_api_key_concurrency_retry()
            .await
            .expect("auth wait should succeed")
        {
            scan_restarts += 1;
        }
        assert_eq!(
            scan_restarts, 1,
            "blocked polls must not restart page scans"
        );
        assert!(started.elapsed() >= AUTH_API_KEY_CONCURRENCY_WAIT_BUDGET);
        let original_deadline = cursor.auth_api_key_concurrency_wait_deadline;
        assert!(!cursor
            .wait_for_auth_api_key_concurrency_retry()
            .await
            .expect("expired auth wait should succeed"));
        assert_eq!(
            cursor.auth_api_key_concurrency_wait_deadline,
            original_deadline
        );
    }

    #[tokio::test]
    async fn pool_group_keys_are_not_persisted_as_available_before_attempt() {
        let repository = Arc::new(InMemoryRequestCandidateRepository::default());
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_request_candidate_repository_for_tests(Arc::clone(
                    &repository,
                )),
            )
            .without_request_candidate_queue_for_tests();

        let attempts = persist_available_local_execution_candidates(
            PlannerAppState::new(&app),
            "trace-pool-lazy",
            "user-1",
            "api-key-1",
            None,
            vec![
                sample_eligible("pool-key", Some(0)),
                sample_eligible("pool-key-internal", Some(1)),
                sample_eligible("normal-key", None),
            ],
            "persist should not fail",
            |_| None,
        )
        .await;

        assert_eq!(attempts.len(), 3);
        let stored = app
            .read_request_candidates_by_request_id("trace-pool-lazy")
            .await
            .expect("request candidates should read");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].key_id.as_deref(), Some("normal-key"));
        assert_eq!(stored[0].candidate_index, 2);
        assert!(stored[0]
            .extra_data
            .as_ref()
            .and_then(|value| value.get("dispatch_ref"))
            .is_none());
    }

    #[test]
    fn materialization_port_ignores_scheduler_affinity_when_cache_affinity_disabled() {
        let app = AppState::new().expect("state should build");
        let auth_snapshot = sample_auth_snapshot();
        let port = GatewayLocalCandidateMaterializationPort {
            state: PlannerAppState::new(&app),
            trace_id: "trace-affinity-disabled",
            client_api_format: "openai:chat",
            require_streaming: false,
            request_operation: None,
            requested_model: Some("gpt-5"),
            auth_snapshot: Some(&auth_snapshot),
            client_session_affinity: None,
            required_capabilities: None,
            routing_policy: None,
            sticky_session_token: None,
            request_auth_channel: None,
            persistence_policy: LocalCandidatePersistencePolicy {
                available: LocalAvailableCandidatePersistenceContext {
                    user_id: "user-1",
                    api_key_id: "api-key-1",
                    required_capabilities: None,
                    error_context: "test available",
                },
                skipped: LocalSkippedCandidatePersistenceContext {
                    user_id: "user-1",
                    api_key_id: "api-key-1",
                    required_capabilities: None,
                    error_context: "test skipped",
                    record_runtime_miss_diagnostic: false,
                },
            },
            resolution_mode: LocalCandidateResolutionMode::Standard,
            model_directive_policy: None,
            thinking_level: None,
            scheduler_cache_affinity_enabled: false,
            build_available_extra_data: no_extra_data,
            decorate_skipped_candidate: identity_skipped_candidate,
        };
        let candidate = sample_eligible("key-a", None);
        let cache_key =
            build_scheduler_affinity_cache_key_for_api_key_id("api-key-1", "openai:chat", "gpt-5")
                .expect("scheduler affinity cache key should build");

        aether_ai_serving::AiCandidateMaterializationPort::remember_first_candidate_affinity(
            &port,
            &[candidate],
        );

        assert!(app
            .read_scheduler_affinity_target(cache_key.as_str(), SCHEDULER_AFFINITY_TTL)
            .is_none());
    }

    /// 验证非路由显式亲和页可缓存，而粘性请求及全局路由聚合页始终绕过缓存。
    #[tokio::test]
    async fn resolved_candidate_page_cache_preserves_affinity_and_routed_page_boundaries() {
        let app = AppState::new().expect("state should build");
        let auth_snapshot = sample_auth_snapshot();
        let model_directive_policy =
            crate::system_features::ModelDirectivePolicySnapshot::default();
        let mut page_cursor = LocalCandidatePreselectionPageCursor::new(
            PlannerAppState::new(&app),
            &model_directive_policy,
            "openai:chat",
            "gpt-5",
            None,
            true,
            None,
            &auth_snapshot,
            None,
            None,
            None,
            false,
            LocalCandidatePreselectionKeyMode::ProviderEndpointKeyModel,
            true,
            Some("trace-no-session-affinity"),
        )
        .await;
        page_cursor.mark_priority_page_emitted_for_tests();
        let mut cursor = RequestedModelAttemptPageCursor {
            state: PlannerAppState::new(&app),
            trace_id: "trace-no-session-affinity".to_string(),
            client_api_format: "openai:chat".to_string(),
            requested_model: "gpt-5".to_string(),
            auth_snapshot: auth_snapshot.clone(),
            client_session_affinity: None,
            required_capabilities: None,
            routing_policy: None,
            sticky_session_token: None,
            request_auth_channel: None,
            skipped_user_id: "user-1".to_string(),
            skipped_api_key_id: "api-key-1".to_string(),
            skipped_required_capabilities: None,
            skipped_error_context: "test skipped",
            record_runtime_miss_diagnostic: false,
            resolution_mode: LocalCandidateResolutionMode::Standard,
            decorate_skipped_candidate: Arc::new(identity_skipped_candidate),
            model_directive_policy: crate::system_features::ModelDirectivePolicySnapshot::default(),
            thinking_level: None,
            page_cursor,
            pending_ranked_candidates: VecDeque::new(),
            pending_items: VecDeque::new(),
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            candidate_count: 0,
            next_candidate_index: 0,
            remembered_affinity: false,
            scheduler_cache_affinity_enabled: false,
            require_streaming: true,
            auth_api_key_concurrency_wait_deadline: None,
            deferred_error: None,
        };

        assert!(!should_cache_resolved_candidate_page(&cursor));

        // 路由聚合页的轻量候选仍包含请求级全局排序与后备链，不能跨请求复用。
        cursor.client_session_affinity =
            Some(ClientSessionAffinity::from_session_key("routed-session"));
        cursor.routing_policy = Some(ResolvedRoutingPolicy {
            billing_multiplier: 1.0,
            group_name: None,
            group_id: Some("group-1".to_string()),
            group_version: Some(1),
            selection_source: "test".to_string(),
            requested_model: "gpt-5".to_string(),
            resolved_model: "gpt-5".to_string(),
            priority_mode: RoutingSetPriorityMode::Provider,
            scheduling_mode: RoutingSchedulingMode::FixedOrder,
            keep_priority_on_conversion: false,
            sticky_key_attempts: 1,
            execution_policy: Default::default(),
            ranking_overlay: RankingOverlay::default(),
            mutation_plan: MutationPlan::default(),
            pool_policy_overrides: Default::default(),
            matched_rules: Vec::new(),
        });
        assert!(!should_cache_resolved_candidate_page(&cursor));
        cursor.routing_policy = None;

        let sticky_cursor = RequestedModelAttemptPageCursor {
            sticky_session_token: Some("sticky-token".to_string()),
            ..cursor
        };

        assert!(!should_cache_resolved_candidate_page(&sticky_cursor));

        let mut page_cursor = LocalCandidatePreselectionPageCursor::new(
            PlannerAppState::new(&app),
            &model_directive_policy,
            "openai:chat",
            "gpt-5",
            None,
            true,
            None,
            &auth_snapshot,
            None,
            Some(&ClientSessionAffinity::from_session_key("chat-session-1")),
            None,
            false,
            LocalCandidatePreselectionKeyMode::ProviderEndpointKeyModel,
            true,
            Some("trace-session-affinity"),
        )
        .await;
        page_cursor.mark_priority_page_emitted_for_tests();
        let cursor = RequestedModelAttemptPageCursor {
            client_session_affinity: Some(ClientSessionAffinity::from_session_key(
                "chat-session-1",
            )),
            model_directive_policy: crate::system_features::ModelDirectivePolicySnapshot::default(),
            page_cursor,
            sticky_session_token: None,
            ..sticky_cursor
        };

        assert!(should_cache_resolved_candidate_page(&cursor));

        let fixed_order_app = AppState::new().expect("state should build");
        let fixed_order_policy = ResolvedRoutingPolicy {
            billing_multiplier: 1.0,
            group_name: None,
            group_id: Some("routing-group-fixed-order".to_string()),
            group_version: Some(1),
            selection_source: "test".to_string(),
            requested_model: "gpt-5".to_string(),
            resolved_model: "gpt-5".to_string(),
            priority_mode: aether_routing_core::RoutingSetPriorityMode::Provider,
            scheduling_mode: aether_routing_core::RoutingSchedulingMode::FixedOrder,
            keep_priority_on_conversion: false,
            sticky_key_attempts: aether_routing_core::DEFAULT_STICKY_KEY_ATTEMPTS,
            execution_policy: Default::default(),
            ranking_overlay: Default::default(),
            mutation_plan: Default::default(),
            pool_policy_overrides: Default::default(),
            matched_rules: Vec::new(),
        };
        let mut page_cursor = LocalCandidatePreselectionPageCursor::new(
            PlannerAppState::new(&fixed_order_app),
            &model_directive_policy,
            "openai:chat",
            "gpt-5",
            None,
            true,
            None,
            &auth_snapshot,
            Some(&fixed_order_policy),
            None,
            None,
            false,
            LocalCandidatePreselectionKeyMode::ProviderEndpointKeyModel,
            true,
            Some("trace-fixed-order"),
        )
        .await;
        page_cursor.mark_priority_page_emitted_for_tests();
        let cursor = RequestedModelAttemptPageCursor {
            state: PlannerAppState::new(&fixed_order_app),
            trace_id: "trace-fixed-order".to_string(),
            client_api_format: "openai:chat".to_string(),
            requested_model: "gpt-5".to_string(),
            auth_snapshot,
            client_session_affinity: None,
            required_capabilities: None,
            routing_policy: Some(fixed_order_policy),
            sticky_session_token: None,
            request_auth_channel: None,
            skipped_user_id: "user-1".to_string(),
            skipped_api_key_id: "api-key-1".to_string(),
            skipped_required_capabilities: None,
            skipped_error_context: "test skipped",
            record_runtime_miss_diagnostic: false,
            resolution_mode: LocalCandidateResolutionMode::Standard,
            decorate_skipped_candidate: Arc::new(identity_skipped_candidate),
            model_directive_policy: crate::system_features::ModelDirectivePolicySnapshot::default(),
            thinking_level: None,
            page_cursor,
            pending_ranked_candidates: VecDeque::new(),
            pending_items: VecDeque::new(),
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            candidate_count: 0,
            next_candidate_index: 0,
            remembered_affinity: false,
            scheduler_cache_affinity_enabled: false,
            require_streaming: true,
            auth_api_key_concurrency_wait_deadline: None,
            deferred_error: None,
        };

        // 固定排序只满足底层优先级页条件，不能覆盖外层路由聚合页的缓存禁用规则。
        assert!(cursor
            .page_cursor
            .should_cache_current_priority_resolved_page());
        assert!(!should_cache_resolved_candidate_page(&cursor));
    }

    #[tokio::test]
    async fn logical_materialization_does_not_persist_pool_group_representative() {
        let request_candidate_repository = Arc::new(InMemoryRequestCandidateRepository::default());
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                    Arc::new(InMemoryAuthApiKeySnapshotRepository::default()),
                    Arc::new(InMemoryMinimalCandidateSelectionReadRepository::default()),
                    Arc::new(InMemoryProviderCatalogReadRepository::seed(
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )),
                    Arc::clone(&request_candidate_repository),
                    "test-encryption-key",
                ),
            )
            .without_request_candidate_queue_for_tests();
        let mut pool_group = sample_eligible("pool-group", None);
        pool_group.kind = LocalExecutionCandidateKind::PoolGroup;
        pool_group.transport = sample_transport(
            "pool-group",
            Some(json!({ "pool_advanced": { "scheduling_presets": [] } })),
        );

        let attempts = materialize_logical_local_execution_candidate_attempts(
            PlannerAppState::new(&app),
            "trace-logical-pool",
            LocalAvailableCandidatePersistenceContext {
                user_id: "user-1",
                api_key_id: "api-key-1",
                required_capabilities: None,
                error_context: "persist should not fail",
            },
            false,
            vec![pool_group, sample_eligible("normal-key", None)],
            None,
            "openai:chat",
            None,
            Some("gpt-5"),
            None,
            None,
            None,
            None,
            &|_| None,
        )
        .await;

        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].candidate_index, 1);
        assert_eq!(attempts[0].eligible.candidate.key_id, "normal-key");

        let stored = app
            .read_request_candidates_by_request_id("trace-logical-pool")
            .await
            .expect("request candidates should read");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].key_id, None);
        assert_eq!(stored[0].status, RequestCandidateStatus::Skipped);
        assert_eq!(
            stored[0].skip_reason.as_deref(),
            Some("pool_group_exhausted")
        );
        assert_eq!(stored[0].candidate_index, 0);
        assert_eq!(
            stored[0]
                .extra_data
                .as_ref()
                .and_then(|value| value.get("pool_group_exhaustion"))
                .and_then(|value| value.get("scanned_keys")),
            Some(&json!(0))
        );
        assert_eq!(stored[1].key_id.as_deref(), Some("normal-key"));
        assert_eq!(stored[1].candidate_index, 1);
        assert!(stored[1]
            .extra_data
            .as_ref()
            .and_then(|value| value.get("dispatch_ref"))
            .is_none());
    }

    #[test]
    fn pool_key_attempts_use_distinct_effective_retry_indices() {
        let first = build_unpersisted_local_execution_candidate_attempts(
            sample_eligible("pool-key-1", Some(0)),
            0,
        )
        .pop_front()
        .expect("first pool key attempt");
        let second = build_unpersisted_local_execution_candidate_attempts(
            sample_eligible("pool-key-2", Some(1)),
            0,
        )
        .pop_front()
        .expect("second pool key attempt");

        assert_eq!(first.retry_index, 0);
        assert_eq!(second.retry_index, 100);
        assert_eq!(first.attempt_identity().retry_index, 0);
        assert_eq!(second.attempt_identity().retry_index, 100);
        assert_eq!(first.attempt_identity().pool_key_index, Some(0));
        assert_eq!(second.attempt_identity().pool_key_index, Some(1));
    }

    #[tokio::test]
    async fn available_candidates_persist_ranking_metadata_in_extra_data() {
        let repository = Arc::new(InMemoryRequestCandidateRepository::default());
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_request_candidate_repository_for_tests(Arc::clone(
                    &repository,
                )),
            )
            .without_request_candidate_queue_for_tests();
        let mut eligible = sample_eligible("ranked-key", None);
        eligible.ranking = Some(SchedulerRankingOutcome {
            original_index: 1,
            ranking_index: 0,
            priority_mode: SchedulerPriorityMode::Provider,
            ranking_mode: SchedulerRankingMode::CacheAffinity,
            priority_slot: 7,
            promoted_by: Some("cached_affinity"),
            demoted_by: Some("cross_format"),
        });

        persist_available_local_execution_candidates(
            PlannerAppState::new(&app),
            "trace-ranking-extra-data",
            "user-1",
            "api-key-1",
            None,
            vec![eligible],
            "persist should not fail",
            |_| Some(json!({ "existing": "value" })),
        )
        .await;

        let stored = app
            .read_request_candidates_by_request_id("trace-ranking-extra-data")
            .await
            .expect("request candidates should read");
        assert_eq!(stored.len(), 1);
        let extra_data = stored[0]
            .extra_data
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .expect("ranking metadata should persist as object extra data");
        assert!(extra_data.get("existing").is_none());
        assert_eq!(
            extra_data.get("ranking_mode"),
            Some(&json!("CacheAffinity"))
        );
        assert_eq!(extra_data.get("priority_mode"), Some(&json!("Provider")));
        assert_eq!(extra_data.get("ranking_index"), Some(&json!(0)));
        assert_eq!(extra_data.get("priority_slot"), Some(&json!(7)));
        assert_eq!(
            extra_data.get("promoted_by"),
            Some(&json!("cached_affinity"))
        );
        assert_eq!(extra_data.get("demoted_by"), Some(&json!("cross_format")));
        assert!(extra_data.get("dispatch_ref").is_none());
    }

    #[tokio::test]
    async fn dynamic_attempt_source_does_not_drain_unexecuted_single_keys() {
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([LocalExecutionCandidateAttemptSourceItem::Static {
                attempts: dispatch_sequence_from_attempts(
                    build_unpersisted_local_execution_candidate_attempts(
                        sample_eligible("normal-key", None),
                        0,
                    )
                    .into(),
                ),
            }]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: None,
            client_api_format: None,
            require_streaming: false,
            request_operation: None,
            runtime_miss_trace_id: None,
        };

        let first = source
            .next_attempt()
            .await
            .expect("first attempt read should succeed")
            .expect("first attempt should be available");
        assert_eq!(first.eligible.candidate.key_id, "normal-key");

        let remaining = source.drain_static_attempts();
        assert!(remaining.is_empty());
        assert!(source
            .next_attempt()
            .await
            .expect("remaining attempt read should succeed")
            .is_none());
    }

    /// 验证普通文本的大请求体只在当前候选被取出后构造，停止时不会为其余候选复制请求体。
    #[tokio::test]
    async fn dynamic_attempt_source_materializes_only_current_large_request_body() {
        const CANDIDATE_COUNT: usize = 6_000;
        const LARGE_INPUT_BYTES: usize = 512 * 1024;

        let items = (0..CANDIDATE_COUNT)
            .map(|index| {
                let candidate = sample_eligible(&format!("key-{index}"), None);
                LocalExecutionCandidateAttemptSourceItem::Static {
                    attempts: dispatch_sequence_from_attempts(
                        build_unpersisted_local_execution_candidate_attempts(
                            candidate,
                            u32::try_from(index).expect("candidate index should fit u32"),
                        )
                        .into(),
                    ),
                }
            })
            .collect::<VecDeque<_>>();
        let mut source = LocalExecutionCandidateAttemptSource {
            items,
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: None,
            client_api_format: None,
            require_streaming: false,
            request_operation: None,
            runtime_miss_trace_id: None,
        };
        let request_body = json!({
            "model": "gpt-large-candidate-regression",
            "input": "x".repeat(LARGE_INPUT_BYTES),
        });
        let body_build_count = AtomicUsize::new(0);
        let materialize_body = |attempt: LocalExecutionCandidateAttempt| {
            body_build_count.fetch_add(1, Ordering::SeqCst);
            let mut body = request_body.clone();
            body["selected_key"] = json!(attempt.eligible.candidate.key_id);
            body
        };

        let first = source
            .next_attempt()
            .await
            .expect("first attempt read should succeed")
            .expect("first attempt should be available");
        let first_body = materialize_body(first);

        assert_eq!(
            first_body["input"].as_str().map(str::len),
            Some(LARGE_INPUT_BYTES)
        );
        assert_eq!(first_body["selected_key"], json!("key-0"));
        assert!(source.drain_static_attempts().is_empty());
        assert!(source
            .next_attempt()
            .await
            .expect("stopped source should remain readable")
            .is_none());
        assert_eq!(body_build_count.load(Ordering::SeqCst), 1);
    }

    /// 指令路由模型必须与预选同源（复用 `resolve_model_directive_routing_models`）：
    /// 仅指令策略生效时收敛基座，策略关闭或非指令名返回空，绝不自行剥离后缀。
    #[test]
    fn model_directive_routing_model_follows_policy_snapshot() {
        let settings = json!({
            "reasoning_effort": {
                "api_formats": {
                    "openai:chat": {
                        "suffixes": ["high"],
                        "mappings": {
                            "high": {"reasoning_effort": "low", "stream": false}
                        }
                    }
                }
            }
        });
        let enabled = crate::system_features::ModelDirectivePolicySnapshot::from_config_values(
            Some(&json!(true)),
            Some(&settings),
        );
        assert_eq!(
            super::model_directive_routing_model_for(&enabled, "openai:chat", "gpt-5.6-sol-high"),
            Some("gpt-5.6-sol".to_string()),
        );
        assert_eq!(
            super::model_directive_routing_model_for(&enabled, "openai:chat", "gpt-5.6-sol"),
            None,
        );

        // 策略关闭时不得比枚举更宽松：指令原名保持原样，基座不得被自行剥离。
        let disabled = crate::system_features::ModelDirectivePolicySnapshot::from_config_values(
            Some(&json!(false)),
            Some(&settings),
        );
        assert_eq!(
            super::model_directive_routing_model_for(&disabled, "openai:chat", "gpt-5.6-sol-high"),
            None,
        );
    }

    #[tokio::test]
    async fn persisted_image_bridge_source_drains_unexecuted_attempts() {
        let app = AppState::new().expect("state should build");
        let mut second = sample_eligible("key-b", None);
        second.candidate.provider_id = "provider-b".to_string();
        Arc::make_mut(&mut second.transport).provider.id = "provider-b".to_string();
        Arc::make_mut(&mut second.transport).key.provider_id = "provider-b".to_string();
        let attempts = vec![
            LocalExecutionCandidateAttempt {
                eligible: sample_eligible("key-a", None),
                candidate_index: 0,
                retry_index: 0,
                candidate_id: "candidate-a".to_string(),
            },
            LocalExecutionCandidateAttempt {
                eligible: second,
                candidate_index: 1,
                retry_index: 0,
                candidate_id: "candidate-b".to_string(),
            },
        ];
        let mut source =
            LocalExecutionCandidateAttemptSource::from_static_attempts_for_image_bridge(
                &app,
                "gemini:generate_content",
                false,
                None,
                attempts,
            );

        let first = source
            .next_attempt()
            .await
            .expect("first attempt read should succeed")
            .expect("first attempt should be available");
        assert_eq!(first.candidate_id, "candidate-a");

        let remaining = source.drain_static_attempts();
        assert_eq!(
            remaining
                .iter()
                .map(|attempt| attempt.candidate_id.as_str())
                .collect::<Vec<_>>(),
            ["candidate-b"]
        );
    }

    #[tokio::test]
    async fn persisted_image_bridge_skip_keeps_other_candidates_and_drains_skipped_attempts() {
        let app = AppState::new().expect("state should build");
        let mut second = sample_eligible("key-b", None);
        second.candidate.provider_id = "provider-b".to_string();
        Arc::make_mut(&mut second.transport).provider.id = "provider-b".to_string();
        Arc::make_mut(&mut second.transport).key.provider_id = "provider-b".to_string();
        let attempts = vec![
            LocalExecutionCandidateAttempt {
                eligible: sample_eligible("key-a", None),
                candidate_index: 0,
                retry_index: 0,
                candidate_id: "candidate-a".to_string(),
            },
            LocalExecutionCandidateAttempt {
                eligible: second,
                candidate_index: 1,
                retry_index: 0,
                candidate_id: "candidate-b".to_string(),
            },
        ];
        let mut source =
            LocalExecutionCandidateAttemptSource::from_static_attempts_for_image_bridge(
                &app,
                "gemini:generate_content",
                false,
                None,
                attempts,
            );

        source.skip_credential("key-a");
        let next = source
            .next_attempt()
            .await
            .expect("next attempt read should succeed")
            .expect("another candidate should remain");
        assert_eq!(next.candidate_id, "candidate-b");

        let remaining = source.drain_static_attempts();
        assert_eq!(
            remaining
                .iter()
                .map(|attempt| attempt.candidate_id.as_str())
                .collect::<Vec<_>>(),
            ["candidate-a"]
        );
    }

    #[tokio::test]
    async fn dynamic_attempt_source_skips_credentials_and_endpoints_across_static_candidates() {
        let key_a = sample_eligible("key-a", None);
        let key_b = sample_eligible("key-b", None);
        let mut key_c = sample_eligible("key-c", None);
        key_c.candidate.endpoint_id = "endpoint-2".to_string();
        Arc::make_mut(&mut key_c.transport).endpoint.id = "endpoint-2".to_string();

        let static_item =
            |candidate, candidate_index| LocalExecutionCandidateAttemptSourceItem::Static {
                attempts: dispatch_sequence_from_attempts(
                    build_unpersisted_local_execution_candidate_attempts(
                        candidate,
                        candidate_index,
                    )
                    .into(),
                ),
            };
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([
                static_item(key_a, 0),
                static_item(key_b, 1),
                static_item(key_c, 2),
            ]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: None,
            client_api_format: None,
            require_streaming: false,
            request_operation: None,
            runtime_miss_trace_id: None,
        };

        source.skip_credential("key-a");
        let key_b_attempt = source
            .next_attempt()
            .await
            .expect("candidate source should succeed")
            .expect("a different credential should remain");
        assert_eq!(key_b_attempt.eligible.candidate.key_id, "key-b");

        source.skip_endpoint("endpoint-1");
        let endpoint_2_attempt = source
            .next_attempt()
            .await
            .expect("candidate source should succeed")
            .expect("a different endpoint should remain");
        assert_eq!(endpoint_2_attempt.eligible.candidate.key_id, "key-c");
        assert_eq!(
            endpoint_2_attempt.eligible.candidate.endpoint_id,
            "endpoint-2"
        );
    }

    #[tokio::test]
    async fn dynamic_attempt_source_filters_skipped_pool_pending_credential() {
        let app = AppState::new().expect("state should build");
        let mut pool_group = sample_eligible("pool-group", None);
        pool_group.kind = LocalExecutionCandidateKind::PoolGroup;
        pool_group.transport = sample_transport("pool-group", Some(json!({ "pool_advanced": {} })));
        let pool_cursor = PoolKeyCursor::new(
            PlannerAppState::new(&app),
            pool_group,
            None,
            Some("gpt-5"),
            None,
        );
        let pool_key_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(
                sample_eligible("pool-key-a", None),
                0,
            )
            .into(),
        );
        let mut fallback = sample_eligible("fallback-key", None);
        fallback.candidate.provider_id = "provider-b".to_string();
        Arc::make_mut(&mut fallback.transport).provider.id = "provider-b".to_string();
        Arc::make_mut(&mut fallback.transport).key.provider_id = "provider-b".to_string();
        let fallback_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(fallback, 1).into(),
        );
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([
                LocalExecutionCandidateAttemptSourceItem::Pool {
                    cursor: pool_cursor,
                    candidate_index: 0,
                    pending_attempts: pool_key_attempts,
                    pool_exhaustion_persistence: None,
                },
                LocalExecutionCandidateAttemptSourceItem::Static {
                    attempts: fallback_attempts,
                },
            ]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: None,
            client_api_format: None,
            require_streaming: false,
            request_operation: None,
            runtime_miss_trace_id: None,
        };

        source.skip_credential("pool-key-a");
        let attempt = source
            .next_attempt()
            .await
            .expect("candidate source should succeed")
            .expect("fallback credential should remain");

        assert_eq!(attempt.eligible.candidate.provider_id, "provider-b");
        assert_eq!(attempt.eligible.candidate.key_id, "fallback-key");
    }

    #[tokio::test]
    async fn runtime_quarantine_skips_only_matching_key_on_shared_endpoint() {
        let app = AppState::new().expect("state should build");
        assert!(app.quarantine_endpoint_capability(
            "model-1",
            "endpoint-1",
            "key-a",
            "openai:responses",
            true,
            None,
        ));
        let quarantined_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(sample_eligible("key-a", None), 0)
                .into(),
        );
        let available_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(sample_eligible("key-b", None), 1)
                .into(),
        );
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([
                LocalExecutionCandidateAttemptSourceItem::Static {
                    attempts: quarantined_attempts,
                },
                LocalExecutionCandidateAttemptSourceItem::Static {
                    attempts: available_attempts,
                },
            ]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: Some(&app),
            client_api_format: Some("openai:responses".to_string()),
            require_streaming: true,
            request_operation: None,
            runtime_miss_trace_id: None,
        };

        let attempt = source
            .next_attempt()
            .await
            .expect("candidate source should succeed")
            .expect("another key on the shared endpoint should remain");

        assert_eq!(attempt.eligible.candidate.endpoint_id, "endpoint-1");
        assert_eq!(attempt.eligible.candidate.key_id, "key-b");
    }

    /// 运行时隔离丢弃静态候选时必须写入请求级跳过诊断；否则唯一候选被丢弃后
    /// 诊断仍是 skipped=0，终态原因停留在 no_local_stream_plans（静默退出）。
    #[tokio::test]
    async fn runtime_quarantine_drop_records_request_level_skip_reason() {
        let app = AppState::new().expect("state should build");
        assert!(app.quarantine_endpoint_capability(
            "model-1",
            "endpoint-1",
            "key-a",
            "openai:responses",
            true,
            None,
        ));
        let quarantined_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(sample_eligible("key-a", None), 0)
                .into(),
        );
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([LocalExecutionCandidateAttemptSourceItem::Static {
                attempts: quarantined_attempts,
            }]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: Some(&app),
            client_api_format: Some("openai:responses".to_string()),
            require_streaming: true,
            request_operation: None,
            runtime_miss_trace_id: Some("trace-quarantine-static".to_string()),
        };
        app.set_local_execution_runtime_miss_diagnostic(
            "trace-quarantine-static",
            LocalExecutionRuntimeMissDiagnostic {
                reason: "candidate_evaluation_incomplete".to_string(),
                candidate_count: Some(1),
                ..Default::default()
            },
        );

        assert!(source
            .next_attempt()
            .await
            .expect("candidate source should succeed")
            .is_none());

        apply_local_runtime_candidate_terminal_reason(
            &app,
            "trace-quarantine-static",
            "no_local_stream_plans",
        );
        let diagnostic = app
            .take_local_execution_runtime_miss_diagnostic("trace-quarantine-static")
            .expect("runtime miss diagnostic should exist");
        assert_eq!(diagnostic.skipped_candidate_count, Some(1));
        assert_eq!(diagnostic.reason, "all_candidates_skipped");
        assert_eq!(
            diagnostic
                .skip_reasons
                .get(ENDPOINT_CAPABILITY_QUARANTINED_SKIP_REASON),
            Some(&1)
        );
    }

    /// 号池 Key 已产出（pending_attempts 已填充）后遭运行时隔离：returned_key_count
    /// 守卫会抑制池耗尽原因，此时隔离丢弃本身必须留下请求级诊断。
    #[tokio::test]
    async fn pool_yielded_key_quarantine_drop_records_request_level_skip_reason() {
        let app = AppState::new().expect("state should build");
        assert!(app.quarantine_endpoint_capability(
            "model-1",
            "endpoint-1",
            "pool-key-a",
            "openai:responses",
            true,
            None,
        ));
        let mut pool_group = sample_eligible("pool-group", None);
        pool_group.kind = LocalExecutionCandidateKind::PoolGroup;
        pool_group.transport = sample_transport("pool-group", Some(json!({ "pool_advanced": {} })));
        let pool_cursor = PoolKeyCursor::new(
            PlannerAppState::new(&app),
            pool_group,
            None,
            Some("gpt-5"),
            None,
        );
        // 复现 next_key 已产出 pool-key-a 并填充 pending_attempts 的生产状态。
        let yielded_key_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(
                sample_eligible("pool-key-a", Some(0)),
                0,
            )
            .into(),
        );
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([LocalExecutionCandidateAttemptSourceItem::Pool {
                cursor: pool_cursor,
                candidate_index: 0,
                pending_attempts: yielded_key_attempts,
                pool_exhaustion_persistence: None,
            }]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: Some(&app),
            client_api_format: Some("openai:responses".to_string()),
            require_streaming: true,
            request_operation: None,
            runtime_miss_trace_id: Some("trace-quarantine-pool".to_string()),
        };
        app.set_local_execution_runtime_miss_diagnostic(
            "trace-quarantine-pool",
            LocalExecutionRuntimeMissDiagnostic {
                reason: "candidate_evaluation_incomplete".to_string(),
                candidate_count: Some(1),
                ..Default::default()
            },
        );

        assert!(source
            .next_attempt()
            .await
            .expect("pool attempt read should succeed")
            .is_none());

        apply_local_runtime_candidate_terminal_reason(
            &app,
            "trace-quarantine-pool",
            "no_local_stream_plans",
        );
        let diagnostic = app
            .take_local_execution_runtime_miss_diagnostic("trace-quarantine-pool")
            .expect("runtime miss diagnostic should exist");
        assert_eq!(diagnostic.skipped_candidate_count, Some(1));
        assert_eq!(diagnostic.reason, "all_candidates_skipped");
        assert_eq!(
            diagnostic
                .skip_reasons
                .get(ENDPOINT_CAPABILITY_QUARANTINED_SKIP_REASON),
            Some(&1)
        );
        assert_eq!(diagnostic.skip_reasons.len(), 1);
    }

    /// 请求模型分页路径的隔离丢弃只记一次：轻量候选门禁、hydration 后门禁与
    /// 外层源门禁对同一候选串联检查，只有真正丢弃它的门禁计数。
    #[tokio::test]
    async fn page_ranked_quarantine_drop_records_single_request_skip_reason() {
        let provider = StoredProviderCatalogProvider::new(
            "provider-1".to_string(),
            "provider-1".to_string(),
            Some("https://provider.example".to_string()),
            "custom".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(true, false, false, None, None, None, None, None, None);
        let endpoint = StoredProviderCatalogEndpoint::new(
            "endpoint-1".to_string(),
            "provider-1".to_string(),
            "openai:chat".to_string(),
            Some("openai".to_string()),
            Some("chat".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://provider.example/v1".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build");
        let credential_state = AppState::new()
            .expect("credential state should build")
            .with_data_state_for_tests(
                GatewayDataState::disabled()
                    .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY),
            );
        let encrypted_key = credential_state
            .seal_provider_catalog_key_api_key("provider-1", "key-0000", "secret")
            .expect("test key should encrypt with its catalog binding");
        let key = StoredProviderCatalogKey::new(
            "key-0000".to_string(),
            "provider-1".to_string(),
            "key-0000".to_string(),
            "api_key".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(json!(["openai:chat"])),
            encrypted_key,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build");
        let repository: Arc<dyn ProviderCatalogReadRepository> = Arc::new(
            InMemoryProviderCatalogReadRepository::seed(vec![provider], vec![endpoint], vec![key]),
        );
        let candidate_repository: Arc<
            dyn aether_data_contracts::repository::candidate_selection::MinimalCandidateSelectionReadRepository,
        > = Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(vec![
            sample_candidate_row("key-0000", 0),
        ]));
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_provider_catalog_and_minimal_candidate_selection_for_tests(
                    repository,
                    candidate_repository,
                )
                .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY),
            );
        // 隔离该端点能力：排名候选在 hydration 前的轻量门禁即被丢弃。
        assert!(app.quarantine_endpoint_capability(
            "model-1",
            "endpoint-1",
            "key-0000",
            "openai:chat",
            false,
            None,
        ));
        let state = PlannerAppState::new(&app);
        let auth_snapshot = sample_auth_snapshot();
        let model_directive_policy =
            crate::system_features::ModelDirectivePolicySnapshot::load(&app).await;
        let (mut source, candidate_count) =
            build_lazy_requested_model_execution_candidate_attempt_source_with_serving(
                state,
                &model_directive_policy,
                "trace-quarantine-page",
                "openai:chat",
                "gpt-5",
                None,
                false,
                &auth_snapshot,
                None,
                None,
                None,
                None,
                None,
                LocalCandidatePersistencePolicy {
                    available: LocalAvailableCandidatePersistenceContext {
                        user_id: "user-1",
                        api_key_id: "api-key-1",
                        required_capabilities: None,
                        error_context: "test available candidate persistence",
                    },
                    skipped: LocalSkippedCandidatePersistenceContext {
                        user_id: "user-1",
                        api_key_id: "api-key-1",
                        required_capabilities: None,
                        error_context: "test skipped candidate persistence",
                        record_runtime_miss_diagnostic: true,
                    },
                },
                false,
                LocalCandidatePreselectionKeyMode::ProviderEndpointKeyModel,
                false,
                LocalCandidateResolutionMode::Standard,
                None,
                no_extra_data,
                identity_skipped_candidate,
            )
            .await;
        assert_eq!(candidate_count, 1);
        app.set_local_execution_runtime_miss_diagnostic(
            "trace-quarantine-page",
            LocalExecutionRuntimeMissDiagnostic {
                reason: "candidate_evaluation_incomplete".to_string(),
                candidate_count: Some(candidate_count),
                ..Default::default()
            },
        );

        assert!(source
            .next_attempt()
            .await
            .expect("lazy attempt source should succeed")
            .is_none());

        apply_local_runtime_candidate_terminal_reason(
            &app,
            "trace-quarantine-page",
            "no_local_stream_plans",
        );
        let diagnostic = app
            .take_local_execution_runtime_miss_diagnostic("trace-quarantine-page")
            .expect("runtime miss diagnostic should exist");
        assert_eq!(diagnostic.skipped_candidate_count, Some(1));
        assert_eq!(diagnostic.reason, "all_candidates_skipped");
        assert_eq!(
            diagnostic
                .skip_reasons
                .get(ENDPOINT_CAPABILITY_QUARANTINED_SKIP_REASON),
            Some(&1)
        );
        assert_eq!(diagnostic.skip_reasons.len(), 1);
    }

    #[tokio::test]
    async fn skipped_provider_discards_pool_cursor_and_continues_with_next_provider() {
        let app = AppState::new().expect("state should build");
        let mut pool_group = sample_eligible("pool-group", None);
        pool_group.kind = LocalExecutionCandidateKind::PoolGroup;
        pool_group.transport = sample_transport("pool-group", Some(json!({ "pool_advanced": {} })));
        let pool_cursor = PoolKeyCursor::new(
            PlannerAppState::new(&app),
            pool_group,
            None,
            Some("gpt-5"),
            None,
        );

        let mut fallback = sample_eligible("fallback-key", None);
        fallback.candidate.provider_id = "provider-b".to_string();
        Arc::make_mut(&mut fallback.transport).provider.id = "provider-b".to_string();
        Arc::make_mut(&mut fallback.transport).key.provider_id = "provider-b".to_string();
        let fallback_attempts = dispatch_sequence_from_attempts(
            build_unpersisted_local_execution_candidate_attempts(fallback, 1).into(),
        );
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([
                LocalExecutionCandidateAttemptSourceItem::Pool {
                    cursor: pool_cursor,
                    candidate_index: 0,
                    pending_attempts: DispatchSequence::new(Vec::new()),
                    pool_exhaustion_persistence: None,
                },
                LocalExecutionCandidateAttemptSourceItem::Static {
                    attempts: fallback_attempts,
                },
            ]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: None,
            client_api_format: None,
            require_streaming: false,
            request_operation: None,
            runtime_miss_trace_id: None,
        };

        source.skip_provider("provider-1");
        let attempt = source
            .next_attempt()
            .await
            .expect("candidate source should succeed")
            .expect("fallback provider should remain");

        assert_eq!(attempt.eligible.candidate.provider_id, "provider-b");
        assert_eq!(attempt.eligible.candidate.key_id, "fallback-key");
    }

    #[tokio::test]
    async fn dynamic_pool_exhaustion_persists_group_skip_summary() {
        let request_candidate_repository = Arc::new(InMemoryRequestCandidateRepository::default());
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                    Arc::new(InMemoryAuthApiKeySnapshotRepository::default()),
                    Arc::new(InMemoryMinimalCandidateSelectionReadRepository::default()),
                    Arc::new(InMemoryProviderCatalogReadRepository::seed(
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )),
                    Arc::clone(&request_candidate_repository),
                    "test-encryption-key",
                ),
            )
            .without_request_candidate_queue_for_tests();
        let mut pool_group = sample_eligible("pool-group", None);
        pool_group.kind = LocalExecutionCandidateKind::PoolGroup;
        pool_group.transport = sample_transport(
            "pool-group",
            Some(json!({ "pool_advanced": { "scheduling_presets": [] } })),
        );
        let cursor = PoolKeyCursor::new(
            PlannerAppState::new(&app),
            pool_group,
            None,
            Some("gpt-5"),
            None,
        );
        let pool_exhaustion_persistence = PoolGroupExhaustionPersistenceContext::new(
            app.clone(),
            "trace-dynamic-pool",
            LocalSkippedCandidatePersistenceContext {
                user_id: "user-1",
                api_key_id: "api-key-1",
                required_capabilities: None,
                error_context: "persist should not fail",
                record_runtime_miss_diagnostic: false,
            },
            "openai:chat",
            None,
        );
        let mut source = LocalExecutionCandidateAttemptSource {
            items: VecDeque::from([LocalExecutionCandidateAttemptSourceItem::Pool {
                cursor,
                candidate_index: 0,
                pending_attempts: DispatchSequence::new(Vec::new()),
                pool_exhaustion_persistence: Some(pool_exhaustion_persistence),
            }]),
            retired_persisted_static_attempts: Vec::new(),
            static_attempts_are_persisted: false,
            skipped_provider_ids: BTreeSet::new(),
            skipped_endpoint_ids: BTreeSet::new(),
            skipped_credential_ids: BTreeSet::new(),
            state: None,
            client_api_format: None,
            require_streaming: false,
            request_operation: None,
            runtime_miss_trace_id: None,
        };

        assert!(source
            .next_attempt()
            .await
            .expect("pool attempt read should succeed")
            .is_none());

        let stored = app
            .read_request_candidates_by_request_id("trace-dynamic-pool")
            .await
            .expect("request candidates should read");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, RequestCandidateStatus::Skipped);
        assert_eq!(
            stored[0].skip_reason.as_deref(),
            Some("pool_group_exhausted")
        );
        assert_eq!(stored[0].candidate_index, 0);
        assert_eq!(stored[0].key_id, None);
        assert_eq!(
            stored[0]
                .extra_data
                .as_ref()
                .and_then(|value| value.get("pool_group_exhaustion"))
                .and_then(|value| value.get("scanned_keys")),
            Some(&json!(0))
        );
    }

    #[tokio::test]
    async fn pool_internal_skipped_candidates_are_not_persisted() {
        let repository = Arc::new(InMemoryRequestCandidateRepository::default());
        let app = AppState::new()
            .expect("state should build")
            .with_data_state_for_tests(
                GatewayDataState::with_request_candidate_repository_for_tests(Arc::clone(
                    &repository,
                )),
            )
            .without_request_candidate_queue_for_tests();

        persist_skipped_local_execution_candidates(
            &app,
            "trace-pool-skipped",
            "user-1",
            "api-key-1",
            None,
            0,
            vec![
                SkippedLocalExecutionCandidate {
                    candidate: sample_candidate("pool-skipped"),
                    skip_reason: "pool_cooldown",
                    transport: Some(sample_transport(
                        "pool-skipped",
                        Some(json!({ "pool_advanced": {} })),
                    )),
                    ranking: None,
                    extra_data: None,
                },
                SkippedLocalExecutionCandidate {
                    candidate: sample_candidate("normal-skipped"),
                    skip_reason: "key_inactive",
                    transport: None,
                    ranking: Some(SchedulerRankingOutcome {
                        original_index: 2,
                        ranking_index: 1,
                        priority_mode: SchedulerPriorityMode::Provider,
                        ranking_mode: SchedulerRankingMode::CacheAffinity,
                        priority_slot: 9,
                        promoted_by: None,
                        demoted_by: Some("cross_format"),
                    }),
                    extra_data: Some(json!({ "existing": "value" })),
                },
            ],
            "persist skipped should not fail",
            false,
        )
        .await;

        let stored = app
            .read_request_candidates_by_request_id("trace-pool-skipped")
            .await
            .expect("request candidates should read");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].key_id.as_deref(), Some("normal-skipped"));
        assert_eq!(stored[0].candidate_index, 0);
        let extra_data = stored[0]
            .extra_data
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .expect("skipped ranking metadata should persist");
        assert!(extra_data.get("existing").is_none());
        assert_eq!(
            extra_data.get("ranking_mode"),
            Some(&json!("CacheAffinity"))
        );
        assert_eq!(extra_data.get("priority_mode"), Some(&json!("Provider")));
        assert_eq!(extra_data.get("ranking_index"), Some(&json!(1)));
        assert_eq!(extra_data.get("priority_slot"), Some(&json!(9)));
        assert_eq!(extra_data.get("demoted_by"), Some(&json!("cross_format")));
    }
}

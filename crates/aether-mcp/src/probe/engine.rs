//! Concurrency-controlled upstream probe scheduler with per-host serialization, 429 backoff+jitter,
//! two-tier fast/slow timeouts, and full Key x Format x Model matrix probing.

use crate::error::McpError;
use crate::probe::formats::{
    is_forbidden_auto_format, probe_format_for_model, probe_gemini_models_list, probe_models_list,
    FormatProbeResult, ModelsProbeResult, ProbeOutcomeKind, RecommendedHeaderRule,
    DEFAULT_PROBE_FORMATS, FMT_CLAUDE_MESSAGES, FMT_GEMINI_GENERATE_CONTENT, FMT_OPENAI_CHAT,
    FMT_OPENAI_RESPONSES,
};
use crate::probe::vendors::{detect_official_vendor_profile, OfficialVendorProfile};
use crate::probe::{ProbeClient, ProbeConfig};
use crate::redact::{mask_secret, sha256_prefix12};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

pub const DEFAULT_GLOBAL_PROBE_CONCURRENCY: usize = 8;
pub const DEFAULT_FAST_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_SLOW_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_MAX_429_RETRIES: usize = 3;
pub const DEFAULT_BASE_429_BACKOFF: Duration = Duration::from_millis(250);

/// Plaintext key input used strictly in-memory during probing; never serialized or logged.
#[derive(Clone)]
pub struct ProbeKeyInput {
    pub key_id: Option<String>,
    pub key_label: String,
    pub api_key: String,
}

impl std::fmt::Debug for ProbeKeyInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeKeyInput")
            .field("key_id", &self.key_id)
            .field("key_label", &self.key_label)
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

impl ProbeKeyInput {
    pub fn new(key_label: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            key_id: None,
            key_label: key_label.into(),
            api_key: api_key.into(),
        }
    }

    pub fn with_id(mut self, key_id: impl Into<String>) -> Self {
        self.key_id = Some(key_id.into());
        self
    }

    pub fn redacted_identity(&self) -> RedactedKeyIdentity {
        RedactedKeyIdentity {
            key_id: self.key_id.clone(),
            key_label: self.key_label.clone(),
            masked_key: mask_secret(&self.api_key),
            sha256_prefix12: sha256_prefix12(self.api_key.trim()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MatrixProbeOptions {
    pub base_url: String,
    pub keys: Vec<ProbeKeyInput>,
    pub models: Option<Vec<String>>,
    pub max_models_per_family: usize,
    pub probe_formats: Option<Vec<String>>,
    pub fast_timeout: Duration,
    pub slow_timeout: Duration,
    pub global_concurrency: usize,
    pub max_429_retries: usize,
    pub base_429_backoff: Duration,
    pub extra_headers: BTreeMap<String, String>,
    pub proxy_url: Option<String>,
}

impl MatrixProbeOptions {
    pub fn new(base_url: impl Into<String>, keys: Vec<ProbeKeyInput>) -> Self {
        Self {
            base_url: base_url.into(),
            keys,
            models: None,
            max_models_per_family: 1,
            probe_formats: None,
            fast_timeout: DEFAULT_FAST_PROBE_TIMEOUT,
            slow_timeout: DEFAULT_SLOW_PROBE_TIMEOUT,
            global_concurrency: DEFAULT_GLOBAL_PROBE_CONCURRENCY,
            max_429_retries: DEFAULT_MAX_429_RETRIES,
            base_429_backoff: DEFAULT_BASE_429_BACKOFF,
            extra_headers: BTreeMap::new(),
            proxy_url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactedKeyIdentity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    pub key_label: String,
    pub masked_key: String,
    pub sha256_prefix12: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyProbeSummary {
    pub key: RedactedKeyIdentity,
    pub models_status: ProbeOutcomeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_http_status: Option<u16>,
    pub available_models: Vec<String>,
    pub working_formats: Vec<String>,
    pub auth_type_by_format: BTreeMap<String, String>,
    pub model_supported_formats: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixProbeCell {
    pub key_label: String,
    pub masked_key: String,
    pub sha256_prefix12: String,
    pub api_format: String,
    pub model: String,
    pub outcome: ProbeOutcomeKind,
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub normalized_base_url: String,
    pub auth_type: String,
    pub latency_ms: u64,
    #[serde(default)]
    pub retried_slow_timeout: bool,
    #[serde(default)]
    pub used_client_fingerprint_retry: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendedEndpoint {
    pub api_format: String,
    pub base_url: String,
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header_rules: Vec<RecommendedHeaderRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamMatrixReport {
    pub input_base_url: String,
    pub normalized_base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_vendor_profile: Option<OfficialVendorProfile>,
    pub recommended_endpoints: Vec<RecommendedEndpoint>,
    pub recommended_auth_type: String,
    pub auth_type_by_format: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recommended_header_rules: BTreeMap<String, Vec<RecommendedHeaderRule>>,
    pub keys: Vec<KeyProbeSummary>,
    pub matrix: Vec<MatrixProbeCell>,
    pub model_format_compatibility: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub format_restricted_models: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Concurrency-controlled scheduler enforcing per-`host:port` serialization, global concurrency
/// cap, and 429 exponential backoff with jitter.
#[derive(Clone)]
pub struct ProbeScheduler {
    global_semaphore: Arc<Semaphore>,
    host_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    max_429_retries: usize,
    base_429_backoff: Duration,
    jitter_counter: Arc<AtomicU64>,
}

impl ProbeScheduler {
    pub fn new(
        global_concurrency: usize,
        max_429_retries: usize,
        base_429_backoff: Duration,
    ) -> Self {
        Self {
            global_semaphore: Arc::new(Semaphore::new(global_concurrency.max(1))),
            host_locks: Arc::new(Mutex::new(HashMap::new())),
            max_429_retries,
            base_429_backoff,
            jitter_counter: Arc::new(AtomicU64::new(1)),
        }
    }

    async fn host_lock_for(&self, host_key: &str) -> Arc<Mutex<()>> {
        let mut map = self.host_locks.lock().await;
        map.entry(host_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn compute_backoff_with_jitter(&self, attempt: usize) -> Duration {
        let shift = attempt.min(6) as u32;
        let base_ms = self
            .base_429_backoff
            .as_millis()
            .saturating_mul(1u128 << shift)
            .min(8_000) as u64;
        let seq = self.jitter_counter.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        // Deterministic-safe jitter in [0, base_ms / 3] to prevent synchronized retry storms.
        let jitter_cap = (base_ms / 3).max(1);
        let jitter_ms = (nanos.wrapping_add(seq.wrapping_mul(37))) % jitter_cap;
        Duration::from_millis(base_ms.saturating_add(jitter_ms))
    }

    /// Execute an upstream probe under global concurrency cap + per-`host:port` serialization
    /// with 429 exponential backoff+jitter.
    pub async fn execute_with_429_backoff<T, F, Fut>(
        &self,
        url_or_host: &str,
        mut make_attempt: F,
        is_rate_limited: impl Fn(&T) -> bool,
    ) -> T
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = T>,
    {
        let host_key = extract_host_port_key(url_or_host);
        let host_lock = self.host_lock_for(&host_key).await;

        let mut attempt = 0usize;
        loop {
            let result = {
                let _global_permit = self
                    .global_semaphore
                    .acquire()
                    .await
                    .expect("probe semaphore not closed");
                let _host_guard = host_lock.lock().await;
                make_attempt().await
            };

            if is_rate_limited(&result) && attempt < self.max_429_retries {
                let delay = self.compute_backoff_with_jitter(attempt);
                attempt += 1;
                tokio::time::sleep(delay).await;
                continue;
            }
            return result;
        }
    }
}

pub fn extract_host_port_key(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if let Ok(parsed) = Url::parse(trimmed).or_else(|_| Url::parse(&format!("https://{trimmed}"))) {
        if let Some(host) = parsed.host_str() {
            let port = parsed.port_or_known_default().unwrap_or(443);
            return format!("{}:{port}", host.to_ascii_lowercase());
        }
    }
    trimmed.to_ascii_lowercase()
}

fn is_loopback_url(raw_url: &str) -> bool {
    let trimmed = raw_url.trim();
    let Ok(parsed) = Url::parse(trimmed).or_else(|_| Url::parse(&format!("https://{trimmed}")))
    else {
        return false;
    };
    matches!(
        parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
    )
}

fn build_probe_client_for_options(options: &MatrixProbeOptions) -> Result<ProbeClient, McpError> {
    let max_timeout = options.fast_timeout.max(options.slow_timeout);
    let config = ProbeConfig {
        timeout: max_timeout,
        proxy_url: options.proxy_url.clone(),
        default_headers: options.extra_headers.clone(),
        ..ProbeConfig::default()
    };
    if options.proxy_url.is_none() && is_loopback_url(&options.base_url) {
        ProbeClient::new_no_proxy(config)
    } else {
        ProbeClient::new(config)
    }
}

/// Probe a site's `/models` endpoint and run a full concurrency-controlled `Key x Format x Model`
/// compatibility matrix with two-tier fast/slow timeout retry and strict JSON validation.
pub async fn probe_site_and_matrix(
    options: MatrixProbeOptions,
) -> Result<UpstreamMatrixReport, McpError> {
    let input_base_url = options.base_url.trim().trim_end_matches('/').to_string();
    if input_base_url.is_empty() {
        return Err(McpError::InvalidParams("base_url must not be empty".into()));
    }
    if options.keys.is_empty() {
        return Err(McpError::InvalidParams(
            "at least one API key is required for probing".into(),
        ));
    }

    let client = build_probe_client_for_options(&options)?;
    let scheduler = ProbeScheduler::new(
        options.global_concurrency,
        options.max_429_retries,
        options.base_429_backoff,
    );

    let mut warnings = Vec::new();
    let first_key_hint = options.keys.first().map(|k| k.api_key.as_str());
    let official_profile = detect_official_vendor_profile(&input_base_url, first_key_hint);

    // Filter out forbidden auto-generated formats (never generate `openai:responses:compact`).
    let explicit_formats = options.probe_formats.is_some();
    let mut target_formats: Vec<String> = match &options.probe_formats {
        Some(list) if !list.is_empty() => {
            let mut filtered = Vec::new();
            for fmt in list {
                let norm = fmt.trim().to_string();
                if norm.is_empty() {
                    continue;
                }
                if is_forbidden_auto_format(&norm) {
                    warnings.push(format!(
                        "skipped forbidden auto-format `{norm}` (never auto-generated)"
                    ));
                    continue;
                }
                if !filtered.contains(&norm) {
                    filtered.push(norm);
                }
            }
            if filtered.is_empty() {
                DEFAULT_PROBE_FORMATS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                filtered
            }
        }
        _ => DEFAULT_PROBE_FORMATS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };
    target_formats.retain(|f| !is_forbidden_auto_format(f));

    // Phase 1: Probe `/models` per key (with 429 backoff + two-tier fast/slow timeout retry).
    let mut models_results: Vec<ModelsProbeResult> = Vec::with_capacity(options.keys.len());
    let mut normalized_base_url = input_base_url.clone();
    let mut header_rules_by_format: BTreeMap<String, Vec<RecommendedHeaderRule>> = BTreeMap::new();

    let models_futs = options.keys.iter().map(|key_input| {
        let client = client.clone();
        let scheduler = scheduler.clone();
        let base_url = input_base_url.clone();
        let api_key = key_input.api_key.clone();
        let extra_headers = options.extra_headers.clone();
        let fast_timeout = options.fast_timeout;
        let slow_timeout = options.slow_timeout;
        let try_gemini_models = target_formats
            .iter()
            .any(|f| f == FMT_GEMINI_GENERATE_CONTENT);

        async move {
            let mut res = scheduler
                .execute_with_429_backoff(
                    &base_url,
                    || {
                        probe_models_list(
                            &client,
                            &base_url,
                            &api_key,
                            &extra_headers,
                            fast_timeout,
                        )
                    },
                    |r| r.outcome == ProbeOutcomeKind::RateLimited,
                )
                .await;

            if res.outcome.is_timeout() && slow_timeout > fast_timeout {
                res = scheduler
                    .execute_with_429_backoff(
                        &base_url,
                        || {
                            probe_models_list(
                                &client,
                                &base_url,
                                &api_key,
                                &extra_headers,
                                slow_timeout,
                            )
                        },
                        |r| r.outcome == ProbeOutcomeKind::RateLimited,
                    )
                    .await;
            }

            if !res.outcome.is_ok() && try_gemini_models {
                let gemini_res = scheduler
                    .execute_with_429_backoff(
                        &base_url,
                        || {
                            probe_gemini_models_list(
                                &client,
                                &base_url,
                                &api_key,
                                &extra_headers,
                                fast_timeout,
                            )
                        },
                        |r| r.outcome == ProbeOutcomeKind::RateLimited,
                    )
                    .await;
                if gemini_res.outcome.is_ok() {
                    return gemini_res;
                }
            }
            res
        }
    });

    for res in join_all(models_futs).await {
        if res.outcome.is_ok() && normalized_base_url == input_base_url {
            normalized_base_url = res.normalized_base_url.clone();
        }
        if !res.recommended_header_rules.is_empty() {
            merge_header_rules(
                header_rules_by_format
                    .entry(FMT_OPENAI_CHAT.to_string())
                    .or_default(),
                &res.recommended_header_rules,
            );
        }
        if res.outcome == ProbeOutcomeKind::AuthenticatedEmptyModels {
            warnings.push(
                "GET /models returned HTTP 200 with an empty models list (AuthenticatedEmptyModels)"
                    .to_string(),
            );
        } else if res.outcome == ProbeOutcomeKind::SpaHtmlFalsePositive {
            warnings.push(
                "GET /models returned HTML/SPA shell (SpaHtmlFalsePositive); check base_url path"
                    .to_string(),
            );
        }
        models_results.push(res);
    }

    // Build per-(key, format, model) probe jobs.
    let explicit_models: Option<Vec<String>> = options.models.as_ref().map(|list| {
        let mut dedup = Vec::new();
        for m in list {
            let t = m.trim();
            if !t.is_empty() && !dedup.contains(&t.to_string()) {
                dedup.push(t.to_string());
            }
        }
        dedup
    });

    let prefer_exact_claude_path = official_profile
        .as_ref()
        .is_some_and(|p| p.vendor_id == "kimi_coding");

    let vendor_format_bases: BTreeMap<String, String> = official_profile
        .as_ref()
        .map(|profile| {
            profile
                .endpoints
                .iter()
                .map(|ep| (ep.api_format.clone(), ep.base_url.clone()))
                .collect()
        })
        .unwrap_or_default();

    struct ProbeJob {
        key_idx: usize,
        api_format: String,
        model: String,
        base_url: String,
    }

    let mut jobs: Vec<ProbeJob> = Vec::new();
    let max_per_family = options.max_models_per_family.max(1);

    for (key_idx, models_res) in models_results.iter().enumerate() {
        let candidate_models = match &explicit_models {
            Some(list) if !list.is_empty() => list.clone(),
            _ => sample_models_by_family(&models_res.models, max_per_family),
        };
        if candidate_models.is_empty() {
            continue;
        }

        for model in &candidate_models {
            let formats_for_model = if explicit_formats {
                target_formats.clone()
            } else {
                select_formats_for_model(model, &target_formats, official_profile.as_ref())
            };

            for api_format in formats_for_model {
                let job_base = resolve_format_probe_base(
                    &api_format,
                    &normalized_base_url,
                    &vendor_format_bases,
                    official_profile.is_some(),
                );
                jobs.push(ProbeJob {
                    key_idx,
                    api_format,
                    model: model.clone(),
                    base_url: job_base,
                });
            }
        }
    }

    // Phase 2: Execute matrix probes with global concurrency cap, per-host serialization,
    // 429 exponential backoff+jitter, and two-tier fast->slow timeout retry.
    let job_futs = jobs.into_iter().map(|job| {
        let client = client.clone();
        let scheduler = scheduler.clone();
        let key_input = options.keys[job.key_idx].clone();
        let extra_headers = options.extra_headers.clone();
        let fast_timeout = options.fast_timeout;
        let slow_timeout = options.slow_timeout;

        async move {
            let mut retried_slow = false;
            let mut probe_res: FormatProbeResult = scheduler
                .execute_with_429_backoff(
                    &job.base_url,
                    || {
                        probe_format_for_model(
                            &client,
                            &job.api_format,
                            &job.base_url,
                            &key_input.api_key,
                            &job.model,
                            &extra_headers,
                            fast_timeout,
                            prefer_exact_claude_path,
                        )
                    },
                    |r| r.outcome == ProbeOutcomeKind::RateLimited,
                )
                .await;

            if probe_res.outcome.is_timeout() && slow_timeout > fast_timeout {
                retried_slow = true;
                probe_res = scheduler
                    .execute_with_429_backoff(
                        &job.base_url,
                        || {
                            probe_format_for_model(
                                &client,
                                &job.api_format,
                                &job.base_url,
                                &key_input.api_key,
                                &job.model,
                                &extra_headers,
                                slow_timeout,
                                prefer_exact_claude_path,
                            )
                        },
                        |r| r.outcome == ProbeOutcomeKind::RateLimited,
                    )
                    .await;
            }

            (job.key_idx, retried_slow, probe_res)
        }
    });

    let completed_jobs = join_all(job_futs).await;

    // Phase 3: Aggregate into redacted UpstreamMatrixReport.
    let mut matrix = Vec::with_capacity(completed_jobs.len());
    let mut endpoint_by_format: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut global_auth_by_format: BTreeMap<String, String> = BTreeMap::new();
    let mut model_working_formats: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut model_probed_formats: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    let mut per_key_formats: Vec<BTreeSet<String>> = vec![BTreeSet::new(); options.keys.len()];
    let mut per_key_auth_by_format: Vec<BTreeMap<String, String>> =
        vec![BTreeMap::new(); options.keys.len()];
    let mut per_key_model_formats: Vec<BTreeMap<String, BTreeSet<String>>> =
        vec![BTreeMap::new(); options.keys.len()];

    for (key_idx, retried_slow, res) in completed_jobs {
        let redacted = options.keys[key_idx].redacted_identity();
        let supported = res.outcome.is_ok();

        model_probed_formats
            .entry(res.model.clone())
            .or_default()
            .insert(res.api_format.clone());

        if supported {
            per_key_formats[key_idx].insert(res.api_format.clone());
            per_key_auth_by_format[key_idx]
                .entry(res.api_format.clone())
                .or_insert_with(|| res.auth_type.clone());
            per_key_model_formats[key_idx]
                .entry(res.model.clone())
                .or_default()
                .insert(res.api_format.clone());

            model_working_formats
                .entry(res.model.clone())
                .or_default()
                .insert(res.api_format.clone());

            endpoint_by_format
                .entry(res.api_format.clone())
                .or_insert_with(|| (res.normalized_base_url.clone(), res.auth_type.clone()));
            global_auth_by_format
                .entry(res.api_format.clone())
                .or_insert_with(|| res.auth_type.clone());
        }

        if !res.recommended_header_rules.is_empty() {
            merge_header_rules(
                header_rules_by_format
                    .entry(res.api_format.clone())
                    .or_default(),
                &res.recommended_header_rules,
            );
        }

        matrix.push(MatrixProbeCell {
            key_label: redacted.key_label,
            masked_key: redacted.masked_key,
            sha256_prefix12: redacted.sha256_prefix12,
            api_format: res.api_format,
            model: res.model,
            outcome: res.outcome,
            supported,
            http_status: res.http_status,
            normalized_base_url: res.normalized_base_url,
            auth_type: res.auth_type,
            latency_ms: res.latency_ms,
            retried_slow_timeout: retried_slow,
            used_client_fingerprint_retry: res.used_client_fingerprint_retry,
            detail: res.detail,
        });
    }

    let recommended_endpoints: Vec<RecommendedEndpoint> = endpoint_by_format
        .into_iter()
        .filter(|(fmt, _)| !is_forbidden_auto_format(fmt))
        .map(|(api_format, (base_url, auth_type))| RecommendedEndpoint {
            header_rules: header_rules_by_format
                .get(&api_format)
                .cloned()
                .unwrap_or_default(),
            api_format,
            base_url,
            auth_type,
        })
        .collect();

    let recommended_auth_type = global_auth_by_format
        .get(FMT_OPENAI_CHAT)
        .or_else(|| global_auth_by_format.values().next())
        .cloned()
        .unwrap_or_else(|| "bearer".to_string());

    let keys_summary: Vec<KeyProbeSummary> = options
        .keys
        .iter()
        .enumerate()
        .map(|(idx, key_input)| {
            let mres = &models_results[idx];
            KeyProbeSummary {
                key: key_input.redacted_identity(),
                models_status: mres.outcome,
                models_http_status: mres.http_status,
                available_models: mres.models.clone(),
                working_formats: per_key_formats[idx].iter().cloned().collect(),
                auth_type_by_format: per_key_auth_by_format[idx].clone(),
                model_supported_formats: per_key_model_formats[idx]
                    .iter()
                    .map(|(m, fmts)| (m.clone(), fmts.iter().cloned().collect()))
                    .collect(),
                detail: mres.detail.clone(),
            }
        })
        .collect();

    let all_working_site_formats: BTreeSet<String> = recommended_endpoints
        .iter()
        .map(|e| e.api_format.clone())
        .collect();

    let model_format_compatibility: BTreeMap<String, Vec<String>> = model_working_formats
        .iter()
        .map(|(model, fmts)| (model.clone(), fmts.iter().cloned().collect()))
        .collect();

    let mut format_restricted_models: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (model, working) in &model_working_formats {
        if working.is_empty() {
            continue;
        }
        let probed = model_probed_formats.get(model).cloned().unwrap_or_default();
        let failed_some_probed = probed.iter().any(|fmt| !working.contains(fmt));
        let strict_subset_of_site =
            all_working_site_formats.len() > 1 && working.len() < all_working_site_formats.len();
        if failed_some_probed || strict_subset_of_site {
            format_restricted_models.insert(model.clone(), working.iter().cloned().collect());
        }
    }

    Ok(UpstreamMatrixReport {
        input_base_url,
        normalized_base_url,
        official_vendor_profile: official_profile,
        recommended_endpoints,
        recommended_auth_type,
        auth_type_by_format: global_auth_by_format,
        recommended_header_rules: header_rules_by_format,
        keys: keys_summary,
        matrix,
        model_format_compatibility,
        format_restricted_models,
        warnings,
    })
}

fn resolve_format_probe_base(
    api_format: &str,
    normalized_base_url: &str,
    vendor_format_bases: &BTreeMap<String, String>,
    is_official_vendor: bool,
) -> String {
    if is_official_vendor {
        if let Some(vendor_url) = vendor_format_bases.get(api_format) {
            return vendor_url.clone();
        }
    }
    normalized_base_url.to_string()
}

fn merge_header_rules(target: &mut Vec<RecommendedHeaderRule>, incoming: &[RecommendedHeaderRule]) {
    for rule in incoming {
        let exists = target.iter().any(|existing| {
            existing.action.eq_ignore_ascii_case(&rule.action)
                && existing.key.eq_ignore_ascii_case(&rule.key)
                && existing.value == rule.value
        });
        if !exists {
            target.push(rule.clone());
        }
    }
}

pub fn classify_model_family(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.contains("claude") {
        "claude"
    } else if lower.contains("gemini") {
        "gemini"
    } else if lower.starts_with("gpt")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.contains("codex")
        || lower.contains("chatgpt")
    {
        "openai"
    } else if lower.contains("deepseek") {
        "deepseek"
    } else if lower.contains("glm") {
        "glm"
    } else if lower.contains("kimi") || lower.contains("moonshot") {
        "kimi"
    } else if lower.contains("qwen") {
        "qwen"
    } else {
        "other"
    }
}

pub fn sample_models_by_family(models: &[String], max_per_family: usize) -> Vec<String> {
    let cap = max_per_family.max(1);
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut sampled = Vec::new();

    for model in models {
        let family = classify_model_family(model);
        let count = counts.entry(family).or_insert(0);
        if *count < cap {
            *count += 1;
            sampled.push(model.clone());
        }
    }
    sampled
}

fn select_formats_for_model(
    model: &str,
    allowed_formats: &[String],
    official_profile: Option<&OfficialVendorProfile>,
) -> Vec<String> {
    let family = classify_model_family(model);
    let mut preferred: Vec<&str> = match family {
        "claude" => vec![FMT_CLAUDE_MESSAGES, FMT_OPENAI_CHAT],
        "gemini" => vec![FMT_GEMINI_GENERATE_CONTENT, FMT_OPENAI_CHAT],
        "openai" => vec![FMT_OPENAI_CHAT, FMT_OPENAI_RESPONSES],
        _ => vec![FMT_OPENAI_CHAT, FMT_OPENAI_RESPONSES, FMT_CLAUDE_MESSAGES],
    };

    if let Some(profile) = official_profile {
        for ep in &profile.endpoints {
            if !preferred.contains(&ep.api_format.as_str()) {
                preferred.push(ep.api_format.as_str());
            }
        }
    }

    let mut out = Vec::new();
    for fmt in preferred {
        if allowed_formats.iter().any(|f| f == fmt) && !out.iter().any(|f| f == fmt) {
            out.push(fmt.to_string());
        }
    }
    if out.is_empty() {
        allowed_formats.to_vec()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_input_debug_never_leaks_plaintext() {
        let input = ProbeKeyInput::new("primary", "sk-super-secret-value-123456");
        let dbg = format!("{input:?}");
        assert!(!dbg.contains("sk-super-secret-value-123456"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn samples_models_respecting_family_cap() {
        let models = vec![
            "gpt-4o".to_string(),
            "gpt-6.2-sol".to_string(),
            "claude-sonnet-4-6".to_string(),
            "claude-opus-4-6".to_string(),
            "gemini-2.5-flash".to_string(),
        ];
        let sampled_1 = sample_models_by_family(&models, 1);
        assert_eq!(sampled_1.len(), 3);
        let sampled_2 = sample_models_by_family(&models, 2);
        assert_eq!(sampled_2.len(), 5);
    }

    #[test]
    fn extracts_normalized_host_port_key() {
        assert_eq!(
            extract_host_port_key("https://API.Example.COM/v1/chat"),
            "api.example.com:443"
        );
        assert_eq!(
            extract_host_port_key("http://127.0.0.1:8080/v1"),
            "127.0.0.1:8080"
        );
    }
}

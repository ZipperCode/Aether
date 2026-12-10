use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedProviderUrl {
    pub raw: String,
    pub scheme: String,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub host_port: String,
    pub path: String,
    pub canonical_base_url: String,
}

/// Normalizes a provider or endpoint URL:
/// - trims whitespace and trailing `/`
/// - prepends default `https://` if scheme is missing
/// - lowercases scheme and host
/// - extracts `host_port` (distinct ports on the same host stay separate services)
/// - strips a single trailing `/v1` segment
pub fn normalize_provider_url(raw: &str) -> Option<NormalizedProviderUrl> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };

    let parsed = Url::parse(&with_scheme).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }

    let host = parsed.host_str()?.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }

    // `parsed.port()` returns None for default ports (80 for http, 443 for https),
    // and Some(p) for explicit non-default ports so `host:8080` != `host:8443` != `host`.
    let port = parsed.port();
    let host_port = match port {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };

    let mut path = parsed.path().trim_end_matches('/').to_string();
    if path.eq_ignore_ascii_case("/v1") {
        path.clear();
    } else if path.len() > 3 && path[path.len() - 3..].eq_ignore_ascii_case("/v1") {
        path.truncate(path.len() - 3);
        path = path.trim_end_matches('/').to_string();
    }

    let canonical_base_url = format!("{scheme}://{host_port}{path}");

    Some(NormalizedProviderUrl {
        raw: raw.to_string(),
        scheme,
        host,
        port,
        host_port,
        path,
        canonical_base_url,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderEndpointSnapshot {
    pub endpoint_id: String,
    pub api_format: String,
    pub base_url: String,
    #[serde(default = "default_true")]
    pub is_active: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMergeCandidate {
    pub provider_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub is_active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub active_key_count: usize,
    pub total_key_count: usize,
    #[serde(default)]
    pub endpoints: Vec<ProviderEndpointSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeGroupStatus {
    Mergeable,
    BlockedDifferentProductLines,
    SplitOpenRouterPaidFree,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatBaseUrlConflict {
    pub api_format: String,
    pub base_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeGroupPlan {
    pub group_key: String,
    pub host_port: String,
    pub status: MergeGroupStatus,
    pub can_merge: bool,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub survivor_provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub survivor_provider_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub survivor_reason: Option<String>,
    #[serde(default)]
    pub source_provider_ids: Vec<String>,
    #[serde(default)]
    pub member_provider_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicting_formats: Vec<FormatBaseUrlConflict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_survivor_endpoints: Vec<ProviderEndpointSnapshot>,
    pub keys_to_migrate_estimate: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMergeEvaluation {
    pub mergeable_groups: Vec<MergeGroupPlan>,
    pub blocked_groups: Vec<MergeGroupPlan>,
    pub openrouter_split_notes: Vec<String>,
    pub skipped_already_merged: Vec<String>,
    pub ungrouped_provider_ids: Vec<String>,
}

fn primary_normalized_url(provider: &ProviderMergeCandidate) -> Option<NormalizedProviderUrl> {
    if let Some(url) = provider
        .base_url
        .as_deref()
        .and_then(normalize_provider_url)
    {
        return Some(url);
    }
    provider
        .endpoints
        .iter()
        .filter(|ep| ep.is_active)
        .find_map(|ep| normalize_provider_url(&ep.base_url))
        .or_else(|| {
            provider
                .endpoints
                .iter()
                .find_map(|ep| normalize_provider_url(&ep.base_url))
        })
}

fn is_already_merged_shell(provider: &ProviderMergeCandidate) -> bool {
    provider
        .description
        .as_deref()
        .is_some_and(|d| d.to_ascii_lowercase().contains("merged duplicate provider"))
}

fn is_openrouter_host(host: &str) -> bool {
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

fn is_openrouter_free_provider(provider: &ProviderMergeCandidate) -> bool {
    let name_lower = provider.name.to_ascii_lowercase();
    let desc_lower = provider
        .description
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let combined = format!("{name_lower} {desc_lower}");
    combined.contains("free") || combined.contains("免费")
}

fn normalized_format_key(api_format: &str) -> String {
    api_format.trim().to_ascii_lowercase()
}

fn endpoint_url_correctness_score(provider: &ProviderMergeCandidate) -> i32 {
    if provider.endpoints.is_empty() {
        return match provider
            .base_url
            .as_deref()
            .and_then(normalize_provider_url)
        {
            Some(norm) => {
                let mut score = 10;
                if norm.scheme == "https" {
                    score += 5;
                }
                score
            }
            None => 0,
        };
    }

    let mut total = 0i32;
    for ep in &provider.endpoints {
        let raw_lower = ep.base_url.trim().to_ascii_lowercase();
        let Some(norm) = normalize_provider_url(&ep.base_url) else {
            total -= 20;
            continue;
        };
        total += 20;
        if norm.scheme == "https" {
            total += 5;
        }
        // Penalize malformed endpoint paths (duplicate /v1/v1 or accidentally including leaf route)
        if raw_lower.contains("/v1/v1")
            || raw_lower.ends_with("/chat/completions")
            || raw_lower.ends_with("/responses")
            || raw_lower.ends_with("/messages")
        {
            total -= 25;
        }
        if ep.is_active {
            total += 2;
        }
    }
    total / (provider.endpoints.len() as i32)
}

fn distinct_format_count(provider: &ProviderMergeCandidate) -> usize {
    provider
        .endpoints
        .iter()
        .map(|ep| normalized_format_key(&ep.api_format))
        .filter(|fmt| !fmt.is_empty())
        .collect::<BTreeSet<_>>()
        .len()
}

fn evaluate_single_group(
    group_key: String,
    host_port: String,
    members: Vec<&ProviderMergeCandidate>,
) -> MergeGroupPlan {
    let member_provider_ids: Vec<String> = members.iter().map(|p| p.provider_id.clone()).collect();

    // Check core safety rule: within a host:port group, every api_format must map to a unique canonical base_url.
    let mut format_urls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for provider in &members {
        if provider.endpoints.is_empty() {
            if let Some(norm) = provider
                .base_url
                .as_deref()
                .and_then(normalize_provider_url)
            {
                format_urls
                    .entry("default".to_string())
                    .or_default()
                    .insert(norm.canonical_base_url);
            }
        } else {
            for ep in &provider.endpoints {
                let fmt = normalized_format_key(&ep.api_format);
                let fmt_key = if fmt.is_empty() {
                    "default".to_string()
                } else {
                    fmt
                };
                if let Some(norm) = normalize_provider_url(&ep.base_url) {
                    format_urls
                        .entry(fmt_key)
                        .or_default()
                        .insert(norm.canonical_base_url);
                }
            }
        }
    }

    let conflicting_formats: Vec<FormatBaseUrlConflict> = format_urls
        .into_iter()
        .filter(|(_, urls)| urls.len() > 1)
        .map(|(api_format, urls)| FormatBaseUrlConflict {
            api_format,
            base_urls: urls.into_iter().collect(),
        })
        .collect();

    if !conflicting_formats.is_empty() {
        let detail = conflicting_formats
            .iter()
            .map(|c| format!("{} -> [{}]", c.api_format, c.base_urls.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        return MergeGroupPlan {
            group_key,
            host_port,
            status: MergeGroupStatus::BlockedDifferentProductLines,
            can_merge: false,
            reason: format!(
                "Hard block: same host:port has conflicting base_url for identical api_format (distinct product lines): {detail}"
            ),
            survivor_provider_id: None,
            survivor_provider_name: None,
            survivor_reason: None,
            source_provider_ids: Vec::new(),
            member_provider_ids,
            conflicting_formats,
            missing_survivor_endpoints: Vec::new(),
            keys_to_migrate_estimate: 0,
        };
    }

    // Survivor selection:
    // Hard invariant: if any active provider exists in the group, never choose a disabled one.
    // Priority: endpoint base_url correctness > covered api_format count > active key count > is_active.
    let has_active = members.iter().any(|p| p.is_active);
    let mut ranked: Vec<&ProviderMergeCandidate> = members
        .iter()
        .copied()
        .filter(|p| !has_active || p.is_active)
        .collect();

    ranked.sort_by(|a, b| {
        endpoint_url_correctness_score(b)
            .cmp(&endpoint_url_correctness_score(a))
            .then_with(|| distinct_format_count(b).cmp(&distinct_format_count(a)))
            .then_with(|| b.active_key_count.cmp(&a.active_key_count))
            .then_with(|| b.is_active.cmp(&a.is_active))
            .then_with(|| b.total_key_count.cmp(&a.total_key_count))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });

    let survivor = ranked[0];
    let survivor_formats: BTreeSet<String> = survivor
        .endpoints
        .iter()
        .map(|ep| normalized_format_key(&ep.api_format))
        .collect();

    let mut missing_by_format: BTreeMap<String, ProviderEndpointSnapshot> = BTreeMap::new();
    let mut source_provider_ids = Vec::new();
    let mut keys_to_migrate_estimate = 0usize;

    for provider in &members {
        if provider.provider_id == survivor.provider_id {
            continue;
        }
        source_provider_ids.push(provider.provider_id.clone());
        keys_to_migrate_estimate += provider.total_key_count;
        for ep in &provider.endpoints {
            let fmt = normalized_format_key(&ep.api_format);
            if !survivor_formats.contains(&fmt) && !missing_by_format.contains_key(&fmt) {
                missing_by_format.insert(fmt, ep.clone());
            }
        }
    }

    let survivor_reason = format!(
        "url_score={}, formats={}, active_keys={}, is_active={}",
        endpoint_url_correctness_score(survivor),
        distinct_format_count(survivor),
        survivor.active_key_count,
        survivor.is_active
    );

    MergeGroupPlan {
        group_key,
        host_port,
        status: MergeGroupStatus::Mergeable,
        can_merge: true,
        reason: "All endpoints share consistent canonical (api_format -> base_url) mappings"
            .to_string(),
        survivor_provider_id: Some(survivor.provider_id.clone()),
        survivor_provider_name: Some(survivor.name.clone()),
        survivor_reason: Some(survivor_reason),
        source_provider_ids,
        member_provider_ids,
        conflicting_formats: Vec::new(),
        missing_survivor_endpoints: missing_by_format.into_values().collect(),
        keys_to_migrate_estimate,
    }
}

/// Evaluates providers into safe mergeable groups, blocked different-product-line groups,
/// and OpenRouter Paid/Free isolated sub-groups.
pub fn evaluate_provider_merge_group(
    providers: &[ProviderMergeCandidate],
) -> ProviderMergeEvaluation {
    let mut skipped_already_merged = Vec::new();
    let mut ungrouped_provider_ids = Vec::new();
    let mut by_host_port: BTreeMap<String, (String, Vec<&ProviderMergeCandidate>)> =
        BTreeMap::new();

    for provider in providers {
        if is_already_merged_shell(provider) {
            skipped_already_merged.push(provider.provider_id.clone());
            continue;
        }
        let Some(norm) = primary_normalized_url(provider) else {
            ungrouped_provider_ids.push(provider.provider_id.clone());
            continue;
        };
        by_host_port
            .entry(norm.host_port.clone())
            .or_insert_with(|| (norm.host.clone(), Vec::new()))
            .1
            .push(provider);
    }

    let mut mergeable_groups = Vec::new();
    let mut blocked_groups = Vec::new();
    let mut openrouter_split_notes = Vec::new();

    for (host_port, (host, members)) in by_host_port {
        if members.len() < 2 {
            continue;
        }

        if is_openrouter_host(&host) {
            let mut paid = Vec::new();
            let mut free = Vec::new();
            for m in members {
                if is_openrouter_free_provider(m) {
                    free.push(m);
                } else {
                    paid.push(m);
                }
            }
            if !paid.is_empty() && !free.is_empty() {
                openrouter_split_notes.push(format!(
                    "{host_port}: separated {} paid provider(s) from {} free provider(s); OpenRouter Paid and Free are never merged together",
                    paid.len(),
                    free.len()
                ));
            }
            if paid.len() >= 2 {
                let plan =
                    evaluate_single_group(format!("{host_port} [paid]"), host_port.clone(), paid);
                if plan.can_merge {
                    mergeable_groups.push(plan);
                } else {
                    blocked_groups.push(plan);
                }
            }
            if free.len() >= 2 {
                let plan =
                    evaluate_single_group(format!("{host_port} [free]"), host_port.clone(), free);
                if plan.can_merge {
                    mergeable_groups.push(plan);
                } else {
                    blocked_groups.push(plan);
                }
            }
            continue;
        }

        let plan = evaluate_single_group(host_port.clone(), host_port, members);
        if plan.can_merge {
            mergeable_groups.push(plan);
        } else {
            blocked_groups.push(plan);
        }
    }

    ProviderMergeEvaluation {
        mergeable_groups,
        blocked_groups,
        openrouter_split_notes,
        skipped_already_merged,
        ungrouped_provider_ids,
    }
}

/// Normalizes a Gmail/Googlemail identity (or arbitrary name/email string):
/// - extracts email token (stripping suffixes like `[ultra]`, `(pro)`, angle brackets)
/// - lowercases local and domain parts
/// - for `gmail.com` / `googlemail.com`, strips `.` from local-part and canonicalizes domain to `gmail.com`
pub fn normalize_gmail_identity(raw_name_or_email: &str) -> String {
    let trimmed = raw_name_or_email.trim();
    let email_candidate = trimmed
        .split_whitespace()
        .find(|tok| tok.contains('@'))
        .map(|tok| {
            let without_bracket = tok.split('[').next().unwrap_or(tok);
            let without_paren = without_bracket.split('(').next().unwrap_or(without_bracket);
            without_paren.trim_matches(|c: char| {
                matches!(
                    c,
                    '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\''
                )
            })
        });

    let Some(email) = email_candidate.filter(|e| !e.is_empty()) else {
        // Fallback when no '@' is present: strip bracketed suffixes and lowercase.
        let stripped = trimmed
            .split('[')
            .next()
            .unwrap_or(trimmed)
            .split('(')
            .next()
            .unwrap_or(trimmed)
            .trim();
        return stripped.to_ascii_lowercase();
    };

    let Some((local_raw, domain_raw)) = email.split_once('@') else {
        return email.to_ascii_lowercase();
    };

    let local = local_raw.trim().to_ascii_lowercase();
    let domain = domain_raw.trim().to_ascii_lowercase();

    if domain == "gmail.com" || domain == "googlemail.com" {
        let dotless_local: String = local.chars().filter(|c| *c != '.').collect();
        format!("{dotless_local}@gmail.com")
    } else {
        format!("{local}@{domain}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyConservationReport {
    pub conserved: bool,
    pub expected_count: usize,
    pub present_in_survivor_count: usize,
    pub dead_excluded_count: usize,
    pub missing_hashes: Vec<String>,
    pub unexpected_missing_migrated: Vec<String>,
}

/// Verifies strict key conservation by `sha256[:12]`:
/// every key in `before_hashes` (excluding `dead_hashes`) and every key in `migrated_hashes`
/// must actually be present in `survivor_after_hashes` after re-revealing the survivor's keys.
/// Catches silent key loss caused by false duplicate-skipping or failed key creation.
pub fn verify_key_conservation(
    before_hashes: &BTreeSet<String>,
    migrated_hashes: &BTreeSet<String>,
    dead_hashes: &BTreeSet<String>,
    survivor_after_hashes: &BTreeSet<String>,
) -> KeyConservationReport {
    let mut expected: BTreeSet<String> = before_hashes
        .iter()
        .filter(|h| !dead_hashes.contains(*h))
        .cloned()
        .collect();
    for h in migrated_hashes {
        if !dead_hashes.contains(h) {
            expected.insert(h.clone());
        }
    }

    let missing_hashes: Vec<String> = expected
        .iter()
        .filter(|h| !survivor_after_hashes.contains(*h))
        .cloned()
        .collect();

    let unexpected_missing_migrated: Vec<String> = migrated_hashes
        .iter()
        .filter(|h| !dead_hashes.contains(*h) && !survivor_after_hashes.contains(*h))
        .cloned()
        .collect();

    let present_in_survivor_count = expected.len().saturating_sub(missing_hashes.len());

    KeyConservationReport {
        conserved: missing_hashes.is_empty(),
        expected_count: expected.len(),
        present_in_survivor_count,
        dead_excluded_count: before_hashes
            .iter()
            .filter(|h| dead_hashes.contains(*h))
            .count(),
        missing_hashes,
        unexpected_missing_migrated,
    }
}

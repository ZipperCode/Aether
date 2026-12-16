//! Pure whitelist cookie jar and LB routing-affinity cookie policy for Codex upstreams.
//!
//! Only explicitly allowed OpenAI / Cloudflare session cookies on `chatgpt.com` or `openai.com`
//! are retained. Unknown cookies, third-party domains, oversized payloads, and control characters
//! are rejected so upstream `Set-Cookie` headers cannot poison or bloat runtime KV storage.

use std::collections::HashSet;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;

pub const CODEX_COOKIE_JAR_MAX_ENTRIES: usize = 32;
pub const CODEX_COOKIE_MAX_VALUE_BYTES: usize = 1024;
pub const CODEX_COOKIE_JAR_MAX_TOTAL_BYTES: usize = 64 * 1024;
pub const CODEX_COOKIE_JAR_MAX_TTL_SECS: u64 = 24 * 60 * 60;
pub const CODEX_LB_AFFINITY_MAX_TTL_SECS: u64 = 30 * 60;
pub const CODEX_CF_CLEARANCE_COOKIE_NAME: &str = "cf_clearance";

pub const CODEX_ALLOWED_ACCOUNT_COOKIES: &[&str] = &[
    "oai-did",
    CODEX_CF_CLEARANCE_COOKIE_NAME,
    "__cf_bm",
    "_cfuvid",
    "__Secure-next-auth.session-token",
    "__Secure-authjs.session-token",
];

pub const CODEX_ALLOWED_LB_AFFINITY_COOKIES: &[&str] = &["__oailb", "__cflb"];

pub const CODEX_ALLOWED_COOKIE_DOMAINS: &[&str] = &["chatgpt.com", "openai.com"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexCookieEntry {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexCookieRemoval {
    pub name: String,
    pub domain: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexCookieParseResult {
    pub account_upserts: Vec<CodexCookieEntry>,
    pub account_removals: Vec<CodexCookieRemoval>,
    pub lb_upserts: Vec<CodexCookieEntry>,
    pub lb_removals: Vec<CodexCookieRemoval>,
}

impl CodexCookieParseResult {
    pub fn is_empty(&self) -> bool {
        self.account_upserts.is_empty()
            && self.account_removals.is_empty()
            && self.lb_upserts.is_empty()
            && self.lb_removals.is_empty()
    }
}

pub fn codex_cookie_url_origin(request_url: &str) -> Option<String> {
    let url = Url::parse(request_url).ok()?;
    let host = normalized_host(url.host_str()?)?;
    if !domain_in_allowed_list(&host) {
        return None;
    }
    let scheme = match url.scheme() {
        "https" | "wss" => "https",
        "http" | "ws" => "http",
        _ => return None,
    };
    match url.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

pub fn is_allowed_codex_cookie_url(request_url: &str) -> bool {
    codex_cookie_url_origin(request_url).is_some()
}

pub fn parse_codex_set_cookie_headers(
    request_url: &str,
    set_cookie_headers: &[String],
    now_unix_secs: u64,
) -> CodexCookieParseResult {
    let mut result = CodexCookieParseResult::default();
    let Ok(url) = Url::parse(request_url) else {
        return result;
    };
    let Some(request_host) = url.host_str().and_then(normalized_host) else {
        return result;
    };
    if !domain_in_allowed_list(&request_host) {
        return result;
    }
    let default_path = default_cookie_path(url.path());

    for raw in set_cookie_headers {
        let trimmed = raw.trim();
        if trimmed.is_empty() || has_control_chars(trimmed) {
            continue;
        }
        let mut parts = trimmed.split(';');
        let Some(name_value) = parts.next() else {
            continue;
        };
        let Some((raw_name, raw_value)) = name_value.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        let is_account_cookie = CODEX_ALLOWED_ACCOUNT_COOKIES.contains(&name);
        let is_lb_cookie = CODEX_ALLOWED_LB_AFFINITY_COOKIES.contains(&name);
        if !is_account_cookie && !is_lb_cookie {
            continue;
        }
        if value.len() > CODEX_COOKIE_MAX_VALUE_BYTES || value.contains(';') {
            continue;
        }

        let mut domain_attr: Option<String> = None;
        let mut path_attr: Option<String> = None;
        let mut secure = false;
        let mut max_age: Option<i64> = None;
        let mut expires: Option<u64> = None;
        let mut invalid = false;

        for attr in parts {
            let attr = attr.trim();
            if attr.is_empty() {
                continue;
            }
            if let Some((attr_name, attr_val)) = attr.split_once('=') {
                let key = attr_name.trim();
                let val = attr_val.trim();
                if key.eq_ignore_ascii_case("domain") {
                    let Some(normalized) = normalized_domain_attr(val) else {
                        invalid = true;
                        break;
                    };
                    domain_attr = Some(normalized);
                } else if key.eq_ignore_ascii_case("path") {
                    if val.starts_with('/') {
                        path_attr = Some(val.to_string());
                    }
                } else if key.eq_ignore_ascii_case("max-age") {
                    if let Ok(parsed) = val.parse::<i64>() {
                        max_age = Some(parsed);
                    }
                } else if key.eq_ignore_ascii_case("expires") {
                    if let Some(ts) = parse_cookie_expires(val) {
                        expires = Some(ts);
                    }
                }
            } else if attr.eq_ignore_ascii_case("secure") {
                secure = true;
            }
        }
        if invalid {
            continue;
        }

        let (domain, host_only) = match domain_attr {
            Some(domain) => {
                if !domain_matches_host(&domain, &request_host) || !domain_in_allowed_list(&domain)
                {
                    continue;
                }
                (domain, false)
            }
            None => (request_host.clone(), true),
        };
        let path = path_attr.unwrap_or_else(|| default_path.clone());

        if name.starts_with("__Secure-") && !secure {
            continue;
        }

        let max_ttl = if is_lb_cookie {
            CODEX_LB_AFFINITY_MAX_TTL_SECS
        } else {
            CODEX_COOKIE_JAR_MAX_TTL_SECS
        };

        // Per RFC 6265, Max-Age takes precedence over Expires.
        let (is_removal, expires_at) = if value.is_empty() {
            (true, None)
        } else if let Some(age) = max_age {
            if age <= 0 {
                (true, None)
            } else {
                let capped = (age as u64).min(max_ttl);
                (false, Some(now_unix_secs.saturating_add(capped)))
            }
        } else if let Some(exp) = expires {
            if exp <= now_unix_secs {
                (true, None)
            } else {
                let capped = exp.min(now_unix_secs.saturating_add(max_ttl));
                (false, Some(capped))
            }
        } else {
            (false, Some(now_unix_secs.saturating_add(max_ttl)))
        };

        if is_removal {
            let removal = CodexCookieRemoval {
                name: name.to_string(),
                domain,
                path,
            };
            if is_lb_cookie {
                result.lb_removals.push(removal);
            } else {
                result.account_removals.push(removal);
            }
        } else {
            let entry = CodexCookieEntry {
                name: name.to_string(),
                value: value.to_string(),
                domain,
                host_only,
                path,
                secure,
                expires_at_unix_secs: expires_at,
            };
            if is_lb_cookie {
                result.lb_upserts.push(entry);
            } else {
                result.account_upserts.push(entry);
            }
        }
    }

    result
}

pub fn merge_codex_cookie_entries(
    existing: Vec<CodexCookieEntry>,
    upserts: &[CodexCookieEntry],
    removals: &[CodexCookieRemoval],
    now_unix_secs: u64,
) -> Vec<CodexCookieEntry> {
    let mut entries: Vec<CodexCookieEntry> = existing
        .into_iter()
        .filter(|entry| !is_cookie_expired(entry, now_unix_secs))
        .collect();

    for removal in removals {
        entries.retain(|entry| {
            !(entry.name == removal.name
                && entry.domain.eq_ignore_ascii_case(&removal.domain)
                && entry.path == removal.path)
        });
    }

    for upsert in upserts {
        if is_cookie_expired(upsert, now_unix_secs) {
            continue;
        }
        entries.retain(|entry| {
            !(entry.name == upsert.name
                && entry.domain.eq_ignore_ascii_case(&upsert.domain)
                && entry.path == upsert.path)
        });
        entries.push(upsert.clone());
    }

    if entries.len() > CODEX_COOKIE_JAR_MAX_ENTRIES {
        let excess = entries.len() - CODEX_COOKIE_JAR_MAX_ENTRIES;
        entries.drain(0..excess);
    }

    while serialized_entries_bytes(&entries) > CODEX_COOKIE_JAR_MAX_TOTAL_BYTES
        && !entries.is_empty()
    {
        entries.remove(0);
    }

    entries
}

pub fn evict_codex_cookie_by_name(entries: &mut Vec<CodexCookieEntry>, name: &str) -> bool {
    let before = entries.len();
    entries.retain(|entry| entry.name != name);
    entries.len() != before
}

pub fn codex_cookie_entries_ttl_secs(
    entries: &[CodexCookieEntry],
    now_unix_secs: u64,
    max_ttl_secs: u64,
) -> Option<u64> {
    let mut max_remaining: u64 = 0;
    for entry in entries {
        match entry.expires_at_unix_secs {
            Some(expires_at) if expires_at > now_unix_secs => {
                max_remaining = max_remaining.max(expires_at - now_unix_secs);
            }
            Some(_) => {}
            None => {
                max_remaining = max_remaining.max(max_ttl_secs);
            }
        }
    }
    let bounded = max_remaining.min(max_ttl_secs);
    (bounded > 0).then_some(bounded)
}

pub fn build_codex_cookie_header(
    request_url: &str,
    account_cookies: &[CodexCookieEntry],
    lb_cookies: &[CodexCookieEntry],
    existing_cookie_header: Option<&str>,
    now_unix_secs: u64,
) -> Option<String> {
    let url = Url::parse(request_url).ok()?;
    let request_host = normalized_host(url.host_str()?)?;
    if !domain_in_allowed_list(&request_host) {
        return None;
    }
    let request_path = url.path();
    let is_secure_scheme = matches!(url.scheme(), "https" | "wss");

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    for entry in account_cookies.iter().chain(lb_cookies.iter()) {
        if is_cookie_expired(entry, now_unix_secs) {
            continue;
        }
        if entry.secure && !is_secure_scheme {
            continue;
        }
        if entry.host_only {
            if !entry.domain.eq_ignore_ascii_case(&request_host) {
                continue;
            }
        } else if !domain_matches_host(&entry.domain, &request_host) {
            continue;
        }
        if !path_matches(&entry.path, request_path) {
            continue;
        }
        if seen_names.insert(entry.name.clone()) {
            pairs.push((entry.name.clone(), entry.value.clone()));
        } else if let Some(slot) = pairs.iter_mut().find(|(name, _)| name == &entry.name) {
            slot.1 = entry.value.clone();
        }
    }

    if pairs.is_empty() {
        return None;
    }

    if let Some(existing) = existing_cookie_header {
        for segment in existing.split(';') {
            let trimmed = segment.trim();
            let Some((raw_name, raw_val)) = trimmed.split_once('=') else {
                continue;
            };
            let name = raw_name.trim();
            let val = raw_val.trim();
            if name.is_empty() || seen_names.contains(name) {
                continue;
            }
            seen_names.insert(name.to_string());
            pairs.push((name.to_string(), val.to_string()));
        }
    }

    Some(
        pairs
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn serialized_entries_bytes(entries: &[CodexCookieEntry]) -> usize {
    entries
        .iter()
        .map(|entry| entry.name.len() + entry.value.len() + entry.domain.len() + entry.path.len())
        .sum()
}

fn is_cookie_expired(entry: &CodexCookieEntry, now_unix_secs: u64) -> bool {
    entry
        .expires_at_unix_secs
        .is_some_and(|expires_at| expires_at <= now_unix_secs)
}

fn has_control_chars(value: &str) -> bool {
    value.chars().any(|ch| ch.is_control() && ch != '\t')
}

fn normalized_host(host: &str) -> Option<String> {
    let trimmed = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn normalized_domain_attr(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.contains('/') || has_control_chars(&trimmed) {
        return None;
    }
    Some(trimmed)
}

fn domain_in_allowed_list(domain: &str) -> bool {
    CODEX_ALLOWED_COOKIE_DOMAINS
        .iter()
        .any(|allowed| domain_matches_host(allowed, domain))
}

fn domain_matches_host(cookie_domain: &str, request_host: &str) -> bool {
    if request_host.eq_ignore_ascii_case(cookie_domain) {
        return true;
    }
    request_host
        .strip_suffix(cookie_domain)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

fn default_cookie_path(request_path: &str) -> String {
    if !request_path.starts_with('/') {
        return "/".to_string();
    }
    match request_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => request_path[..idx].to_string(),
    }
}

fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    let request_path = if request_path.is_empty() {
        "/"
    } else {
        request_path
    };
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/')
        || request_path
            .as_bytes()
            .get(cookie_path.len())
            .is_some_and(|byte| *byte == b'/')
}

fn parse_cookie_expires(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return u64::try_from(dt.timestamp()).ok();
    }
    for format in [
        "%a, %d-%b-%Y %H:%M:%S GMT",
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, format) {
            return u64::try_from(naive.and_utc().timestamp()).ok();
        }
    }
    if let Ok(dt) = trimmed.parse::<DateTime<Utc>>() {
        return u64::try_from(dt.timestamp()).ok();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_whitelisted_account_and_lb_cookies_and_rejects_foreign_or_unknown() {
        let now = 1_700_000_000;
        let headers = vec![
            "oai-did=did-123; Domain=.chatgpt.com; Path=/; Max-Age=7200; Secure".to_string(),
            "cf_clearance=cf-abc; Path=/; Max-Age=1800; Secure; HttpOnly".to_string(),
            "__oailb=node-a; Path=/; Max-Age=3600; Secure".to_string(),
            "random_tracker=dropme; Path=/; Max-Age=3600".to_string(),
            "cf_clearance=evil; Domain=evil.com; Path=/; Max-Age=3600; Secure".to_string(),
            "__Secure-authjs.session-token=insecure; Path=/".to_string(),
        ];

        let parsed = parse_codex_set_cookie_headers(
            "https://chatgpt.com/backend-api/codex/responses",
            &headers,
            now,
        );
        assert_eq!(parsed.account_upserts.len(), 2);
        assert_eq!(parsed.account_upserts[0].name, "oai-did");
        assert_eq!(parsed.account_upserts[0].domain, "chatgpt.com");
        assert!(!parsed.account_upserts[0].host_only);
        assert_eq!(parsed.account_upserts[1].name, "cf_clearance");
        assert!(parsed.account_upserts[1].host_only);

        assert_eq!(parsed.lb_upserts.len(), 1);
        assert_eq!(parsed.lb_upserts[0].name, "__oailb");
        assert_eq!(
            parsed.lb_upserts[0].expires_at_unix_secs,
            Some(now + CODEX_LB_AFFINITY_MAX_TTL_SECS)
        );

        let header = build_codex_cookie_header(
            "https://chatgpt.com/backend-api/codex/responses",
            &parsed.account_upserts,
            &parsed.lb_upserts,
            None,
            now + 10,
        )
        .expect("cookie header should build");
        assert_eq!(
            header,
            "oai-did=did-123; cf_clearance=cf-abc; __oailb=node-a"
        );

        // Subdomain matches non-host-only `oai-did` only; host-only `cf_clearance` does not leak.
        let sub_header = build_codex_cookie_header(
            "https://ws.chatgpt.com/backend-api/codex/responses",
            &parsed.account_upserts,
            &[],
            None,
            now + 10,
        )
        .expect("subdomain cookie header should build");
        assert_eq!(sub_header, "oai-did=did-123");
    }

    #[test]
    fn merges_removals_and_evicts_cf_clearance_on_challenge() {
        let now = 1_700_000_000;
        let initial = parse_codex_set_cookie_headers(
            "https://chatgpt.com/backend-api/codex/responses",
            &[
                "oai-did=did-1; Path=/; Max-Age=3600; Secure".to_string(),
                "cf_clearance=cf-old; Path=/; Max-Age=3600; Secure".to_string(),
            ],
            now,
        );
        let mut jar = merge_codex_cookie_entries(Vec::new(), &initial.account_upserts, &[], now);
        assert_eq!(jar.len(), 2);

        assert!(evict_codex_cookie_by_name(
            &mut jar,
            CODEX_CF_CLEARANCE_COOKIE_NAME
        ));
        assert_eq!(jar.len(), 1);
        assert_eq!(jar[0].name, "oai-did");

        let expire_did = parse_codex_set_cookie_headers(
            "https://chatgpt.com/backend-api/codex/responses",
            &["oai-did=; Path=/; Max-Age=0".to_string()],
            now + 5,
        );
        let jar = merge_codex_cookie_entries(
            jar,
            &expire_did.account_upserts,
            &expire_did.account_removals,
            now + 5,
        );
        assert!(jar.is_empty());
    }
}

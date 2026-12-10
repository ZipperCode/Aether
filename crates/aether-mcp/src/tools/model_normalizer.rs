//! Model name normalization, Rust `regex` validation, anti-downgrade guardrails,
//! and model-family generation replacement pairing.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Fixed OAuth template provider types that must not be overwritten by generic
/// upstream model polling or bulk priority convergence.
pub const FIXED_OAUTH_TEMPLATE_PROVIDERS: &[&str] = &[
    "claude_code",
    "codex",
    "antigravity",
    "gemini_cli",
    "grok",
    "kiro",
    "vertex_ai",
    "windsurf",
    "xai",
];

pub fn is_fixed_oauth_template_provider(provider_type: &str) -> bool {
    let normalized = provider_type.trim().to_ascii_lowercase();
    FIXED_OAUTH_TEMPLATE_PROVIDERS
        .iter()
        .any(|t| *t == normalized)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InvalidRegexEntry {
    pub pattern: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Low = 1,
    Medium = 2,
    High = 3,
}

impl ModelTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl std::fmt::Display for ModelVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.patch > 0 {
            write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
        } else if self.minor > 0 {
            write!(f, "{}.{}", self.major, self.minor)
        } else {
            write!(f, "{}", self.major)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplacementCandidate {
    pub retired_model: String,
    pub replacement_model: String,
    pub family_slot: String,
    pub confidence: f64,
    pub confidence_level: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement_version: Option<String>,
}

const HIGH_TIER_TOKENS: &[&str] = &[
    "opus", "astra", "sol", "pro", "max", "ultra", "flagship", "apex", "prime", "heavy", "large",
    "super", "supreme", "elite", "omega",
];

const MEDIUM_TIER_TOKENS: &[&str] = &[
    "sonnet", "medium", "standard", "base", "plus", "balanced", "regular",
];

const LOW_TIER_TOKENS: &[&str] = &[
    "haiku", "luna", "mini", "flash", "nano", "lite", "micro", "tiny", "small", "instant", "spark",
    "air", "eco", "light",
];

const KNOWN_FAMILIES: &[&str] = &[
    "gpt", "claude", "glm", "gemini", "deepseek", "qwen", "llama", "mistral", "mixtral", "grok",
    "kimi", "minimax", "doubao", "ernie", "yi", "command", "nova", "sonar", "codex", "gemma",
    "phi", "jamba", "hunyuan", "step", "moonshot",
];

/// Validate a model mapping pattern against Rust's `regex` engine.
/// Explicitly rejects PCRE lookaround (`(?=...)`, `(?!...)`, `(?<=...)`, `(?<!...)`),
/// backreferences (`\1`..`\9`, `\k<...>`), empty patterns, and any syntax unsupported by `regex`.
pub fn validate_mapping_regex(pattern: &str) -> Result<Regex, String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err("mapping regex pattern must not be empty".to_string());
    }

    if let Some(feature) = detect_unsupported_pcre_feature(trimmed) {
        return Err(format!(
            "unsupported regex feature ({feature}) in pattern `{trimmed}`: Rust `regex` engine rejects lookaround and backreferences"
        ));
    }

    Regex::new(trimmed).map_err(|err| format!("invalid Rust regex `{trimmed}`: {err}"))
}

fn detect_unsupported_pcre_feature(pattern: &str) -> Option<&'static str> {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut in_char_class = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if i + 1 < bytes.len() {
                let next = bytes[i + 1];
                if !in_char_class {
                    if (b'1'..=b'9').contains(&next) {
                        return Some("backreference");
                    }
                    if next == b'k' && i + 2 < bytes.len() && bytes[i + 2] == b'<' {
                        return Some("named backreference");
                    }
                }
                i += 2;
                continue;
            }
            break;
        }
        if b == b'[' && !in_char_class {
            in_char_class = true;
            i += 1;
            continue;
        }
        if b == b']' && in_char_class {
            in_char_class = false;
            i += 1;
            continue;
        }
        if !in_char_class && b == b'(' && i + 2 < bytes.len() && bytes[i + 1] == b'?' {
            let third = bytes[i + 2];
            if third == b'=' {
                return Some("positive lookahead (?=...)");
            }
            if third == b'!' {
                return Some("negative lookahead (?!...)");
            }
            if third == b'<' && i + 3 < bytes.len() {
                let fourth = bytes[i + 3];
                if fourth == b'=' {
                    return Some("positive lookbehind (?<=...)");
                }
                if fourth == b'!' {
                    return Some("negative lookbehind (?<!...)");
                }
            }
        }
        i += 1;
    }

    None
}

/// Compile a list of mapping patterns, separating valid compiled regexes from broken ones.
pub fn validate_mapping_patterns(patterns: &[String]) -> (Vec<Regex>, Vec<InvalidRegexEntry>) {
    let mut compiled = Vec::new();
    let mut invalid = Vec::new();
    for pattern in patterns {
        match validate_mapping_regex(pattern) {
            Ok(re) => compiled.push(re),
            Err(reason) => invalid.push(InvalidRegexEntry {
                pattern: pattern.clone(),
                reason,
            }),
        }
    }
    (compiled, invalid)
}

/// Strip leading vendor path segments such as `zai-org/`, `openai/`, `anthropic/`, `models/`.
pub fn strip_vendor_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.rsplit_once('/') {
        Some((_, tail)) if !tail.is_empty() => tail.trim(),
        _ => trimmed,
    }
}

/// Normalize a raw upstream model name into a canonical lowercase hyphenated identifier
/// without vendor prefix (preserving version dots like `5.3` or `6.2`).
pub fn normalize_model_name(raw: &str) -> String {
    let stripped = strip_vendor_prefix(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_hyphen = false;

    for ch in stripped.chars() {
        let mapped = match ch {
            '_' | ' ' | '\t' => '-',
            other => other.to_ascii_lowercase(),
        };
        if mapped == '-' {
            if !prev_hyphen && !out.is_empty() {
                out.push('-');
                prev_hyphen = true;
            }
        } else {
            out.push(mapped);
            prev_hyphen = false;
        }
    }

    out.trim_matches('-').to_string()
}

/// Compute a looser comparison key that equates `-`, `_`, and `.` separators and strips
/// trailing date snapshots (e.g. `-20250514`, `-2025-05-14`) so variant spellings like
/// `anthropic/claude-opus-4-6`, `claude-opus-4.6`, and `claude_opus_4_6` resolve to the
/// same canonical key.
pub fn normalize_comparison_key(raw: &str) -> String {
    let stripped = strip_trailing_date_snapshot(&normalize_model_name(raw));
    let mut out = String::with_capacity(stripped.len());
    let mut prev_hyphen = false;

    for ch in stripped.chars() {
        let mapped = match ch {
            '.' | '_' | '-' | ' ' | ':' => '-',
            other => other.to_ascii_lowercase(),
        };
        if mapped == '-' {
            if !prev_hyphen && !out.is_empty() {
                out.push('-');
                prev_hyphen = true;
            }
        } else {
            out.push(mapped);
            prev_hyphen = false;
        }
    }

    out.trim_matches('-').to_string()
}

/// Strip trailing snapshot date suffixes such as `-20250514`, `-2025-05-14`, `@20250514`.
pub fn strip_trailing_date_snapshot(normalized: &str) -> String {
    let s = normalized.trim();
    // Strip `@YYYYMMDD`
    if let Some((head, tail)) = s.rsplit_once('@') {
        if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()) && !head.is_empty() {
            return head.trim_end_matches('-').to_string();
        }
    }
    // Strip `-YYYYMMDD`
    if let Some((head, tail)) = s.rsplit_once('-') {
        if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(year) = tail[..4].parse::<u32>() {
                if (2020..=2099).contains(&year) && !head.is_empty() {
                    return head.to_string();
                }
            }
        }
    }
    // Strip `-YYYY-MM-DD`
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() >= 4 {
        let n = parts.len();
        let y = parts[n - 3];
        let m = parts[n - 2];
        let d = parts[n - 1];
        if y.len() == 4
            && m.len() == 2
            && d.len() == 2
            && y.bytes().all(|b| b.is_ascii_digit())
            && m.bytes().all(|b| b.is_ascii_digit())
            && d.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(year) = y.parse::<u32>() {
                if (2020..=2099).contains(&year) {
                    return parts[..n - 3].join("-");
                }
            }
        }
    }
    s.to_string()
}

/// Generate a standard vendor-prefix-optional Rust regex `^(?:.*/)?(?i)<escaped>$`
/// for a canonical (or raw vendor-prefixed) model name.
///
/// Metacharacters such as `.` are escaped (`\.`) so `gpt-6.2-sol` matches `gpt-6.2-sol`
/// and `openai/gpt-6.2-sol` (case-insensitively), while rejecting `gpt-6x2-sol`.
pub fn build_canonical_mapping_regex(canonical_name: &str) -> String {
    let stripped = strip_vendor_prefix(canonical_name);
    let escaped = regex::escape(&stripped.to_ascii_lowercase());
    format!("^(?:.*/)?(?i){escaped}$")
}

/// Generate a separator-tolerant variant regex that accepts `-`, `_`, or `.` between
/// version/name segments while keeping all alphanumeric tokens exact and anchored.
pub fn build_separator_variant_regex(canonical_name: &str) -> String {
    let stripped = strip_vendor_prefix(canonical_name).to_ascii_lowercase();
    let mut body = String::with_capacity(stripped.len() + 16);
    for ch in stripped.chars() {
        match ch {
            '-' | '_' => body.push_str("[-_]"),
            '.' => body.push_str(r"[\.-]"),
            other => {
                let mut buf = [0u8; 4];
                body.push_str(&regex::escape(other.encode_utf8(&mut buf)));
            }
        }
    }
    format!("^(?:.*/)?(?i){body}$")
}

/// Extract clean lowercase tokens from a model name or regex pattern branch.
fn extract_model_tokens(raw: &str) -> Vec<String> {
    let cleaned = strip_regex_wrappers(raw);
    let stripped = strip_vendor_prefix(&cleaned);
    let mut tokens = Vec::new();
    let mut cur = String::new();

    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Strip common regex anchors, inline flags (`(?i)`), prefix groups (`(?:.*/)?`),
/// and escape backslashes from a pattern branch so tier/version analysis inspects
/// the underlying model identifier.
fn strip_regex_wrappers(pattern: &str) -> String {
    let mut s = pattern.trim().to_string();
    // Repeatedly strip outer anchors and inline flags
    loop {
        let before = s.clone();
        if let Some(rest) = s.strip_prefix('^') {
            s = rest.to_string();
        }
        if let Some(rest) = s.strip_suffix('$') {
            s = rest.to_string();
        }
        for flag in ["(?i)", "(?-i)", "(?m)", "(?s)", "(?x)"] {
            if let Some(rest) = s.strip_prefix(flag) {
                s = rest.to_string();
            }
        }
        for prefix in ["(?:.*/)?", "(?:[^/]+/)?", "(.*/)?", "(?:.+/)?"] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.to_string();
            }
        }
        if s == before {
            break;
        }
    }
    // Strip inline flags inside string too
    for flag in ["(?i)", "(?-i)", "(?i:", "(?:"] {
        s = s.replace(flag, "");
    }
    // Unescape common escaped literals like `\.` and `\-`
    s = s
        .replace(r"\.", ".")
        .replace(r"\-", "-")
        .replace(r"\_", "_")
        .replace(r"\/", "/");
    // Collapse simple separator character classes like `[-_.]` or `[\.-]` to `-`
    static CLASS_RE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\[[\\.\-_]+\]").expect("static regex compiles"));
    s = CLASS_RE.replace_all(&s, "-").to_string();
    s.trim_matches(|c| matches!(c, '(' | ')' | '^' | '$'))
        .to_string()
}

/// Classify a model name or pattern branch into its capability tier (Low / Medium / High).
/// Low-tier modifiers (e.g. `mini`, `flash`, `lite`, `nano`, `haiku`, `luna`) take precedence
/// when combined with another token (such as `pro-lite` or `gpt-4o-mini`).
pub fn classify_model_tier(name: &str) -> Option<ModelTier> {
    let tokens = extract_model_tokens(name);
    if tokens.is_empty() {
        return None;
    }

    if tokens.iter().any(|t| LOW_TIER_TOKENS.contains(&t.as_str())) {
        return Some(ModelTier::Low);
    }
    if tokens
        .iter()
        .any(|t| HIGH_TIER_TOKENS.contains(&t.as_str()))
    {
        return Some(ModelTier::High);
    }
    if tokens
        .iter()
        .any(|t| MEDIUM_TIER_TOKENS.contains(&t.as_str()))
    {
        return Some(ModelTier::Medium);
    }
    None
}

/// Extract the model family identifier (e.g. `gpt`, `claude`, `glm`, `gemini`, `deepseek`, `o`).
pub fn extract_model_family(name: &str) -> Option<String> {
    let tokens = extract_model_tokens(name);
    for token in &tokens {
        if KNOWN_FAMILIES.contains(&token.as_str()) {
            return Some(token.clone());
        }
        // OpenAI o-series (`o1`, `o3`, `o4`)
        if token.len() == 2 && token.starts_with('o') && token.as_bytes()[1].is_ascii_digit() {
            return Some("openai-o".to_string());
        }
        // Prefix matches like `gpt4`, `glm5`, `qwen3`
        for &fam in KNOWN_FAMILIES {
            if let Some(rest) = token.strip_prefix(fam) {
                if !rest.is_empty() && rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                    return Some(fam.to_string());
                }
            }
        }
    }
    tokens
        .into_iter()
        .find(|t| t.bytes().all(|b| b.is_ascii_alphabetic()) && t.len() >= 2)
}

/// Extract the primary model version tuple `(major, minor, patch)`, ignoring 8-digit
/// date stamps (`20250514`), 4-digit years (`2025`), and parameter/context counts (`70b`, `128k`).
pub fn extract_model_version(name: &str) -> Option<ModelVersion> {
    let cleaned = strip_trailing_date_snapshot(&normalize_model_name(&strip_regex_wrappers(name)));
    let segments: Vec<&str> = cleaned.split('-').filter(|s| !s.is_empty()).collect();

    let mut i = 0;
    while i < segments.len() {
        let seg = segments[i];

        // 1. Dotted numeric version like `6.2`, `5.3`, `3.5.1`, or `v3.2`
        let dot_candidate = seg.strip_prefix('v').unwrap_or(seg);
        if dot_candidate.contains('.') {
            let parts: Vec<&str> = dot_candidate.split('.').collect();
            if (2..=3).contains(&parts.len())
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            {
                if let (Ok(major), Ok(minor)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    let patch = if parts.len() == 3 {
                        parts[2].parse::<u32>().unwrap_or(0)
                    } else {
                        0
                    };
                    if major < 1000 {
                        return Some(ModelVersion {
                            major,
                            minor,
                            patch,
                        });
                    }
                }
            }
        }

        // 2. Pure numeric segment (possibly followed by another minor numeric segment like `4-6` or `3-5`)
        if is_small_version_number(seg) {
            let major = seg.parse::<u32>().ok()?;
            let mut minor = 0;
            let mut patch = 0;
            if i + 1 < segments.len() && is_small_version_number(segments[i + 1]) {
                minor = segments[i + 1].parse::<u32>().unwrap_or(0);
                if i + 2 < segments.len() && is_small_version_number(segments[i + 2]) {
                    patch = segments[i + 2].parse::<u32>().unwrap_or(0);
                }
            }
            return Some(ModelVersion {
                major,
                minor,
                patch,
            });
        }

        // 3. Embedded version like `4o`, `v3`, `r1`, `o3`, `gpt4`, `qwen3`
        if let Some(ver) = extract_embedded_version(seg) {
            return Some(ver);
        }

        i += 1;
    }

    None
}

fn is_small_version_number(seg: &str) -> bool {
    if seg.is_empty() || seg.len() > 2 || !seg.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    seg.parse::<u32>().is_ok_and(|n| n <= 99)
}

fn extract_embedded_version(seg: &str) -> Option<ModelVersion> {
    // Exclude context/parameter sizes such as `70b`, `8b`, `128k`, `1m`, `32k`, `200k`
    let bytes = seg.as_bytes();
    if bytes.len() >= 2 {
        let last = bytes[bytes.len() - 1];
        if matches!(last, b'b' | b'k' | b'm')
            && bytes[..bytes.len() - 1]
                .iter()
                .all(|b| b.is_ascii_digit() || *b == b'.')
        {
            return None;
        }
    }

    // e.g. `4o` -> (4, 0, 0)
    if bytes.len() == 2 && bytes[0].is_ascii_digit() && bytes[1] == b'o' {
        return Some(ModelVersion {
            major: (bytes[0] - b'0') as u32,
            minor: 0,
            patch: 0,
        });
    }

    // e.g. `o3`, `o4`, `r1`, `v3`
    if bytes.len() == 2 && matches!(bytes[0], b'o' | b'r' | b'v') && bytes[1].is_ascii_digit() {
        return Some(ModelVersion {
            major: (bytes[1] - b'0') as u32,
            minor: 0,
            patch: 0,
        });
    }

    // e.g. `qwen3`, `glm5`, `gpt4`
    for &fam in KNOWN_FAMILIES {
        if let Some(rest) = seg.strip_prefix(fam) {
            if is_small_version_number(rest) {
                if let Ok(major) = rest.parse::<u32>() {
                    return Some(ModelVersion {
                        major,
                        minor: 0,
                        patch: 0,
                    });
                }
            }
        }
    }

    None
}

/// Split top-level regex alternation branches (`a|b`) outside parentheses and character classes.
fn split_top_level_alternations(pattern: &str) -> Vec<String> {
    let mut branches = Vec::new();
    let mut current = String::new();
    let mut paren_depth = 0usize;
    let mut in_char_class = false;
    let mut escaped = false;

    for ch in pattern.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '[' && !in_char_class {
            in_char_class = true;
            current.push(ch);
            continue;
        }
        if ch == ']' && in_char_class {
            in_char_class = false;
            current.push(ch);
            continue;
        }
        if !in_char_class {
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                '|' if paren_depth == 0 => {
                    branches.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            }
        }
        current.push(ch);
    }
    if !current.is_empty() {
        branches.push(current);
    }
    branches
}

fn is_overly_broad_wildcard(pattern: &str) -> bool {
    let stripped = pattern
        .trim()
        .trim_start_matches('^')
        .trim_end_matches('$')
        .trim();
    matches!(stripped, ".*" | ".+" | "(?:.*)" | "(?:.+)" | "[\\s\\S]*")
}

/// Hardcoded anti-downgrade guardrail (CRITICAL).
///
/// Rejects any mapping that would silently downgrade a higher-tier or newer-version
/// global model onto a lower-tier or older-version upstream model/pattern:
/// - Tier downgrades: `astra`/`sol`/`opus`/`pro`/`max`/`ultra` -> `sonnet`/`haiku`/`luna`/`mini`/`flash`/`nano`/`lite`,
///   `sonnet`/`medium` -> `haiku`/`luna`/`mini`/`flash`/`nano`/`lite`,
///   or an unmarked flagship (`gpt-4o`, `gpt-5`) -> explicit low tier (`gpt-4o-mini`, `gpt-5-nano`).
/// - Version downgrades within the same model family: e.g. `gpt-6.2` -> `gpt-5.6`, `claude-opus-4-6` -> `claude-opus-4-5`.
/// - Overly broad catch-all wildcards (`.*`, `.+`).
pub fn check_mapping_downgrade_violation(
    source_global_model: &str,
    target_upstream_pattern: &str,
) -> Result<(), String> {
    let source = source_global_model.trim();
    let target = target_upstream_pattern.trim();
    if source.is_empty() || target.is_empty() {
        return Err(
            "source_global_model and target_upstream_pattern must not be empty".to_string(),
        );
    }

    let source_tier = classify_model_tier(source);
    let source_version = extract_model_version(source);
    let source_family = extract_model_family(source);

    let branches = split_top_level_alternations(target);
    for branch in branches {
        let branch_trimmed = branch.trim();
        if branch_trimmed.is_empty() {
            continue;
        }
        if is_overly_broad_wildcard(branch_trimmed) {
            return Err(format!(
                "downgrade guard blocked mapping `{source}` -> `{target}`: overly broad wildcard pattern `{branch_trimmed}` could silently route to lower-tier models"
            ));
        }

        let target_tier = classify_model_tier(branch_trimmed);
        let target_version = extract_model_version(branch_trimmed);
        let target_family = extract_model_family(branch_trimmed);

        // Rule 1: Explicit tier downgrade (High -> Medium/Low, Medium -> Low)
        if let (Some(src_t), Some(dst_t)) = (source_tier, target_tier) {
            if src_t > dst_t {
                return Err(format!(
                    "downgrade guard blocked mapping `{source}` (tier={}) -> `{target}` (tier={}): mapping a higher-tier global model to a lower-tier upstream model is forbidden",
                    src_t.as_str(),
                    dst_t.as_str()
                ));
            }
        }

        // Rule 2: Unmarked flagship -> explicit Low tier (e.g. `gpt-4o` -> `gpt-4o-mini`)
        if source_tier.is_none() && target_tier == Some(ModelTier::Low) {
            return Err(format!(
                "downgrade guard blocked mapping `{source}` (unmarked flagship) -> `{target}` (tier=low): downgrading a standard model to a low-tier mini/flash/lite/haiku/luna variant is forbidden"
            ));
        }

        // Rule 3: Major/minor version downgrade within same family (or unknown family)
        let same_or_compatible_family = match (&source_family, &target_family) {
            (Some(sf), Some(tf)) => sf == tf,
            _ => true,
        };
        if same_or_compatible_family {
            if let (Some(src_v), Some(dst_v)) = (source_version, target_version) {
                if src_v > dst_v {
                    return Err(format!(
                        "downgrade guard blocked mapping `{source}` (version={src_v}) -> `{target}` (version={dst_v}): mapping a newer global model version to an older upstream model version is forbidden"
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Build a family slot template with version segments replaced by `<ver>`, e.g.:
/// - `gpt-5.6-sol` -> `gpt-<ver>-sol`
/// - `anthropic/claude-opus-4-6` -> `claude-opus-<ver>`
/// - `zai-org/GLM-5.3-Flash` -> `glm-<ver>-flash`
pub fn build_family_slot(raw: &str) -> String {
    let cleaned = strip_trailing_date_snapshot(&normalize_model_name(raw));
    let segments: Vec<&str> = cleaned.split('-').filter(|s| !s.is_empty()).collect();
    let mut out: Vec<String> = Vec::with_capacity(segments.len());
    let mut replaced_version = false;

    let mut i = 0;
    while i < segments.len() {
        let seg = segments[i];
        if !replaced_version {
            let dot_candidate = seg.strip_prefix('v').unwrap_or(seg);
            let is_dotted_ver = dot_candidate.contains('.')
                && dot_candidate
                    .split('.')
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            if is_dotted_ver {
                if seg.starts_with('v') {
                    out.push("v<ver>".to_string());
                } else {
                    out.push("<ver>".to_string());
                }
                replaced_version = true;
                i += 1;
                continue;
            }
            if is_small_version_number(seg) {
                out.push("<ver>".to_string());
                replaced_version = true;
                i += 1;
                while i < segments.len() && is_small_version_number(segments[i]) {
                    i += 1;
                }
                continue;
            }
            // Embedded version like `o3`, `v3`, `qwen3`
            if let Some(slot_seg) = replace_embedded_version_slot(seg) {
                out.push(slot_seg);
                replaced_version = true;
                i += 1;
                continue;
            }
        }
        out.push(seg.to_string());
        i += 1;
    }

    out.join("-")
}

fn replace_embedded_version_slot(seg: &str) -> Option<String> {
    let bytes = seg.as_bytes();
    if bytes.len() == 2 && matches!(bytes[0], b'o' | b'r' | b'v') && bytes[1].is_ascii_digit() {
        return Some(format!("{}<ver>", bytes[0] as char));
    }
    if bytes.len() == 2 && bytes[0].is_ascii_digit() && bytes[1] == b'o' {
        return Some("<ver>o".to_string());
    }
    for &fam in KNOWN_FAMILIES {
        if let Some(rest) = seg.strip_prefix(fam) {
            if is_small_version_number(rest) {
                return Some(format!("{fam}<ver>"));
            }
        }
    }
    None
}

/// Detect suspected generation/replacement pairs between retired and newly discovered
/// upstream models (e.g. `gpt-5.6-sol` -> `gpt-6.2-sol`, `claude-opus-4-5` -> `claude-opus-4-6`).
/// Never suggests a downgrade as a replacement.
pub fn detect_model_replacements(
    retired_models: &[String],
    new_models: &[String],
) -> Vec<ReplacementCandidate> {
    if retired_models.is_empty() || new_models.is_empty() {
        return Vec::new();
    }

    struct ParsedModel<'a> {
        raw: &'a str,
        slot: String,
        family: Option<String>,
        tier: Option<ModelTier>,
        version: Option<ModelVersion>,
    }

    fn parse(raw: &str) -> ParsedModel<'_> {
        ParsedModel {
            raw,
            slot: build_family_slot(raw),
            family: extract_model_family(raw),
            tier: classify_model_tier(raw),
            version: extract_model_version(raw),
        }
    }

    let retired_parsed: Vec<ParsedModel<'_>> = retired_models.iter().map(|m| parse(m)).collect();
    let new_parsed: Vec<ParsedModel<'_>> = new_models.iter().map(|m| parse(m)).collect();

    let mut scored: Vec<(usize, usize, ReplacementCandidate)> = Vec::new();

    for (ri, old) in retired_parsed.iter().enumerate() {
        for (ni, new) in new_parsed.iter().enumerate() {
            if normalize_comparison_key(old.raw) == normalize_comparison_key(new.raw) {
                continue;
            }
            // Never pair a tier downgrade as a replacement
            if let (Some(old_t), Some(new_t)) = (old.tier, new.tier) {
                if new_t < old_t {
                    continue;
                }
            }
            if old.tier.is_none() && new.tier == Some(ModelTier::Low) {
                continue;
            }

            let is_upgrade = match (old.version, new.version) {
                (Some(ov), Some(nv)) => nv > ov,
                _ => false,
            };
            if !is_upgrade {
                continue;
            }

            let (confidence, level, reason) = if old.slot == new.slot && old.slot.contains("<ver>")
            {
                (
                    0.95,
                    "high",
                    format!(
                        "exact family slot match `{}` with version upgrade {} -> {}",
                        old.slot,
                        old.version.map(|v| v.to_string()).unwrap_or_default(),
                        new.version.map(|v| v.to_string()).unwrap_or_default()
                    ),
                )
            } else if old.family.is_some() && old.family == new.family && old.tier == new.tier {
                (
                    0.75,
                    "medium",
                    format!(
                        "same model family `{}` and tier ({}) with version upgrade {} -> {}",
                        old.family.as_deref().unwrap_or("unknown"),
                        old.tier.map(ModelTier::as_str).unwrap_or("standard"),
                        old.version.map(|v| v.to_string()).unwrap_or_default(),
                        new.version.map(|v| v.to_string()).unwrap_or_default()
                    ),
                )
            } else {
                continue;
            };

            scored.push((
                ri,
                ni,
                ReplacementCandidate {
                    retired_model: old.raw.to_string(),
                    replacement_model: new.raw.to_string(),
                    family_slot: old.slot.clone(),
                    confidence,
                    confidence_level: level.to_string(),
                    reason,
                    retired_version: old.version.map(|v| v.to_string()),
                    replacement_version: new.version.map(|v| v.to_string()),
                },
            ));
        }
    }

    // Prefer highest confidence, then deterministic ordering
    scored.sort_by(|a, b| {
        b.2.confidence
            .partial_cmp(&a.2.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.2.retired_model.cmp(&b.2.retired_model))
            .then_with(|| a.2.replacement_model.cmp(&b.2.replacement_model))
    });

    let mut used_retired = BTreeSet::new();
    let mut used_new = BTreeSet::new();
    let mut results = Vec::new();
    for (ri, ni, candidate) in scored {
        if used_retired.insert(ri) && used_new.insert(ni) {
            results.push(candidate);
        }
    }
    results
}

use serde_json::{Map, Value};

/// Canonical Antigravity thinking tiers. Gemini only accepts these four wire
/// values, so extended client spellings must be normalized before selection and
/// before the private envelope is finalized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AntigravityThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
}

impl AntigravityThinkingLevel {
    /// Decode the shared reasoning vocabulary plus Gemini's `extra-low`
    /// compatibility spelling without allocating. `none`, `minimal` and
    /// `extra-low` share the minimal tier; extended high spellings collapse to
    /// `high`.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        match value.len() {
            3 if value.eq_ignore_ascii_case("low") => Some(Self::Low),
            3 if value.eq_ignore_ascii_case("max") => Some(Self::High),
            4 if value.eq_ignore_ascii_case("none") => Some(Self::Minimal),
            4 if value.eq_ignore_ascii_case("high") => Some(Self::High),
            5 if value.eq_ignore_ascii_case("xhigh") => Some(Self::High),
            5 if value.eq_ignore_ascii_case("extra") => Some(Self::High),
            6 if value.eq_ignore_ascii_case("medium") => Some(Self::Medium),
            7 if value.eq_ignore_ascii_case("minimal") => Some(Self::Minimal),
            9 if value.eq_ignore_ascii_case("extra-low") => Some(Self::Minimal),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

const GEMINI_MODEL_PREFIX: &[u8] = b"gemini-";

/// Recognized terminal effort suffixes paired with their canonical tier.
/// Longer suffixes must precede any suffix that could also match their tail
/// (`-extra-low` before `-low`).
const THINKING_SUFFIXES: [(&str, AntigravityThinkingLevel); 9] = [
    ("-extra-low", AntigravityThinkingLevel::Minimal),
    ("-minimal", AntigravityThinkingLevel::Minimal),
    ("-none", AntigravityThinkingLevel::Minimal),
    ("-low", AntigravityThinkingLevel::Low),
    ("-medium", AntigravityThinkingLevel::Medium),
    ("-high", AntigravityThinkingLevel::High),
    ("-xhigh", AntigravityThinkingLevel::High),
    ("-max", AntigravityThinkingLevel::High),
    ("-extra", AntigravityThinkingLevel::High),
];

/// Read the client's requested thinking level from the requested model suffix
/// or format-native request body.
///
/// Precedence is:
/// 1. Explicit client model suffix (`-low`, `-medium`, `-high`, `-xhigh`, ...).
/// 2. Format-native body field (`thinkingLevel` > `thinkingBudget` for Gemini,
///    `reasoning_effort` for OpenAI Chat, `reasoning.effort` for Responses).
/// 3. `Medium` default for a bare Gemini or Claude model when the native thinking
///    field is absent.
///
/// An explicit malformed setting returns `None` rather than silently falling
/// back to `Medium`; in Gemini bodies an unrecognized `thinkingLevel` still
/// falls through to a valid numeric `thinkingBudget` when present.
pub fn antigravity_request_thinking_level(
    api_format: &str,
    body: &Value,
    requested_model: &str,
) -> Option<AntigravityThinkingLevel> {
    if let Some((_, level)) = antigravity_model_thinking_variant(requested_model) {
        return Some(level);
    }
    let default_level = default_bare_antigravity_thinking_level(requested_model);
    match aether_ai_formats::normalize_api_format_alias(api_format).as_str() {
        "gemini:generate_content" => {
            let payload = gemini_request_payload(body).as_object()?;
            gemini_payload_thinking_level(payload, default_level)
        }
        "claude:messages"
            if body
                .pointer("/thinking/type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("adaptive")) =>
        {
            if let Some(effort) =
                aether_ai_formats::formats::claude::messages::request::latest_system_effort(body)
            {
                return AntigravityThinkingLevel::parse(effort);
            }
            match body.pointer("/output_config/effort") {
                None | Some(Value::Null) => default_level,
                Some(effort) => effort.as_str().and_then(AntigravityThinkingLevel::parse),
            }
        }
        "openai:chat" => {
            let body = body.as_object()?;
            // OpenAI treats `reasoning_effort: null` as omitted (`formats/openai/reasoning.rs`).
            match body.get("reasoning_effort") {
                None | Some(Value::Null) => default_level,
                Some(effort) => effort.as_str().and_then(AntigravityThinkingLevel::parse),
            }
        }
        "openai:responses" | "openai:responses:compact" => {
            let body = body.as_object()?;
            // OpenAI treats `reasoning: null` and `reasoning.effort: null` as omitted.
            let reasoning = match body.get("reasoning") {
                None | Some(Value::Null) => return default_level,
                Some(reasoning) => reasoning.as_object()?,
            };
            match reasoning.get("effort") {
                None | Some(Value::Null) => default_level,
                Some(effort) => effort.as_str().and_then(AntigravityThinkingLevel::parse),
            }
        }
        _ => None,
    }
}

/// Split a client model into its borrowed family and a recognized terminal
/// thinking suffix. Gemini and Claude IDs participate; only complete suffix
/// words are removed, and unknown suffixes remain part of the model identity.
pub fn antigravity_model_thinking_variant(model: &str) -> Option<(&str, AntigravityThinkingLevel)> {
    let model = model.trim();
    if !antigravity_model_supports_thinking_variants(model) {
        return None;
    }
    for (suffix, level) in THINKING_SUFFIXES {
        let Some(candidate) = strip_terminal_suffix(model, suffix) else {
            continue;
        };
        let candidate = candidate.trim_end();
        if !antigravity_model_supports_thinking_variants(candidate) {
            return None;
        }
        return Some((candidate, level));
    }
    None
}

/// Gemini 3 sends a level selected by model suffix, body level, legacy budget,
/// or the bare-model default. On budget models, an existing budget wins and
/// the envelope never synthesizes a level, even for a model with a suffix.
pub(super) fn normalize_antigravity_gemini_thinking_level(
    request: &mut Map<String, Value>,
    model: &str,
) {
    let model = model.trim();
    if !has_gemini_model_prefix(model) {
        return;
    }

    let uses_level = aether_ai_formats::gemini_model_uses_thinking_level(model);
    let level = if uses_level {
        antigravity_model_thinking_variant(model)
            .map(|(_, level)| level)
            .or_else(|| {
                gemini_payload_thinking_level(
                    request,
                    default_bare_antigravity_thinking_level(model),
                )
            })
    } else {
        None
    };

    // Clean both spellings, including in an already-enveloped request. Keep
    // a lone malformed setting for upstream validation rather than defaulting it.
    for generation_key in ["generationConfig", "generation_config"] {
        let Some(generation) = request
            .get_mut(generation_key)
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for thinking_key in ["thinkingConfig", "thinking_config"] {
            let Some(config) = generation
                .get_mut(thinking_key)
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            if uses_level {
                if level.is_some()
                    || config.contains_key("thinkingLevel")
                    || config.contains_key("thinking_level")
                {
                    config.remove("thinkingBudget");
                    config.remove("thinking_budget");
                }
            } else if config.contains_key("thinkingBudget")
                || config.contains_key("thinking_budget")
            {
                config.remove("thinkingLevel");
                config.remove("thinking_level");
            }
        }
    }
    let Some(level) = level else { return };
    // Mutate existing camelCase or snake_case containers in place with the same
    // camel-first priority as the reader so same-format/pre-enveloped snake_case
    // payloads never acquire duplicate sibling config objects.
    let generation_key =
        if !request.contains_key("generationConfig") && request.contains_key("generation_config") {
            "generation_config"
        } else {
            "generationConfig"
        };
    let Some(generation_config) = request
        .entry(generation_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        return;
    };
    let thinking_key = if generation_config.contains_key("thinkingConfig") {
        "thinkingConfig"
    } else if generation_config.contains_key("thinking_config")
        || generation_key == "generation_config"
    {
        "thinking_config"
    } else {
        "thinkingConfig"
    };
    let Some(thinking_config) = generation_config
        .entry(thinking_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        return;
    };
    let level_key = if thinking_config.contains_key("thinkingLevel") {
        thinking_config.remove("thinking_level");
        "thinkingLevel"
    } else if thinking_config.contains_key("thinking_level") || thinking_key == "thinking_config" {
        "thinking_level"
    } else {
        "thinkingLevel"
    };
    thinking_config.insert(
        level_key.to_string(),
        Value::String(level.as_str().to_string()),
    );
}

fn gemini_payload_thinking_level(
    payload: &Map<String, Value>,
    default_level: Option<AntigravityThinkingLevel>,
) -> Option<AntigravityThinkingLevel> {
    let Some(generation_config) = payload
        .get("generationConfig")
        .or_else(|| payload.get("generation_config"))
    else {
        return default_level;
    };
    let generation_config = generation_config.as_object()?;
    let Some(thinking_config) = generation_config
        .get("thinkingConfig")
        .or_else(|| generation_config.get("thinking_config"))
    else {
        return default_level;
    };
    let thinking_config = thinking_config.as_object()?;
    let raw_level = thinking_config
        .get("thinkingLevel")
        .or_else(|| thinking_config.get("thinking_level"));
    if let Some(level) = raw_level
        .and_then(Value::as_str)
        .and_then(AntigravityThinkingLevel::parse)
    {
        return Some(level);
    }
    let raw_budget = thinking_config
        .get("thinkingBudget")
        .or_else(|| thinking_config.get("thinking_budget"));
    if let Some(level) = raw_budget.and_then(parse_gemini_thinking_budget) {
        return Some(level);
    }
    // Absent level/budget (including `thinkingConfig` with only `includeThoughts`)
    // inherits `default_level`, whereas an explicit malformed level or budget
    // must fail closed to `None` instead of silently selecting `Medium`.
    if raw_level.is_some() || raw_budget.is_some() {
        return None;
    }
    default_level
}

fn parse_gemini_thinking_budget(raw: &Value) -> Option<AntigravityThinkingLevel> {
    let budget = raw.as_i64()?;
    if budget == -1 {
        return Some(AntigravityThinkingLevel::Medium);
    }
    let budget = u64::try_from(budget).ok()?;
    let effort =
        aether_ai_formats::formats::openai::shared::map_thinking_budget_to_openai_reasoning_effort(
            budget,
        );
    AntigravityThinkingLevel::parse(effort)
}

fn default_bare_antigravity_thinking_level(model: &str) -> Option<AntigravityThinkingLevel> {
    antigravity_model_supports_thinking_variants(model).then_some(AntigravityThinkingLevel::Medium)
}

fn gemini_request_payload(body: &Value) -> &Value {
    if let Some(inner) = body.get("request") {
        if inner
            .as_object()
            .is_some_and(|request| request.contains_key("contents"))
        {
            return inner;
        }
    }
    body
}

/// 档位选择与行级清单延迟校验必须使用同一模型族范围；实际变体仍只取账号发现目录。
/// 此处包含 Claude，但 Gemini envelope 的 thinkingLevel 写入仍仅适用于 Gemini。
pub fn antigravity_model_supports_thinking_variants(model: &str) -> bool {
    let model = model.trim();
    ["gemini-", "claude-"].iter().any(|prefix| {
        model.len() > prefix.len()
            && !model.ends_with('-')
            && model
                .get(..prefix.len())
                .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
    })
}

fn has_gemini_model_prefix(value: &str) -> bool {
    value
        .as_bytes()
        .get(..GEMINI_MODEL_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(GEMINI_MODEL_PREFIX))
}

fn strip_terminal_suffix<'a>(model: &'a str, suffix: &str) -> Option<&'a str> {
    let start = model.len().checked_sub(suffix.len())?;
    if !model.is_char_boundary(start) || !model[start..].eq_ignore_ascii_case(suffix) {
        return None;
    }
    Some(&model[..start])
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{
        antigravity_model_thinking_variant, antigravity_request_thinking_level,
        AntigravityThinkingLevel,
    };
    use crate::antigravity::request::{
        build_antigravity_safe_v1internal_request, AntigravityEnvelopeRequestType,
        AntigravityRequestEnvelopeSupport,
    };
    use crate::antigravity::AntigravityRequestAuth;

    fn sample_auth() -> AntigravityRequestAuth {
        AntigravityRequestAuth {
            project_id: "project-ant-123".to_string(),
            client_version: None,
            session_id: None,
            hub_identity: None,
        }
    }

    fn envelope(auth: &AntigravityRequestAuth, model: &str, body: &Value) -> Value {
        match build_antigravity_safe_v1internal_request(
            auth,
            "thinking-test",
            model,
            body,
            AntigravityEnvelopeRequestType::Agent,
        ) {
            AntigravityRequestEnvelopeSupport::Supported(envelope) => envelope,
            AntigravityRequestEnvelopeSupport::Unsupported(reason) => {
                panic!("expected supported envelope: {reason:?}")
            }
        }
    }

    #[test]
    fn thinking_level_parse_normalizes_extended_client_vocabulary() {
        for (raw, expected) in [
            ("high", AntigravityThinkingLevel::High),
            ("HIGH", AntigravityThinkingLevel::High),
            (" xhigh ", AntigravityThinkingLevel::High),
            ("max", AntigravityThinkingLevel::High),
            ("extra", AntigravityThinkingLevel::High),
            ("low", AntigravityThinkingLevel::Low),
            ("\tLow\n", AntigravityThinkingLevel::Low),
            ("medium", AntigravityThinkingLevel::Medium),
            ("none", AntigravityThinkingLevel::Minimal),
            ("minimal", AntigravityThinkingLevel::Minimal),
            (" extra-low ", AntigravityThinkingLevel::Minimal),
        ] {
            assert_eq!(
                AntigravityThinkingLevel::parse(raw),
                Some(expected),
                "{raw:?}"
            );
        }
        for raw in ["", "ultra", "lowest", "extra-lowish"] {
            assert_eq!(AntigravityThinkingLevel::parse(raw), None, "{raw:?}");
        }
        assert_eq!(AntigravityThinkingLevel::High.as_str(), "high");
        assert_eq!(AntigravityThinkingLevel::Minimal.as_str(), "minimal");
    }

    #[test]
    fn claude_thinking_selection_uses_native_effort_and_medium_default() {
        for (body, expected) in [
            (
                json!({"thinking":{"type":"adaptive"}}),
                AntigravityThinkingLevel::Medium,
            ),
            (
                json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}}),
                AntigravityThinkingLevel::High,
            ),
        ] {
            assert_eq!(
                antigravity_request_thinking_level("claude:messages", &body, "claude-sonnet-4-6"),
                Some(expected)
            );
        }
        let body = json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"low"},"messages":[
            {"role":"system","output_config":{"effort":"medium"}},
            {"role":"system","output_config":{"effort":"high"}},
            {"role":"user","content":"hello","output_config":{"effort":"low"}}
        ]});
        for (model, expected) in [
            ("claude-sonnet-4-6", AntigravityThinkingLevel::High),
            ("claude-sonnet-4-6-low", AntigravityThinkingLevel::Low),
        ] {
            assert_eq!(
                antigravity_request_thinking_level("claude:messages", &body, model),
                Some(expected)
            );
        }
        for model in ["claude-opus-5-5", "claude-sonnet-5-5"] {
            for format in ["gemini:generate_content", "openai:chat", "openai:responses"] {
                assert_eq!(
                    antigravity_request_thinking_level(format, &json!({}), model),
                    Some(AntigravityThinkingLevel::Medium)
                );
            }
            for (body, expected) in [
                (
                    json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":-1}}}),
                    Some(AntigravityThinkingLevel::Medium),
                ),
                (
                    json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"max"}}}),
                    Some(AntigravityThinkingLevel::High),
                ),
                (
                    json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"xhigh"}}}),
                    Some(AntigravityThinkingLevel::High),
                ),
                (
                    json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":-2}}}),
                    None,
                ),
            ] {
                assert_eq!(
                    antigravity_request_thinking_level("gemini:generate_content", &body, model),
                    expected
                );
            }
        }
        assert_eq!(
            antigravity_request_thinking_level(
                "openai:chat",
                &json!({"reasoning_effort":"high"}),
                "claude-opus-5-5-low"
            ),
            Some(AntigravityThinkingLevel::Low)
        );
    }

    #[test]
    fn model_suffix_parser_keeps_borrowed_family_and_only_strips_known_words() {
        for (model, base, level) in [
            (
                "gemini-3.8-flash-high",
                "gemini-3.8-flash",
                AntigravityThinkingLevel::High,
            ),
            (
                "Gemini-3-Flash-XHigh",
                "Gemini-3-Flash",
                AntigravityThinkingLevel::High,
            ),
            (
                " gemini-3-flash-max ",
                "gemini-3-flash",
                AntigravityThinkingLevel::High,
            ),
            (
                "gemini-3-flash-extra",
                "gemini-3-flash",
                AntigravityThinkingLevel::High,
            ),
            (
                "gemini-3-flash-low",
                "gemini-3-flash",
                AntigravityThinkingLevel::Low,
            ),
            (
                "gemini-3-flash-medium",
                "gemini-3-flash",
                AntigravityThinkingLevel::Medium,
            ),
            (
                "gemini-3-flash-none",
                "gemini-3-flash",
                AntigravityThinkingLevel::Minimal,
            ),
            (
                "gemini-3-flash-minimal",
                "gemini-3-flash",
                AntigravityThinkingLevel::Minimal,
            ),
            (
                "gemini-3-flash-EXTRA-LOW",
                "gemini-3-flash",
                AntigravityThinkingLevel::Minimal,
            ),
            (
                "Claude-Opus-5-5-XHigh",
                "Claude-Opus-5-5",
                AntigravityThinkingLevel::High,
            ),
            (
                "claude-sonnet-5-5-low",
                "claude-sonnet-5-5",
                AntigravityThinkingLevel::Low,
            ),
        ] {
            assert_eq!(
                antigravity_model_thinking_variant(model),
                Some((base, level)),
                "{model:?}"
            );
        }

        // `-extra-low` is stripped as one suffix, not as `-low` on `-extra`.
        assert_eq!(
            antigravity_model_thinking_variant("gemini-3-flash-extra-low"),
            Some(("gemini-3-flash", AntigravityThinkingLevel::Minimal))
        );

        for model in [
            "gemini-3-flash",
            "gemini-3-flash-thinking",
            "gemini-3-flash-extra-lowest",
            "gemini-low",
            "gemini--high",
            "claude-opus-4-6-thinking",
            "claude-low",
            "claude--high",
            "gpt-5.2-high",
            "",
        ] {
            assert_eq!(antigravity_model_thinking_variant(model), None, "{model:?}");
        }
    }

    #[test]
    fn request_reader_enforces_suffix_native_field_and_bare_gemini_medium_precedence() {
        // Explicit client suffix outranks conflicting or malformed body fields.
        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"low","thinkingBudget":0}}}),
                "gemini-3.8-flash-high",
            ),
            Some(AntigravityThinkingLevel::High)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "openai:chat",
                &json!({"reasoning_effort":"ultra"}),
                "gemini-3.8-flash-low",
            ),
            Some(AntigravityThinkingLevel::Low)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "openai:responses",
                &json!({"reasoning":{"effort":"high"}}),
                "gemini-3.8-flash-extra-low",
            ),
            Some(AntigravityThinkingLevel::Minimal)
        );

        // Explicit native fields override the bare-Gemini medium default.
        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}}}),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::High)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({"request":{"contents":[],"generationConfig":{"thinkingConfig":{"thinkingLevel":"low"}}}}),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::Low)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "openai:chat",
                &json!({"reasoning_effort":"max","generationConfig":{"thinkingConfig":{"thinkingLevel":"low"}}}),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::High)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "openai:responses",
                &json!({"reasoning":{"effort":"minimal"},"reasoning_effort":"high"}),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::Minimal)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "openai:responses:compact",
                &json!({"reasoning":{"effort":" extra "}}),
                "gpt-5.2",
            ),
            Some(AntigravityThinkingLevel::High)
        );

        // Bare Gemini defaults to medium when the format-native thinking field is absent,
        // including `thinkingConfig` with only `includeThoughts`, pre-enveloped requests,
        // and bodies carrying only foreign-format fields.
        for body in [
            json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}),
            json!({"generationConfig":{"maxOutputTokens":256}}),
            json!({"generationConfig":{"thinkingConfig":{"includeThoughts":true}}}),
            json!({"request":{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}}),
            json!({"reasoning_effort":"high","reasoning":{"effort":"low"}}),
        ] {
            assert_eq!(
                antigravity_request_thinking_level(
                    "gemini:generate_content",
                    &body,
                    " Gemini-3.8-Flash ",
                ),
                Some(AntigravityThinkingLevel::Medium),
                "gemini body={body}"
            );
            assert_eq!(
                antigravity_request_thinking_level("gemini:generate_content", &body, "gpt-5.2",),
                None,
                "non-thinking-family body={body}"
            );
        }

        for body in [
            json!({"messages":[{"role":"user","content":"hello"}],"generationConfig":{"thinkingConfig":{"thinkingLevel":"low"}}}),
            json!({"messages":[{"role":"user","content":"hello"}],"reasoning_effort":null}),
        ] {
            assert_eq!(
                antigravity_request_thinking_level("openai:chat", &body, "gemini-3.8-flash"),
                Some(AntigravityThinkingLevel::Medium),
                "chat body={body}"
            );
            assert_eq!(
                antigravity_request_thinking_level("openai:chat", &body, "gpt-5.2"),
                None,
                "chat non-gemini body={body}"
            );
        }
        for format in ["openai:responses", "openai:responses:compact"] {
            for body in [
                json!({"input":"hello"}),
                json!({"input":"hello","reasoning":null}),
                json!({"input":"hello","reasoning":{"summary":"auto"}}),
                json!({"input":"hello","reasoning":{"effort":null,"summary":"auto"}}),
            ] {
                assert_eq!(
                    antigravity_request_thinking_level(format, &body, "gemini-3.8-flash"),
                    Some(AntigravityThinkingLevel::Medium),
                    "{format} body={body}"
                );
                assert_eq!(
                    antigravity_request_thinking_level(format, &body, "gpt-5.2"),
                    None,
                    "{format} non-gemini body={body}"
                );
            }
        }

        // Unrelated formats and explicit malformed settings never acquire the medium default.
        assert_eq!(
            antigravity_request_thinking_level(
                "claude:messages",
                &json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"high"}}}),
                "gemini-3.8-flash",
            ),
            None
        );
        for body in [
            json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"ultra"}}}),
            json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":-2}}}),
            json!({"generationConfig":{"thinkingConfig":{"thinkingBudget":"medium"}}}),
            json!({"generationConfig":"invalid"}),
            json!({"generationConfig":{"thinkingConfig":"invalid"}}),
        ] {
            assert_eq!(
                antigravity_request_thinking_level(
                    "gemini:generate_content",
                    &body,
                    "gemini-3.8-flash",
                ),
                None,
                "malformed gemini body={body}"
            );
        }
        for body in [
            json!({"reasoning_effort":"ultra"}),
            json!({"reasoning_effort":123}),
        ] {
            assert_eq!(
                antigravity_request_thinking_level("openai:chat", &body, "gemini-3.8-flash"),
                None,
                "malformed chat body={body}"
            );
        }
        for body in [
            json!({"reasoning":{"effort":"ultra"}}),
            json!({"reasoning":{"effort":123}}),
            json!({"reasoning":"invalid"}),
        ] {
            assert_eq!(
                antigravity_request_thinking_level("openai:responses", &body, "gemini-3.8-flash"),
                None,
                "malformed responses body={body}"
            );
        }
    }

    #[test]
    fn gemini_request_reader_maps_legacy_thinking_budgets_to_levels() {
        for (budget, expected) in [
            (0, AntigravityThinkingLevel::Low),
            (1280, AntigravityThinkingLevel::Low),
            (2048, AntigravityThinkingLevel::Medium),
            (16384, AntigravityThinkingLevel::High),
            (-1, AntigravityThinkingLevel::Medium),
        ] {
            assert_eq!(
                antigravity_request_thinking_level(
                    "gemini:generate_content",
                    &json!({
                        "generationConfig": {
                            "thinkingConfig": { "thinkingBudget": budget }
                        }
                    }),
                    "gemini-3.8-flash",
                ),
                Some(expected),
                "budget={budget}"
            );
        }

        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({
                    "generation_config": {
                        "thinking_config": { "thinking_budget": 16384 }
                    }
                }),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::High)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({
                    "generationConfig": {
                        "thinkingConfig": {
                            "thinkingLevel": "low",
                            "thinkingBudget": 16384
                        }
                    }
                }),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::Low)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({
                    "generationConfig": {
                        "thinkingConfig": {
                            "thinkingLevel": "ultra",
                            "thinkingBudget": 16384
                        }
                    }
                }),
                "gemini-3.8-flash",
            ),
            Some(AntigravityThinkingLevel::High)
        );
        assert_eq!(
            antigravity_request_thinking_level(
                "gemini:generate_content",
                &json!({
                    "generationConfig": {
                        "thinkingConfig": { "thinkingBudget": -2 }
                    }
                }),
                "gemini-3.8-flash",
            ),
            None
        );
    }

    #[test]
    fn final_model_suffix_wins_over_conflicting_body_level_in_both_envelope_paths() {
        let body = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {
                "maxOutputTokens": 64000,
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingBudget": 4096,
                    "thinkingLevel": "low"
                }
            },
            "labels": {"trajectory_id": "trajectory-123"}
        });
        let wrapped = json!({"request": body});
        for (input, model, expected) in [
            (&body, "gemini-3.8-flash-high", "high"),
            (&body, "gemini-3.8-flash-xhigh", "high"),
            (&body, "gemini-3.8-flash-max", "high"),
            (&body, "gemini-3.8-flash-extra-low", "minimal"),
            (&wrapped, "gemini-3.8-flash-high", "high"),
            (&wrapped, "gemini-3.8-flash-max", "high"),
        ] {
            let original = (*input).clone();
            let output = envelope(&sample_auth(), model, input);
            let generation = &output["request"]["generationConfig"];
            assert_eq!(
                generation["thinkingConfig"]["thinkingLevel"], expected,
                "{model}"
            );
            assert_eq!(generation["maxOutputTokens"], 64000, "{model}");
            assert!(generation["thinkingConfig"].get("thinkingBudget").is_none());
            assert_eq!(
                generation["thinkingConfig"]["includeThoughts"], true,
                "{model}"
            );
            assert_eq!(
                output["request"]["labels"]["trajectory_id"],
                "trajectory-123"
            );
            assert_eq!(output["model"], model);
            assert_eq!(*input, original, "input must not be mutated");
        }
    }

    #[test]
    fn base_only_gemini_envelope_normalizes_gemini3_defaults_and_preserves_gemini25_wire_contract()
    {
        for (raw, expected) in [
            ("xhigh", "high"),
            ("max", "high"),
            ("extra", "high"),
            ("HIGH", "high"),
            ("none", "minimal"),
            ("extra-low", "minimal"),
            ("medium", "medium"),
            ("low", "low"),
        ] {
            let body = json!({
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
                "generationConfig": {"thinkingConfig": {"thinkingLevel": raw, "thinkingBudget": 2048}}
            });
            let output = envelope(&sample_auth(), "gemini-3.8-flash", &body);
            assert_eq!(
                output["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], expected,
                "{raw}"
            );
            assert!(output["request"]["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none());
        }

        // Base-only Gemini 3 wire models receive `thinkingLevel: "medium"` when
        // level/budget are absent (missing generationConfig, missing thinkingConfig,
        // includeThoughts-only, or pre-enveloped private request) without synthesizing
        // a numeric `thinkingBudget`.
        for body in [
            json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]}),
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
                "generationConfig": {"maxOutputTokens": 128}
            }),
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
                "generationConfig": {"maxOutputTokens": 128, "thinkingConfig": {"includeThoughts": true}}
            }),
            json!({
                "request": {
                    "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
                    "generationConfig": {"maxOutputTokens": 128}
                }
            }),
        ] {
            let output = envelope(&sample_auth(), "gemini-3.8-flash", &body);
            let thinking_config = &output["request"]["generationConfig"]["thinkingConfig"];
            assert_eq!(thinking_config["thinkingLevel"], "medium", "body={body}");
            assert!(
                thinking_config.get("thinkingBudget").is_none(),
                "must not synthesize thinkingBudget: {body}"
            );
        }

        // Base-only Gemini 3 models translate a legacy numeric budget into a level.
        let budgeted_gemini3 = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingBudget": 16384, "includeThoughts": true}}
        });
        let output = envelope(&sample_auth(), "gemini-3.8-flash", &budgeted_gemini3);
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );
        assert!(output["request"]["generationConfig"]["thinkingConfig"]
            .get("thinkingBudget")
            .is_none());
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );

        // Explicit malformed settings on base-only Gemini 3 are left untouched rather
        // than overwritten with `medium`.
        let unrecognized = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingLevel": "ultra"}}
        });
        let output = envelope(&sample_auth(), "gemini-3.8-flash", &unrecognized);
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "ultra"
        );

        let invalid_budget = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingBudget": -2}}
        });
        let output = envelope(&sample_auth(), "gemini-3.8-flash", &invalid_budget);
        assert!(output["request"]["generationConfig"]["thinkingConfig"]
            .get("thinkingLevel")
            .is_none());
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            -2
        );

        // Legacy Gemini 2.5 budget-only wire models remain untouched both with and
        // without numeric `thinkingBudget`.
        let gemini25_budget = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingBudget": 2048, "includeThoughts": true}}
        });
        let output = envelope(&sample_auth(), "gemini-2.5-flash", &gemini25_budget);
        assert!(output["request"]["generationConfig"]["thinkingConfig"]
            .get("thinkingLevel")
            .is_none());
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            2048
        );

        let gemini25_missing = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"maxOutputTokens": 128}
        });
        let output = envelope(&sample_auth(), "gemini-2.5-flash", &gemini25_missing);
        assert!(output["request"]["generationConfig"]
            .get("thinkingConfig")
            .is_none());
        assert_eq!(
            output["request"]["generationConfig"]["maxOutputTokens"],
            128
        );

        // Snake_case fresh and pre-enveloped wire payloads update their existing
        // container in place without creating duplicate camelCase sibling objects.
        let snake_missing = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generation_config": {
                "max_output_tokens": 128,
                "thinking_config": {"include_thoughts": true}
            }
        });
        for input in [&snake_missing, &json!({"request": snake_missing.clone()})] {
            let output = envelope(&sample_auth(), "gemini-3.8-flash", input);
            let req = &output["request"];
            assert!(req.get("generationConfig").is_none(), "input={input}");
            let gen_cfg = &req["generation_config"];
            assert!(gen_cfg.get("thinkingConfig").is_none(), "input={input}");
            assert_eq!(gen_cfg["max_output_tokens"], 128);
            let think_cfg = &gen_cfg["thinking_config"];
            assert_eq!(think_cfg["thinking_level"], "medium", "input={input}");
            assert_eq!(think_cfg["include_thoughts"], true, "input={input}");
            assert!(think_cfg.get("thinkingLevel").is_none(), "input={input}");
            assert!(think_cfg.get("thinking_budget").is_none(), "input={input}");
        }

        for (raw, expected) in [("LOW", "low"), ("xhigh", "high")] {
            let snake_explicit = json!({
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
                "generation_config": {
                    "thinking_config": {
                        "thinking_level": raw,
                        "thinking_budget": 4096,
                        "include_thoughts": true
                    }
                }
            });
            for input in [&snake_explicit, &json!({"request": snake_explicit.clone()})] {
                let output = envelope(&sample_auth(), "gemini-3.8-flash", input);
                let req = &output["request"];
                assert!(req.get("generationConfig").is_none(), "raw={raw}");
                let think_cfg = &req["generation_config"]["thinking_config"];
                assert_eq!(think_cfg["thinking_level"], expected, "raw={raw}");
                assert!(think_cfg.get("thinking_budget").is_none(), "raw={raw}");
                assert_eq!(think_cfg["include_thoughts"], true, "raw={raw}");
                assert!(think_cfg.get("thinkingLevel").is_none(), "raw={raw}");
            }
        }

        let snake_budget_only = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generation_config": {
                "thinking_config": {
                    "thinking_budget": 16384,
                    "include_thoughts": true
                }
            }
        });
        for input in [
            &snake_budget_only,
            &json!({"request": snake_budget_only.clone()}),
        ] {
            let output = envelope(&sample_auth(), "gemini-3.8-flash", input);
            let req = &output["request"];
            assert!(req.get("generationConfig").is_none());
            let think_cfg = &req["generation_config"]["thinking_config"];
            assert_eq!(think_cfg["thinking_level"], "high");
            assert!(think_cfg.get("thinking_budget").is_none());
            assert_eq!(think_cfg["include_thoughts"], true);
            assert!(think_cfg.get("thinkingLevel").is_none());
        }
    }

    #[test]
    fn suffixed_budget_model_keeps_budget_without_acquiring_a_level() {
        let auth = sample_auth();
        for config in [
            json!({"thinking_budget": -1, "include_thoughts": true}),
            json!({"thinking_budget": -1, "include_thoughts": true, "thinkingLevel": "high"}),
        ] {
            let input = json!({"request": {
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
                "generation_config": {"thinking_config": config}
            }});
            let output = envelope(&auth, "gemini-2.5-flash-high", &input);
            assert_eq!(
                output["request"]["generation_config"]["thinking_config"],
                json!({"thinking_budget": -1, "include_thoughts": true})
            );
        }
    }

    #[test]
    fn level_model_removes_both_budget_aliases_for_mixed_case_config() {
        let input = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"thinking_config": {
                "thinkingLevel": "xhigh", "thinking_level": "low",
                "thinkingBudget": 2048, "thinking_budget": 0, "include_thoughts": false
            }}
        });
        let output = envelope(&sample_auth(), "gemini-3.8-flash", &input);
        assert_eq!(
            output["request"]["generationConfig"]["thinking_config"],
            json!({"thinkingLevel": "high", "include_thoughts": false})
        );
    }

    #[test]
    fn explicit_suffix_adds_level_without_touching_claude_data() {
        let body = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"maxOutputTokens": 256}
        });
        let output = envelope(&sample_auth(), "gemini-3.8-flash-low", &body);
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "low"
        );
        assert_eq!(
            output["request"]["generationConfig"]["maxOutputTokens"],
            256
        );

        let claude = json!({
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingLevel": "low", "thinkingBudget": 1024}}
        });
        let output = envelope(&sample_auth(), "claude-opus-4-6-high", &claude);
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "low"
        );
        assert_eq!(
            output["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            1024
        );
    }
}

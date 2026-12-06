use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::formats::id::FormatId;
use crate::formats::openai::chat::response::openai_chat_reasoning_texts;
use crate::formats::openai::namespace::NamespaceToolAliases;
use crate::formats::openai::responses::{
    claude_reasoning_carrier_is_malformed, decode_claude_reasoning_carrier,
    decode_gemini_tool_signature_carrier, encode_claude_reasoning_signature_carrier,
    encode_claude_redacted_thinking_carrier, encode_gemini_tool_signature_carrier_with_direction,
    openai_responses_message_item_id, openai_responses_reasoning_text_parts,
    openai_responses_synthetic_reasoning_item_id,
    response::{
        ensure_modern_openai_responses_response_fields, openai_responses_current_timestamp,
    },
    ClaudeReasoningCarrier, GeminiToolSignatureCarrierDirection,
};
use crate::formats::openai::tool_lowering::{
    custom_tool_input_from_arguments, tool_search_call_arguments, ResponsesToolRestore,
};
use crate::formats::shared::citations::canonical_citations_to_openai_annotations;
use crate::formats::shared::response::build_generated_tool_call_id;
use crate::formats::shared::sse::{encode_done_sse, encode_json_sse};
use crate::formats::shared::stream_core::common::*;
use crate::formats::shared::AiSurfaceFinalizeError;

fn agent_bridge_stream_enabled(report_context: &Value) -> bool {
    report_context
        .get(crate::formats::agent_bridge::AGENT_BRIDGE_REPORT_CONTEXT_FIELD)
        .and_then(Value::as_object)
        .is_some_and(|bridge| {
            bridge.get("enabled").and_then(Value::as_bool) == Some(true)
                || bridge
                    .get("response_handle")
                    .and_then(Value::as_str)
                    .is_some_and(|value| {
                        value.starts_with(crate::formats::agent_bridge::AGENT_BRIDGE_HANDLE_PREFIX)
                    })
        })
}

fn validate_agent_bridge_stream_function_call(
    item: &Map<String, Value>,
) -> Result<(), AiSurfaceFinalizeError> {
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return Ok(());
    }
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            AiSurfaceFinalizeError::new("Agent Bridge function call has empty arguments")
        })?;
    let parsed = serde_json::from_str::<Value>(arguments).map_err(|_| {
        AiSurfaceFinalizeError::new("Agent Bridge function call arguments are not valid JSON")
    })?;
    if !parsed.is_object() {
        return Err(AiSurfaceFinalizeError::new(
            "Agent Bridge function call arguments must be a JSON object",
        ));
    }
    Ok(())
}

fn format_is_claude_messages(value: &str) -> bool {
    crate::formats::id::api_format_alias_matches(value, "claude:messages")
}

/// Claude signed/redacted thinking 只对能表达其语义的客户端格式可回放。
/// Gemini 的 `thoughtSignature` 是 provider 自有签名，不能被 Aether Claude
/// carrier 复用；未知客户端格式保持既有宽松行为。
fn claude_thinking_target_supported(report_context: &Value) -> bool {
    report_context
        .get("client_api_format")
        .and_then(Value::as_str)
        .map(aether_ai_formats::normalize_api_format_alias)
        .is_none_or(|client_api_format| {
            matches!(
                client_api_format.as_str(),
                "openai:chat" | "openai:responses" | "openai:responses:compact" | "claude:messages"
            )
        })
}

fn normalize_openai_service_tier(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .map(str::to_ascii_lowercase)
}

#[derive(Default)]
struct OpenAIChatProviderToolState {
    id: Option<String>,
    name: Option<String>,
    pending_arguments: String,
    started_emitted: bool,
}

#[derive(Default)]
pub struct OpenAIChatProviderState {
    pub(crate) observed_end: bool,
    terminal_only: bool,
    response_id: Option<String>,
    model: Option<String>,
    actual_service_tier: Option<String>,
    started: bool,
    finished: bool,
    pending_finish_reason: Option<String>,
    last_reasoning_index: Option<usize>,
    tool_calls: BTreeMap<(u64, usize), OpenAIChatProviderToolState>,
    /// 失败前已观察到的 usage（来自已解析 chunk），避免矩阵再次解码 SSE。
    known_usage: Option<CanonicalUsage>,
}

#[derive(Default)]
struct OpenAIResponsesProviderToolState {
    call_id: String,
    name: String,
    arguments: String,
    emitted_arguments_len: usize,
    started_emitted: bool,
}

#[derive(Default)]
struct OpenAIResponsesProviderToolResultState {
    content: String,
    emitted: bool,
}

#[derive(Default)]
pub struct OpenAIResponsesProviderState {
    terminal_only: bool,
    response_id: Option<String>,
    model: Option<String>,
    actual_service_tier: Option<String>,
    started: bool,
    finished: bool,
    text_parts: BTreeMap<String, String>,
    reasoning: String,
    /// 已发射的 reasoning 文本，按 (item/output 身份, part 索引) 分桶，
    /// 保证 done 快照按 item 补齐且只发射一次。
    reasoning_parts: BTreeMap<(String, usize), String>,
    tool_calls: BTreeMap<usize, OpenAIResponsesProviderToolState>,
    tool_results: BTreeMap<usize, OpenAIResponsesProviderToolResultState>,
    tool_index_by_key: BTreeMap<String, usize>,
    /// 失败前已观察到的 usage（来自已解析 response 对象）。
    known_usage: Option<CanonicalUsage>,
    image_item_keys: BTreeSet<String>,
    opaque_completed_item_keys: BTreeSet<OpenAIResponsesOutputItemKey>,
    /// 已发射过的完整 reasoning item；output_item.done 与 completed 快照只发射一次。
    completed_reasoning_item_keys: BTreeSet<OpenAIResponsesOutputItemKey>,
    /// reasoning item 级文本增量，用于快照补齐时避免重复或截断。
    reasoning_text_by_item: BTreeMap<String, String>,
    seen_tool_signature_carriers: BTreeSet<String>,
    pending_tool_signatures: VecDeque<String>,
    last_tool_index: Option<usize>,
    agent_bridge_function_order: Vec<usize>,
    agent_bridge_completed_functions: BTreeMap<usize, Map<String, Value>>,
    agent_bridge_emitted_functions: BTreeSet<usize>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum OpenAIResponsesOutputItemKey {
    Full(String),
    Digest([u8; 32]),
}

impl OpenAIChatProviderState {
    pub(crate) fn terminal_observation() -> Self {
        Self {
            terminal_only: true,
            ..Self::default()
        }
    }

    pub(crate) fn actual_service_tier(&self) -> Option<&str> {
        self.actual_service_tier.as_deref()
    }

    pub(crate) fn response_model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// 已解析 chunk 中观察到的 usage；失败终态由矩阵读取，无需再次解码。
    pub(crate) fn known_usage(&self) -> Option<CanonicalUsage> {
        self.known_usage.clone()
    }

    fn finish_usage(value: Option<&Value>) -> Option<CanonicalUsage> {
        let usage_object = value?.as_object()?;
        let has_token_fields = [
            "input_tokens",
            "prompt_tokens",
            "output_tokens",
            "completion_tokens",
            "total_tokens",
        ]
        .iter()
        .any(|key| usage_object.contains_key(*key));
        if !has_token_fields {
            return None;
        }
        canonical_usage_from_openai_usage(value)
    }

    fn identity(&self, report_context: &Value) -> (String, String) {
        resolve_identity(
            self.response_id.as_deref(),
            self.model.as_deref(),
            report_context,
            "chatcmpl-local-stream",
        )
    }

    fn ensure_started(&mut self, report_context: &Value, out: &mut Vec<CanonicalStreamFrame>) {
        if self.started {
            return;
        }
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::Start,
        });
        self.started = true;
    }

    fn unknown_frame(&self, report_context: &Value, payload: Value) -> CanonicalStreamFrame {
        let (id, model) = self.identity(report_context);
        CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::UnknownEvent(payload),
        }
    }

    pub fn push_line(
        &mut self,
        report_context: &Value,
        line: Vec<u8>,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        let Some(value) = decode_json_data_line(&line) else {
            if line
                .trim_ascii()
                .strip_prefix(b"data:")
                .is_some_and(|data| data.trim_ascii() == b"[DONE]")
            {
                self.observed_end = true;
                if required_stream_end("openai:chat", report_context).is_some() {
                    return self.finish(report_context);
                }
            }
            return Ok(Vec::new());
        };
        let Some(chunk_object) = value.as_object() else {
            return Ok(Vec::new());
        };
        self.response_id = chunk_object
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| self.response_id.clone());
        self.model = chunk_object
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| self.model.clone());
        if let Some(service_tier) =
            normalize_openai_service_tier(chunk_object.get("service_tier").and_then(Value::as_str))
        {
            self.actual_service_tier = Some(service_tier);
        }
        if let Some(usage) = Self::finish_usage(chunk_object.get("usage")) {
            self.known_usage = Some(usage);
        }

        let mut out = Vec::new();
        if openai_stream_payload_is_terminal_error(&value) {
            self.observed_end = true;
            out.push(self.unknown_frame(report_context, value));
            return Ok(out);
        }
        let Some(chunk_choices) = chunk_object.get("choices").and_then(Value::as_array) else {
            if let Some(usage) = Self::finish_usage(chunk_object.get("usage")) {
                self.ensure_started(report_context, &mut out);
                if !self.observed_end
                    && required_stream_end("openai:chat", report_context).is_some()
                {
                    // Keep the usage snapshot; an actual finish_reason may still follow it.
                    return Ok(out);
                }
                let (id, model) = self.identity(report_context);
                out.push(CanonicalStreamFrame {
                    id,
                    model,
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: self.pending_finish_reason.take(),
                        usage: Some(usage),
                    },
                });
                self.finished = true;
            } else if chunk_object.contains_key("choices")
                || chunk_object
                    .get("object")
                    .and_then(Value::as_str)
                    .is_some_and(|object| object.contains("chat.completion"))
            {
                out.push(self.unknown_frame(report_context, value.clone()));
            }
            return Ok(out);
        };
        if chunk_choices.is_empty() {
            if let Some((finish_reason, usage)) = Self::finish_usage(chunk_object.get("usage"))
                .and_then(|usage| {
                    self.pending_finish_reason
                        .take()
                        .map(|reason| (reason, usage))
                })
            {
                self.ensure_started(report_context, &mut out);
                let (id, model) = self.identity(report_context);
                out.push(CanonicalStreamFrame {
                    id,
                    model,
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some(finish_reason),
                        usage: Some(usage),
                    },
                });
                self.finished = true;
            }
            return Ok(out);
        }
        for (position, chunk_choice) in chunk_choices.iter().enumerate() {
            let Some(choice_object) = chunk_choice.as_object() else {
                out.push(self.unknown_frame(report_context, chunk_choice.clone()));
                continue;
            };
            let choice_index = choice_object
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(position as u64);
            // These emitters have no choice identity. Reject the entire record before
            // returning any frames (including a finish from an earlier choice).
            if (choice_index != 0 || position != 0)
                && matches!(
                    report_context["client_api_format"]
                        .as_str()
                        .and_then(FormatId::parse),
                    Some(
                        FormatId::OpenAiResponses
                            | FormatId::OpenAiResponsesCompact
                            | FormatId::ClaudeMessages
                            | FormatId::GeminiGenerateContent
                    )
                )
            {
                return Ok(vec![
                    self.unknown_frame(report_context, chunk_choice.clone())
                ]);
            }
            let finish_reason_key_present = choice_object.contains_key("finish_reason");
            self.observed_end |= choice_object
                .get("finish_reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| !reason.trim().is_empty());
            let Some(delta) = choice_object.get("delta").and_then(Value::as_object) else {
                if let Some(finish_reason) = normalize_openai_finish_reason(
                    choice_object.get("finish_reason").and_then(Value::as_str),
                ) {
                    self.ensure_started(report_context, &mut out);
                    if let Some(usage) = Self::finish_usage(chunk_object.get("usage")) {
                        let (id, model) = self.identity(report_context);
                        out.push(CanonicalStreamFrame {
                            id,
                            model,
                            event: CanonicalStreamEvent::Finish {
                                finish_reason: Some(finish_reason),
                                usage: Some(usage),
                            },
                        });
                        self.finished = true;
                    } else {
                        self.pending_finish_reason = Some(finish_reason);
                    }
                } else if !finish_reason_key_present {
                    out.push(
                        self.unknown_frame(report_context, Value::Object(choice_object.clone())),
                    );
                }
                continue;
            };

            let mut recognized_delta = false;
            if delta.get("role").and_then(Value::as_str) == Some("assistant") {
                recognized_delta = true;
                self.ensure_started(report_context, &mut out);
            } else if delta.contains_key("role") {
                recognized_delta = true;
            }

            if let Some(content) = delta.get("content").and_then(Value::as_str) {
                recognized_delta = true;
                if !content.is_empty() {
                    self.ensure_started(report_context, &mut out);
                    if !self.terminal_only {
                        let (id, model) = self.identity(report_context);
                        out.push(CanonicalStreamFrame {
                            id,
                            model,
                            event: CanonicalStreamEvent::TextDelta(content.to_string()),
                        });
                    }
                }
            } else if delta.contains_key("content") {
                recognized_delta = true;
            }
            if delta.contains_key("reasoning_content")
                || delta.contains_key("reasoning_details")
                || delta.contains_key("reasoning")
            {
                recognized_delta = true;
                for (reasoning_index, text) in openai_chat_reasoning_texts(delta) {
                    self.ensure_started(report_context, &mut out);
                    if !self.terminal_only {
                        let (id, model) = self.identity(report_context);
                        // A change of reasoning block index closes the part that
                        // is open, so downstream summaries keep the provider's
                        // own segmentation instead of collapsing into one
                        // paragraph.
                        if let Some(reasoning_index) = reasoning_index {
                            if self
                                .last_reasoning_index
                                .is_some_and(|last| last != reasoning_index)
                            {
                                out.push(CanonicalStreamFrame {
                                    id: id.clone(),
                                    model: model.clone(),
                                    event: CanonicalStreamEvent::ReasoningSummaryDone,
                                });
                            }
                            self.last_reasoning_index = Some(reasoning_index);
                        }
                        out.push(CanonicalStreamFrame {
                            id,
                            model,
                            event: CanonicalStreamEvent::ReasoningDelta(text),
                        });
                    }
                }
            }

            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                recognized_delta = true;
                self.ensure_started(report_context, &mut out);
                if !self.terminal_only {
                    let (id, model) = self.identity(report_context);
                    for tool_call in tool_calls {
                        let Some(tool_call_object) = tool_call.as_object() else {
                            continue;
                        };
                        let index = tool_call_object
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|value| value as usize)
                            .unwrap_or(0);
                        let state = self.tool_calls.entry((choice_index, index)).or_default();
                        if let Some(call_id) = tool_call_object.get("id").and_then(Value::as_str) {
                            state.id = Some(call_id.to_string());
                        }
                        let mut arguments = None;
                        if let Some(function) =
                            tool_call_object.get("function").and_then(Value::as_object)
                        {
                            if let Some(name) = function.get("name").and_then(Value::as_str) {
                                state.name = Some(name.to_string());
                            }
                            arguments = function
                                .get("arguments")
                                .and_then(Value::as_str)
                                .filter(|arguments| !arguments.is_empty());
                        }
                        if !state.started_emitted {
                            if let Some(arguments) = arguments {
                                state.pending_arguments.push_str(arguments);
                            }
                            if let (Some(call_id), Some(name)) =
                                (state.id.clone(), state.name.clone())
                            {
                                out.push(CanonicalStreamFrame {
                                    id: id.clone(),
                                    model: model.clone(),
                                    event: CanonicalStreamEvent::ToolCallStart {
                                        index,
                                        call_id,
                                        name,
                                    },
                                });
                                state.started_emitted = true;
                                if !state.pending_arguments.is_empty() {
                                    out.push(CanonicalStreamFrame {
                                        id: id.clone(),
                                        model: model.clone(),
                                        event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                                            index,
                                            arguments: std::mem::take(&mut state.pending_arguments),
                                        },
                                    });
                                }
                            }
                        } else if let Some(arguments) = arguments {
                            out.push(CanonicalStreamFrame {
                                id: id.clone(),
                                model: model.clone(),
                                event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                                    index,
                                    arguments: arguments.to_string(),
                                },
                            });
                        }
                    }
                }
            } else if delta.contains_key("tool_calls") {
                recognized_delta = true;
            }

            if let Some(finish_reason) = normalize_openai_finish_reason(
                choice_object.get("finish_reason").and_then(Value::as_str),
            ) {
                recognized_delta = true;
                self.ensure_started(report_context, &mut out);
                if let Some(usage) = Self::finish_usage(chunk_object.get("usage")) {
                    let (id, model) = self.identity(report_context);
                    self.flush_unstarted_tool_calls(&id, &model, &mut out);
                    out.push(CanonicalStreamFrame {
                        id,
                        model,
                        event: CanonicalStreamEvent::Finish {
                            finish_reason: Some(finish_reason),
                            usage: Some(usage),
                        },
                    });
                    self.finished = true;
                } else {
                    self.pending_finish_reason = Some(finish_reason);
                }
            }
            if !recognized_delta && !finish_reason_key_present {
                out.push(self.unknown_frame(report_context, Value::Object(choice_object.clone())));
            }
        }

        Ok(out)
    }

    /// 终态仍未取得函数名的调用：canonical 保留空名补发 start 与已累积参数，
    /// 不再静默丢弃；由目标客户端 emitter 在终态统一决定拒绝或透传。
    fn flush_unstarted_tool_calls(
        &mut self,
        id: &str,
        model: &str,
        out: &mut Vec<CanonicalStreamFrame>,
    ) {
        for ((_, index), state) in &mut self.tool_calls {
            if state.started_emitted {
                continue;
            }
            out.push(CanonicalStreamFrame {
                id: id.to_string(),
                model: model.to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: *index,
                    call_id: state
                        .id
                        .clone()
                        .unwrap_or_else(|| build_generated_tool_call_id(*index)),
                    name: state.name.clone().unwrap_or_default(),
                },
            });
            state.started_emitted = true;
            let pending = std::mem::take(&mut state.pending_arguments);
            if !pending.is_empty() {
                out.push(CanonicalStreamFrame {
                    id: id.to_string(),
                    model: model.to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: *index,
                        arguments: pending,
                    },
                });
            }
        }
    }

    pub fn finish(
        &mut self,
        report_context: &Value,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        if !self.started || self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        let (id, model) = self.identity(report_context);
        let mut out = Vec::new();
        self.flush_unstarted_tool_calls(&id, &model, &mut out);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::Finish {
                finish_reason: self.pending_finish_reason.take(),
                usage: self.known_usage.clone(),
            },
        });
        Ok(out)
    }
}

impl OpenAIResponsesProviderState {
    pub(crate) fn observed_end(&self) -> bool {
        self.finished
    }

    pub(crate) fn terminal_observation() -> Self {
        Self {
            terminal_only: true,
            ..Self::default()
        }
    }

    pub(crate) fn actual_service_tier(&self) -> Option<&str> {
        self.actual_service_tier.as_deref()
    }

    pub(crate) fn response_model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// 已解析 response 对象中观察到的 usage。
    pub(crate) fn known_usage(&self) -> Option<CanonicalUsage> {
        self.known_usage.clone()
    }

    fn identity(&self, report_context: &Value) -> (String, String) {
        resolve_identity(
            self.response_id.as_deref(),
            self.model.as_deref(),
            report_context,
            "resp-local-stream",
        )
    }

    fn ensure_started(&mut self, report_context: &Value, out: &mut Vec<CanonicalStreamFrame>) {
        if self.started {
            return;
        }
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::Start,
        });
        self.started = true;
    }

    fn unknown_frame(&self, report_context: &Value, payload: Value) -> CanonicalStreamFrame {
        let (id, model) = self.identity(report_context);
        CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::UnknownEvent(payload),
        }
    }

    fn tool_index_for_key(&mut self, key: Option<String>, output_index: Option<usize>) -> usize {
        if let Some(output_index) = output_index {
            if let Some(key) = key.as_ref() {
                self.tool_index_by_key
                    .entry(key.clone())
                    .or_insert(output_index);
            }
            self.last_tool_index = Some(output_index);
            return output_index;
        }
        if let Some(key) = key.as_ref() {
            if let Some(index) = self.tool_index_by_key.get(key).copied() {
                self.last_tool_index = Some(index);
                return index;
            }
        }
        let index = self.last_tool_index.unwrap_or(self.tool_calls.len());
        if let Some(key) = key {
            self.tool_index_by_key.insert(key, index);
        }
        self.last_tool_index = Some(index);
        index
    }

    fn text_part_key_from_event(value: &Value) -> String {
        let item_key = value
            .get("output_index")
            .and_then(Value::as_u64)
            .map(|value| format!("output:{value}"))
            .or_else(|| {
                value
                    .get("item_id")
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .map(|value| format!("item:{value}"))
            })
            .unwrap_or_else(|| "output:default".to_string());
        let content_index = value
            .get("content_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        format!("{item_key}:content:{content_index}")
    }

    fn text_part_key_from_message_item(
        output_index: Option<usize>,
        item: &Map<String, Value>,
        content_index: usize,
    ) -> String {
        let item_key = output_index
            .map(|value| format!("output:{value}"))
            .or_else(|| {
                item.get("id")
                    .and_then(Value::as_str)
                    .map(|value| format!("item:{value}"))
            })
            .unwrap_or_else(|| "output:default".to_string());
        format!("{item_key}:content:{content_index}")
    }

    fn emit_text_delta(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        key: String,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        if self.terminal_only {
            self.ensure_started(report_context, out);
            return;
        }
        self.text_parts.entry(key).or_default().push_str(text);
        self.ensure_started(report_context, out);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::TextDelta(text.to_string()),
        });
    }

    fn emit_missing_text(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        key: String,
        text: &str,
    ) {
        if self.terminal_only {
            if !text.is_empty() {
                self.ensure_started(report_context, out);
            }
            return;
        }
        let missing = {
            let current = self.text_parts.entry(key).or_default();
            let missing = if text.starts_with(current.as_str()) {
                text[current.len()..].to_string()
            } else if current.as_str() == text || current.starts_with(text) {
                String::new()
            } else {
                text.to_string()
            };
            if !missing.is_empty() {
                current.push_str(&missing);
            }
            missing
        };
        if missing.is_empty() {
            return;
        }
        self.ensure_started(report_context, out);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::TextDelta(missing),
        });
    }

    /// reasoning 文本的身份键：优先 item_id，其次 output_index。
    fn reasoning_part_owner_key(item_id: Option<&str>, output_index: Option<usize>) -> String {
        item_id
            .map(|item_id| format!("item:{item_id}"))
            .or_else(|| output_index.map(|index| format!("output:{index}")))
            .unwrap_or_else(|| "output:0".to_string())
    }

    fn emit_missing_reasoning_part_text(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item_id: Option<&str>,
        output_index: Option<usize>,
        summary_index: usize,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        if self.terminal_only {
            self.ensure_started(report_context, out);
            return;
        }
        let part_key = (
            Self::reasoning_part_owner_key(item_id, output_index),
            summary_index,
        );
        let missing = {
            let current = self.reasoning_parts.entry(part_key).or_default();
            let missing = if text.starts_with(current.as_str()) {
                text[current.len()..].to_string()
            } else {
                // 已发射文本不短于当前快照，或同一 part 的最终快照与已发射
                // 增量冲突时，均不重复发射。
                String::new()
            };
            if !missing.is_empty() {
                current.push_str(&missing);
            }
            missing
        };
        if missing.is_empty() {
            return;
        }
        if let Some(item_id) = item_id {
            // item 级快照（output_item.done / response.completed）之后按同一条目补齐，
            // done-only 文本不能再被 item 快照重复发射。
            self.reasoning_text_by_item
                .entry(item_id.to_string())
                .or_default()
                .push_str(&missing);
        }
        self.ensure_started(report_context, out);
        self.reasoning.push_str(&missing);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::ReasoningDelta(missing),
        });
    }

    fn emit_ready_tool_call(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        index: usize,
    ) {
        if self.terminal_only {
            return;
        }
        let (id, model) = self.identity(report_context);
        let Some(state) = self.tool_calls.get_mut(&index) else {
            return;
        };
        if state.name.is_empty() {
            return;
        }
        if !state.started_emitted {
            out.push(CanonicalStreamFrame {
                id: id.clone(),
                model: model.clone(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index,
                    call_id: if state.call_id.is_empty() {
                        build_generated_tool_call_id(index)
                    } else {
                        state.call_id.clone()
                    },
                    name: state.name.clone(),
                },
            });
            state.started_emitted = true;
        }
        if state.emitted_arguments_len > state.arguments.len() {
            state.emitted_arguments_len = 0;
        }
        let pending = state
            .arguments
            .get(state.emitted_arguments_len..)
            .unwrap_or_default()
            .to_string();
        if pending.is_empty() {
            return;
        }
        state.emitted_arguments_len = state.arguments.len();
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                index,
                arguments: pending,
            },
        });
    }

    fn agent_bridge_function_index(
        &mut self,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) -> usize {
        let key = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let index = self.tool_index_for_key(key, output_index);
        if !self.agent_bridge_function_order.contains(&index) {
            self.agent_bridge_function_order.push(index);
        }
        index
    }

    fn buffer_agent_bridge_function(
        &mut self,
        item: &Map<String, Value>,
        output_index: Option<usize>,
        authoritative: bool,
    ) {
        let index = self.agent_bridge_function_index(item, output_index);
        if authoritative {
            self.agent_bridge_completed_functions
                .insert(index, item.clone());
        } else {
            self.agent_bridge_completed_functions
                .entry(index)
                .or_insert_with(|| item.clone());
        }
    }

    fn flush_agent_bridge_functions(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
    ) {
        for index in self.agent_bridge_function_order.clone() {
            if self.agent_bridge_emitted_functions.contains(&index) {
                continue;
            }
            let Some(item) = self.agent_bridge_completed_functions.get(&index).cloned() else {
                break;
            };
            self.emit_tool_call_item(report_context, out, &item, Some(index));
            self.agent_bridge_emitted_functions.insert(index);
        }
    }

    fn emit_ready_function_call(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        index: usize,
    ) {
        if self
            .tool_calls
            .get(&index)
            .is_none_or(|state| state.call_id.trim().is_empty())
        {
            return;
        }
        self.emit_ready_tool_call(report_context, out, index);
    }

    fn merge_tool_call_arguments(state: &mut OpenAIResponsesProviderToolState, arguments: &str) {
        if arguments.is_empty() {
            return;
        }
        if arguments.starts_with(&state.arguments) {
            state
                .arguments
                .push_str(&arguments[state.arguments.len()..]);
        } else if state.arguments != arguments {
            if state.emitted_arguments_len == 0 {
                state.arguments = arguments.to_string();
            } else {
                state.arguments.push_str(arguments);
            }
        }
    }

    fn resolve_function_call_chat_name(
        report_context: &Value,
        namespace: Option<&Value>,
        incoming_name: Option<&str>,
        existing_chat_name: Option<&str>,
    ) -> Result<Option<String>, ()> {
        let incoming_name = incoming_name.map(str::trim).filter(|name| !name.is_empty());
        let existing_chat_name = existing_chat_name
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let aliases =
            NamespaceToolAliases::try_from_report_context(report_context).map_err(|_| ())?;

        match namespace {
            Some(Value::String(namespace)) if !namespace.trim().is_empty() => {
                if let Some(child_name) = incoming_name {
                    return aliases
                        .chat_name(namespace.trim(), child_name)
                        .map(|chat_name| Some(chat_name.to_string()))
                        .ok_or(());
                }
                existing_chat_name
                    .filter(|chat_name| {
                        aliases
                            .responses_name(chat_name)
                            .is_some_and(|(existing_namespace, _)| {
                                existing_namespace == namespace.trim()
                            })
                    })
                    .map(|chat_name| Some(chat_name.to_string()))
                    .ok_or(())
            }
            Some(_) => Err(()),
            None => {
                if let (Some(child_name), Some(chat_name)) = (incoming_name, existing_chat_name) {
                    if aliases
                        .responses_name(chat_name)
                        .is_some_and(|(_, existing_child_name)| existing_child_name == child_name)
                    {
                        return Ok(Some(chat_name.to_string()));
                    }
                }
                Ok(incoming_name.or(existing_chat_name).map(ToOwned::to_owned))
            }
        }
    }

    fn emit_tool_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        // Chat-backed Responses implementations may attach transport-only metadata to
        // function-call items. It does not change the executable tool call, and the
        // sync Responses aggregator retains the original item verbatim. Treat these
        // sidecars as recognized while continuing to fail closed for semantic fields
        // (for example `caller`) that the canonical tool-call events cannot represent.
        const EXECUTION_FIELDS: &[&str] = &[
            "type",
            "id",
            "call_id",
            "status",
            "namespace",
            "name",
            "arguments",
        ];
        let has_chat_metadata_passthrough =
            item.contains_key("internal_chat_message_metadata_passthrough");
        let chat_metadata_target_supported = report_context
            .get("client_api_format")
            .and_then(Value::as_str)
            .map(aether_ai_formats::normalize_api_format_alias)
            .is_none_or(|client_api_format| {
                matches!(
                    client_api_format.as_str(),
                    "openai:chat" | "openai:responses" | "openai:responses:compact"
                )
            });
        if item.keys().any(|field| {
            !EXECUTION_FIELDS.contains(&field.as_str())
                && !(chat_metadata_target_supported
                    && (field == "internal_chat_message_metadata_passthrough"
                        || (field == "metadata" && has_chat_metadata_passthrough)))
        }) {
            out.push(self.unknown_frame(report_context, Value::Object(item.clone())));
            return;
        }
        self.ensure_started(report_context, out);
        let key = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let index = self.tool_index_for_key(key, output_index);
        let existing_chat_name = self.tool_calls.get(&index).map(|state| state.name.as_str());
        let incoming_chat_name = match Self::resolve_function_call_chat_name(
            report_context,
            item.get("namespace"),
            item.get("name").and_then(Value::as_str),
            existing_chat_name,
        ) {
            Ok(name) => name,
            Err(()) => {
                out.push(self.unknown_frame(report_context, Value::Object(item.clone())));
                return;
            }
        };
        self.emit_pending_tool_signature(report_context, out, index);
        let state = self.tool_calls.entry(index).or_default();
        state.call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or(state.call_id.as_str())
            .to_string();
        if let Some(name) = incoming_chat_name {
            state.name = name;
        }
        if !self.terminal_only {
            let completed_arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if agent_bridge_stream_enabled(report_context) {
                if state.started_emitted && state.emitted_arguments_len > 0 {
                    return;
                }
                state.arguments = completed_arguments;
                state.emitted_arguments_len = 0;
            } else {
                Self::merge_tool_call_arguments(state, &completed_arguments);
            }
        }
        self.emit_ready_function_call(report_context, out, index);
    }

    fn emit_custom_tool_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
            return;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("custom_tool")
            .to_string();
        let arguments = if self.terminal_only {
            String::new()
        } else {
            tool_arguments_from_maybe_json_string(
                item.get("input").or_else(|| item.get("arguments")),
                "input",
            )
        };
        self.emit_generic_tool_call_item(report_context, out, item, output_index, name, arguments);
    }

    fn emit_tool_search_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("tool_search_call") {
            return;
        }
        let arguments = tool_arguments_from_maybe_json_string(item.get("arguments"), "query");
        self.emit_generic_tool_call_item(
            report_context,
            out,
            item,
            output_index,
            "tool_search".to_string(),
            arguments,
        );
    }

    fn emit_shell_tool_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let name = match item_type {
            "local_shell_call" => "local_shell",
            "shell_call" => "shell",
            _ => return,
        };
        let arguments = if self.terminal_only {
            String::new()
        } else {
            tool_arguments_from_named_fields(
                item,
                &[
                    "action",
                    "environment",
                    "status",
                    "created_by",
                    "max_output_length",
                ],
            )
        };
        self.emit_generic_tool_call_item(
            report_context,
            out,
            item,
            output_index,
            name.to_string(),
            arguments,
        );
    }

    fn emit_apply_patch_tool_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("apply_patch_call") {
            return;
        }
        let arguments = if self.terminal_only {
            String::new()
        } else {
            tool_arguments_from_named_fields(item, &["operation", "status"])
        };
        self.emit_generic_tool_call_item(
            report_context,
            out,
            item,
            output_index,
            "apply_patch".to_string(),
            arguments,
        );
    }

    fn emit_computer_tool_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("computer_call") {
            return;
        }
        let arguments = if self.terminal_only {
            String::new()
        } else {
            tool_arguments_from_named_fields(
                item,
                &["action", "actions", "pending_safety_checks", "status"],
            )
        };
        self.emit_generic_tool_call_item(
            report_context,
            out,
            item,
            output_index,
            "computer".to_string(),
            arguments,
        );
    }

    fn emit_generic_tool_call_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
        name: String,
        arguments: String,
    ) {
        self.ensure_started(report_context, out);
        let key = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let index = self.tool_index_for_key(key, output_index);
        let state = self.tool_calls.entry(index).or_default();
        state.call_id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or(state.call_id.as_str())
            .to_string();
        state.name = name;
        if !self.terminal_only {
            Self::merge_tool_call_arguments(state, &arguments);
        }
        self.emit_ready_tool_call(report_context, out, index);
    }

    fn tool_result_content(&self, value: Option<&Value>) -> String {
        if self.terminal_only {
            String::new()
        } else {
            openai_tool_result_content_from_value(value)
        }
    }

    fn emit_missing_tool_result(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        index: usize,
        tool_use_id: String,
        name: Option<String>,
        content: &str,
    ) {
        self.ensure_started(report_context, out);
        if self.terminal_only {
            return;
        }
        let state = self.tool_results.entry(index).or_default();
        let missing = if !state.emitted {
            content.to_string()
        } else if content.starts_with(&state.content) {
            content[state.content.len()..].to_string()
        } else if state.content == content {
            String::new()
        } else {
            content.to_string()
        };
        if missing.is_empty() && state.emitted {
            return;
        }
        state.emitted = true;
        state.content.push_str(&missing);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::ToolResultDelta {
                index,
                tool_use_id,
                name,
                content: missing,
            },
        });
    }

    fn emit_tool_result_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
            return;
        }
        let tool_use_id = item
            .get("call_id")
            .or_else(|| item.get("tool_call_id"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("call_auto_0")
            .to_string();
        let index = self.tool_index_for_key(
            Some(format!("function_call_output:{tool_use_id}")),
            output_index,
        );
        let content = self.tool_result_content(
            item.get("output")
                .or_else(|| item.get("content"))
                .or_else(|| item.get("delta")),
        );
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned);
        self.emit_missing_tool_result(report_context, out, index, tool_use_id, name, &content);
    }

    fn emit_generic_tool_result_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let is_supported_result = matches!(
            item_type,
            "custom_tool_call_output"
                | "tool_search_output"
                | "local_shell_call_output"
                | "shell_call_output"
                | "apply_patch_call_output"
                | "computer_call_output"
        );
        if !is_supported_result {
            return;
        }
        let tool_use_id = item
            .get("call_id")
            .or_else(|| item.get("tool_call_id"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("call_auto_0")
            .to_string();
        let index =
            self.tool_index_for_key(Some(format!("{item_type}:{tool_use_id}")), output_index);
        let content = self.tool_result_content(
            item.get("output")
                .or_else(|| item.get("tools"))
                .or_else(|| item.get("content"))
                .or_else(|| item.get("delta")),
        );
        let name = match item_type {
            "local_shell_call_output" => Some("local_shell".to_string()),
            "shell_call_output" => Some("shell".to_string()),
            "apply_patch_call_output" => Some("apply_patch".to_string()),
            "computer_call_output" => Some("computer".to_string()),
            "tool_search_output" => Some("tool_search".to_string()),
            _ => item
                .get("name")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(ToOwned::to_owned),
        };
        self.emit_missing_tool_result(report_context, out, index, tool_use_id, name, &content);
    }

    fn emit_message_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            return;
        }
        for (content_index, raw_content) in item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(content) = raw_content.as_object() else {
                continue;
            };
            if content.get("type").and_then(Value::as_str) == Some("output_text") {
                if let Some(text) = content.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        let key = Self::text_part_key_from_message_item(
                            output_index,
                            item,
                            content_index,
                        );
                        self.emit_missing_text(report_context, out, key, text);
                    }
                }
            }
        }
    }

    fn capture_tool_signature_carrier(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
    ) {
        if self.terminal_only {
            return;
        }
        let Some(carrier) = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            return;
        };
        let Some((signature, direction)) = decode_gemini_tool_signature_carrier(carrier) else {
            return;
        };
        if !self
            .seen_tool_signature_carriers
            .insert(Self::output_item_key(item))
        {
            return;
        }
        match direction {
            GeminiToolSignatureCarrierDirection::Next => {
                self.pending_tool_signatures.push_back(signature);
            }
            GeminiToolSignatureCarrierDirection::Previous => {
                let Some(index) = self.last_tool_index else {
                    return;
                };
                self.ensure_started(report_context, out);
                let (id, model) = self.identity(report_context);
                out.push(CanonicalStreamFrame {
                    id,
                    model,
                    event: CanonicalStreamEvent::ToolCallSignature { index, signature },
                });
            }
        }
    }

    fn emit_pending_tool_signature(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        index: usize,
    ) {
        let Some(signature) = self.pending_tool_signatures.pop_front() else {
            return;
        };
        self.ensure_started(report_context, out);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::ToolCallSignature { index, signature },
        });
    }

    fn emit_reasoning_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
    ) -> Result<(), AiSurfaceFinalizeError> {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            return Ok(());
        }
        let completed_reasoning = reasoning_item_text(item);
        let raw_carrier = item.get("encrypted_content").and_then(Value::as_str);
        // 命中 Aether 前缀但结构非法属于损坏的内部 carrier；不得降级成无签名 thinking。
        if raw_carrier.is_some_and(claude_reasoning_carrier_is_malformed) {
            return Err(AiSurfaceFinalizeError::new(
                "Malformed Aether Claude reasoning carrier in Responses stream",
            ));
        }
        let claude_carrier = raw_carrier.and_then(decode_claude_reasoning_carrier);
        if matches!(
            claude_carrier.as_ref(),
            Some(ClaudeReasoningCarrier::Redacted(_))
        ) && !completed_reasoning.trim().is_empty()
        {
            return Err(AiSurfaceFinalizeError::new(
                "Claude redacted thinking carrier must not carry visible text",
            ));
        }
        // Gemini 的 thoughtSignature 是 provider 自有签名，不能被 Aether Claude
        // carrier 借用；在发射任何帧（含 terminal observation）之前 fail closed。
        if claude_carrier.is_some() && !claude_thinking_target_supported(report_context) {
            return Err(AiSurfaceFinalizeError::new(
                "Claude signed/redacted thinking cannot be represented in Gemini GenerateContent",
            ));
        }
        if self.terminal_only {
            if !completed_reasoning.is_empty() || claude_carrier.is_some() {
                self.ensure_started(report_context, out);
            }
            return Ok(());
        }
        // output_item.done 与 response.completed 会重复携带同一 item，按身份去重。
        if !self
            .completed_reasoning_item_keys
            .insert(self.retained_output_item_key(item))
        {
            return Ok(());
        }
        let item_id = item.get("id").and_then(Value::as_str);
        if let Some(ClaudeReasoningCarrier::Redacted(data)) = claude_carrier.as_ref() {
            self.ensure_started(report_context, out);
            let (id, model) = self.identity(report_context);
            out.push(CanonicalStreamFrame {
                id,
                model,
                event: CanonicalStreamEvent::ReasoningRedacted(data.clone()),
            });
            return Ok(());
        }
        if !completed_reasoning.is_empty() {
            self.emit_missing_reasoning_for_item(
                report_context,
                out,
                item_id,
                &completed_reasoning,
            );
        }
        // 完成一个 reasoning item 才关闭 thinking 块：文本与 carrier 已在同一块内，
        // 不同 item 即使没有签名也不会被合并。
        let has_completed_block = !completed_reasoning.is_empty() || claude_carrier.is_some();
        if let Some(ClaudeReasoningCarrier::Signature(signature)) = claude_carrier {
            self.ensure_started(report_context, out);
            let (id, model) = self.identity(report_context);
            out.push(CanonicalStreamFrame {
                id,
                model,
                event: CanonicalStreamEvent::ReasoningSignature(signature),
            });
        }
        if has_completed_block {
            self.ensure_started(report_context, out);
            let (id, model) = self.identity(report_context);
            out.push(CanonicalStreamFrame {
                id,
                model,
                // Claude 每个 reasoning item 是一个独立 thinking 块。
                event: CanonicalStreamEvent::ReasoningSummaryDone,
            });
        }
        Ok(())
    }

    /// 按 item 身份补齐 reasoning 增量；已有 delta 前缀不重复发射，也不清空全局累积。
    fn emit_missing_reasoning_for_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item_id: Option<&str>,
        reasoning: &str,
    ) {
        if self.terminal_only {
            if !reasoning.is_empty() {
                self.ensure_started(report_context, out);
            }
            return;
        }
        let missing = match item_id {
            Some(item_id) => match self.reasoning_text_by_item.get(item_id) {
                Some(emitted) if reasoning.starts_with(emitted.as_str()) => {
                    reasoning[emitted.len()..].to_string()
                }
                Some(emitted) if emitted == reasoning => String::new(),
                Some(_) => reasoning.to_string(),
                // 未见的 item 身份必须发射自身完整文本；不得借用全局前缀吞掉块。
                None => reasoning.to_string(),
            },
            None if reasoning.starts_with(&self.reasoning) => {
                reasoning[self.reasoning.len()..].to_string()
            }
            None if self.reasoning == reasoning => String::new(),
            None => reasoning.to_string(),
        };
        if let Some(item_id) = item_id {
            self.reasoning_text_by_item
                .insert(item_id.to_string(), reasoning.to_string());
        }
        if missing.is_empty() {
            return;
        }
        self.ensure_started(report_context, out);
        self.reasoning.push_str(&missing);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::ReasoningDelta(missing),
        });
    }

    fn emit_image_generation_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
        final_item: bool,
    ) {
        if item.get("type").and_then(Value::as_str) != Some("image_generation_call") {
            return;
        }
        if !final_item
            && !item
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case("completed"))
        {
            return;
        }
        let has_image_payload = item
            .get("result")
            .or_else(|| item.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        if !has_image_payload {
            return;
        }
        if self.terminal_only {
            self.ensure_started(report_context, out);
            return;
        }
        let index = output_index.unwrap_or(self.image_item_keys.len());
        let key = item
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("image_generation_call:{index}"));
        if !self.image_item_keys.insert(key) {
            return;
        }
        self.ensure_started(report_context, out);
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::ImageGenerationCall {
                index,
                item: Value::Object(item.clone()),
            },
        });
    }

    fn retained_output_item_key(&self, item: &Map<String, Value>) -> OpenAIResponsesOutputItemKey {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if self.terminal_only {
            struct DigestWriter(Sha256);

            impl std::io::Write for DigestWriter {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.update(bytes);
                    Ok(bytes.len())
                }

                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }

            // Hash exactly the normal key's bytes, without retaining or first
            // serializing an entire encrypted/opaque output item into a string.
            let mut writer = DigestWriter(Sha256::new());
            writer.0.update(item_type.as_bytes());
            if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                writer.0.update(b":id:");
                writer.0.update(item_id.as_bytes());
            } else if let Some(content) = item.get("encrypted_content").and_then(Value::as_str) {
                writer.0.update(b":encrypted_content:");
                writer.0.update(content.as_bytes());
            } else {
                writer.0.update(b":");
                serde_json::to_writer(&mut writer, item)
                    .expect("JSON value serialization into a digest cannot fail");
            }
            return OpenAIResponsesOutputItemKey::Digest(writer.0.finalize().into());
        }
        OpenAIResponsesOutputItemKey::Full(Self::output_item_key(item))
    }

    fn output_item_key(item: &Map<String, Value>) -> String {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if let Some(item_id) = item.get("id").and_then(Value::as_str) {
            return format!("{item_type}:id:{item_id}");
        }
        if let Some(encrypted_content) = item.get("encrypted_content").and_then(Value::as_str) {
            return format!("{item_type}:encrypted_content:{encrypted_content}");
        }
        format!(
            "{item_type}:{}",
            serde_json::to_string(item).unwrap_or_default()
        )
    }

    fn emit_output_item(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        item: &Map<String, Value>,
        output_index: Option<usize>,
        final_item: bool,
    ) -> Result<bool, AiSurfaceFinalizeError> {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if item_type == "reasoning" {
            // Aether carries Gemini function-call signatures through Responses as
            // encrypted reasoning items. Recover the carrier before the following
            // function item is emitted so Gemini clients can replay it verbatim.
            self.capture_tool_signature_carrier(report_context, out, item);
        }
        match item_type {
            "function_call" => {
                if agent_bridge_stream_enabled(report_context) {
                    self.ensure_started(report_context, out);
                    if final_item {
                        self.buffer_agent_bridge_function(item, output_index, true);
                        self.flush_agent_bridge_functions(report_context, out);
                    } else {
                        self.agent_bridge_function_index(item, output_index);
                    }
                    return Ok(true);
                }
                self.emit_tool_call_item(report_context, out, item, output_index);
                Ok(true)
            }
            "function_call_output" => {
                self.emit_tool_result_item(report_context, out, item, output_index);
                Ok(true)
            }
            "custom_tool_call" => {
                self.emit_custom_tool_call_item(report_context, out, item, output_index);
                Ok(true)
            }
            "tool_search_call" => {
                self.emit_tool_search_call_item(report_context, out, item, output_index);
                Ok(true)
            }
            "local_shell_call" | "shell_call" => {
                self.emit_shell_tool_call_item(report_context, out, item, output_index);
                Ok(true)
            }
            "apply_patch_call" => {
                self.emit_apply_patch_tool_call_item(report_context, out, item, output_index);
                Ok(true)
            }
            "computer_call" => {
                self.emit_computer_tool_call_item(report_context, out, item, output_index);
                Ok(true)
            }
            "custom_tool_call_output"
            | "tool_search_output"
            | "local_shell_call_output"
            | "shell_call_output"
            | "apply_patch_call_output"
            | "computer_call_output" => {
                self.emit_generic_tool_result_item(report_context, out, item, output_index);
                Ok(true)
            }
            "message" => {
                self.emit_message_item(report_context, out, item, output_index);
                Ok(true)
            }
            "reasoning" if final_item => {
                self.emit_reasoning_item(report_context, out, item)?;
                Ok(true)
            }
            "reasoning" => {
                self.ensure_started(report_context, out);
                Ok(true)
            }
            "compaction" | "context_compaction" | "response.compaction"
                if agent_bridge_stream_enabled(report_context) =>
            {
                self.ensure_started(report_context, out);
                Ok(true)
            }
            "image_generation_call" => {
                self.emit_image_generation_item(
                    report_context,
                    out,
                    item,
                    output_index,
                    final_item,
                );
                Ok(true)
            }
            "web_search_call" | "file_search_call" | "code_interpreter_call" | "mcp_call" => {
                if !final_item {
                    self.ensure_started(report_context, out);
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn emit_output_item_event(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        raw_event: &Value,
        item: &Map<String, Value>,
        output_index: Option<usize>,
        final_item: bool,
    ) -> Result<(), AiSurfaceFinalizeError> {
        if self.emit_output_item(report_context, out, item, output_index, final_item)? {
            return Ok(());
        }

        if item
            .get("type")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            out.push(self.unknown_frame(report_context, raw_event.clone()));
            return Ok(());
        }

        if final_item {
            let key = self.retained_output_item_key(item);
            self.opaque_completed_item_keys.insert(key);
        }
        self.ensure_started(report_context, out);
        if self.terminal_only {
            return Ok(());
        }
        let (id, model) = self.identity(report_context);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::OpenAiResponsesOutputItem {
                output_index,
                item: Value::Object(item.clone()),
                raw_event: raw_event.clone(),
            },
        });
        Ok(())
    }

    fn emit_response_output_items(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        response: &Map<String, Value>,
    ) -> Result<(), AiSurfaceFinalizeError> {
        for (output_index, raw_item) in response
            .get("output")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(item) = raw_item.as_object() else {
                continue;
            };
            if !self.emit_output_item(report_context, out, item, Some(output_index), true)?
                && !self
                    .opaque_completed_item_keys
                    .contains(&self.retained_output_item_key(item))
            {
                out.push(self.unknown_frame(report_context, Value::Object(item.clone())));
            }
        }
        Ok(())
    }

    fn emit_agent_bridge_reasoning_fallbacks(
        &mut self,
        report_context: &Value,
        out: &mut Vec<CanonicalStreamFrame>,
        event: &Value,
    ) {
        if !agent_bridge_stream_enabled(report_context) {
            return;
        }
        for signature in event
            .get("aether_reasoning_fallbacks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|signature| !signature.is_empty())
        {
            self.ensure_started(report_context, out);
            let (id, model) = self.identity(report_context);
            out.push(CanonicalStreamFrame {
                id,
                model,
                event: CanonicalStreamEvent::ReasoningSignature(signature.to_string()),
            });
        }
    }

    /// SSE 入口：剥掉 `data:` 包装后交给 [`Self::push_event`]。
    ///
    /// 解码是这个函数唯一做的事，协议状态机全在 `push_event` 里。已经持有结构化
    /// 事件的传输（Responses WebSocket）应当直接调用 `push_event`，不要为了复用
    /// 这个入口先把事件拼回 SSE 文本。
    pub fn push_line(
        &mut self,
        report_context: &Value,
        line: Vec<u8>,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        let Some(value) = decode_json_data_line(&line) else {
            return Ok(Vec::new());
        };
        self.push_event(report_context, &value)
    }

    /// 结构化入口：消费一个已经解析好的 Responses 协议事件。
    ///
    /// 取借用而不是所有权：持有结构化事件的传输不必为了调用它先克隆一份。
    pub fn push_event(
        &mut self,
        report_context: &Value,
        value: &Value,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        let mut out = Vec::new();
        if let Some(response) = value.get("response").and_then(Value::as_object) {
            if let Some(usage) = canonical_usage_from_openai_usage(response.get("usage")) {
                self.known_usage = Some(usage);
            }
            self.response_id = response
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| self.response_id.clone());
            self.model = response
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| self.model.clone());
            if let Some(service_tier) =
                normalize_openai_service_tier(response.get("service_tier").and_then(Value::as_str))
            {
                self.actual_service_tier = Some(service_tier);
            }
        }

        match value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "response.created" | "response.in_progress" => {
                self.ensure_started(report_context, &mut out);
            }
            "response.output_text.delta" | "response.outtext.delta" => match value.get("delta") {
                Some(Value::String(piece)) if !piece.is_empty() => {
                    let key = Self::text_part_key_from_event(value);
                    self.emit_text_delta(report_context, &mut out, key, piece);
                }
                Some(Value::Object(delta)) => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        let key = Self::text_part_key_from_event(value);
                        self.emit_missing_text(report_context, &mut out, key, text);
                    }
                }
                _ => {}
            },
            "response.content_part.added" | "response.content_part.done" => {
                if let Some(part) = value.get("part").and_then(Value::as_object) {
                    if part.get("type").and_then(Value::as_str) == Some("output_text") {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                let key = Self::text_part_key_from_event(value);
                                self.emit_missing_text(report_context, &mut out, key, text);
                            }
                        }
                    }
                }
            }
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                if let Some(part) = value.get("part").and_then(Value::as_object) {
                    if part.get("type").and_then(Value::as_str) == Some("summary_text") {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            let summary_index = value
                                .get("summary_index")
                                .and_then(Value::as_u64)
                                .map(|value| value as usize)
                                .unwrap_or(0);
                            let item_id = value.get("item_id").and_then(Value::as_str);
                            let output_index = value
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .map(|value| value as usize);
                            self.emit_missing_reasoning_part_text(
                                report_context,
                                &mut out,
                                item_id,
                                output_index,
                                summary_index,
                                text,
                            );
                        }
                    }
                }
            }
            "response.output_text.done" => {
                let text = value
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .get("part")
                            .and_then(Value::as_object)
                            .and_then(|part| part.get("text"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default();
                if !text.is_empty() {
                    let key = Self::text_part_key_from_event(value);
                    self.emit_missing_text(report_context, &mut out, key, text);
                }
            }
            "response.refusal.delta" => {
                let piece = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !piece.is_empty() {
                    let key = Self::text_part_key_from_event(value);
                    self.emit_text_delta(report_context, &mut out, key, piece);
                }
            }
            "response.refusal.done" => {
                let refusal = value
                    .get("refusal")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .get("part")
                            .and_then(Value::as_object)
                            .and_then(|part| part.get("refusal"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default();
                if !refusal.is_empty() {
                    let key = Self::text_part_key_from_event(value);
                    self.emit_missing_text(report_context, &mut out, key, refusal);
                }
            }
            "response.audio.transcript.delta" => {
                let piece = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !piece.is_empty() {
                    let key = Self::text_part_key_from_event(value);
                    self.emit_text_delta(report_context, &mut out, key, piece);
                }
            }
            "response.audio.transcript.done" => {
                let transcript = value
                    .get("transcript")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("text").and_then(Value::as_str))
                    .unwrap_or_default();
                if !transcript.is_empty() {
                    let key = Self::text_part_key_from_event(value);
                    self.emit_missing_text(report_context, &mut out, key, transcript);
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                let piece = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !piece.is_empty() {
                    let summary_index = value
                        .get("content_index")
                        .or_else(|| value.get("summary_index"))
                        .and_then(Value::as_u64)
                        .map(|value| value as usize)
                        .unwrap_or(0);
                    self.ensure_started(report_context, &mut out);
                    if self.terminal_only {
                        return Ok(out);
                    }
                    self.reasoning.push_str(piece);
                    let item_id = value.get("item_id").and_then(Value::as_str);
                    let output_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|value| value as usize);
                    if let Some(item_id) = item_id {
                        self.reasoning_text_by_item
                            .entry(item_id.to_string())
                            .or_default()
                            .push_str(piece);
                    }
                    self.reasoning_parts
                        .entry((
                            Self::reasoning_part_owner_key(item_id, output_index),
                            summary_index,
                        ))
                        .or_default()
                        .push_str(piece);
                    let (id, model) = self.identity(report_context);
                    out.push(CanonicalStreamFrame {
                        id,
                        model,
                        event: CanonicalStreamEvent::ReasoningDelta(piece.to_string()),
                    });
                }
            }
            "response.reasoning_text.done" | "response.reasoning_summary_text.done" => {
                let text = value
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .get("part")
                            .and_then(Value::as_object)
                            .and_then(|part| part.get("text"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default();
                if !text.is_empty() {
                    let summary_index = value
                        .get("content_index")
                        .or_else(|| value.get("summary_index"))
                        .and_then(Value::as_u64)
                        .map(|value| value as usize)
                        .unwrap_or(0);
                    let item_id = value.get("item_id").and_then(Value::as_str);
                    let output_index = value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .map(|value| value as usize);
                    self.emit_missing_reasoning_part_text(
                        report_context,
                        &mut out,
                        item_id,
                        output_index,
                        summary_index,
                        text,
                    );
                }
                self.ensure_started(report_context, &mut out);
                if self.terminal_only {
                    return Ok(out);
                }
                // part 完成不是 thinking 块边界：同一 reasoning item 可能有多个 part，
                // 且签名 carrier 稍后才随 output_item.done 到达。块边界在 item 完成时发射。
            }
            "response.output_item.added" => {
                let Some(item) = value.get("item").and_then(Value::as_object) else {
                    return Ok(out);
                };
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                self.emit_output_item_event(
                    report_context,
                    &mut out,
                    value,
                    item,
                    output_index,
                    false,
                )?;
            }
            "response.custom_tool_call_input.delta" => {
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if delta.is_empty() {
                    return Ok(out);
                }
                self.ensure_started(report_context, &mut out);
                let key = value
                    .get("item_id")
                    .or_else(|| value.get("call_id"))
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let index = self.tool_index_for_key(key, output_index);
                let state = self.tool_calls.entry(index).or_default();
                if state.name.is_empty() {
                    state.name = value
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("custom_tool")
                        .to_string();
                }
                if !self.terminal_only {
                    state.arguments.push_str(delta);
                }
                self.emit_ready_tool_call(report_context, &mut out, index);
            }
            "response.custom_tool_call_input.done" => {
                let input = value
                    .get("input")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.ensure_started(report_context, &mut out);
                let key = value
                    .get("item_id")
                    .or_else(|| value.get("call_id"))
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let index = self.tool_index_for_key(key, output_index);
                let state = self.tool_calls.entry(index).or_default();
                if state.name.is_empty() {
                    state.name = value
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("custom_tool")
                        .to_string();
                }
                if !self.terminal_only {
                    let arguments = tool_arguments_from_maybe_json_string(
                        Some(&Value::String(input.to_string())),
                        "input",
                    );
                    Self::merge_tool_call_arguments(state, &arguments);
                }
                self.emit_ready_tool_call(report_context, &mut out, index);
            }
            "response.function_call_arguments.delta" => {
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if delta.is_empty() {
                    return Ok(out);
                }
                self.ensure_started(report_context, &mut out);
                let key = value
                    .get("item_id")
                    .or_else(|| value.get("call_id"))
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let index = self.tool_index_for_key(key, output_index);
                let state = self.tool_calls.entry(index).or_default();
                if let Some(call_id) = value.get("call_id").and_then(Value::as_str) {
                    state.call_id = call_id.to_string();
                }
                if !self.terminal_only {
                    state.arguments.push_str(delta);
                }
                if !agent_bridge_stream_enabled(report_context) {
                    self.emit_ready_function_call(report_context, &mut out, index);
                }
            }
            "response.function_call_arguments.done" => {
                let nested_item = value.get("item").and_then(Value::as_object);
                let arguments = value
                    .get("arguments")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        nested_item
                            .and_then(|item| item.get("arguments"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default();
                self.ensure_started(report_context, &mut out);
                let key = value
                    .get("item_id")
                    .or_else(|| value.get("call_id"))
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        nested_item
                            .and_then(|item| item.get("call_id").or_else(|| item.get("id")))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                    });
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let index = self.tool_index_for_key(key, output_index);
                let incoming_name = value.get("name").and_then(Value::as_str).or_else(|| {
                    nested_item
                        .and_then(|item| item.get("name"))
                        .and_then(Value::as_str)
                });
                let namespace = value
                    .get("namespace")
                    .or_else(|| nested_item.and_then(|item| item.get("namespace")));
                let existing_chat_name =
                    self.tool_calls.get(&index).map(|state| state.name.as_str());
                let incoming_chat_name = match Self::resolve_function_call_chat_name(
                    report_context,
                    namespace,
                    incoming_name,
                    existing_chat_name,
                ) {
                    Ok(name) => name,
                    Err(()) => {
                        out.push(self.unknown_frame(report_context, value.clone()));
                        return Ok(out);
                    }
                };
                let state = self.tool_calls.entry(index).or_default();
                state.call_id = value
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        nested_item
                            .and_then(|item| item.get("call_id"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or(state.call_id.as_str())
                    .to_string();
                if let Some(name) = incoming_chat_name {
                    state.name = name;
                }
                if !self.terminal_only {
                    Self::merge_tool_call_arguments(state, arguments);
                }
                if !agent_bridge_stream_enabled(report_context) {
                    self.emit_ready_function_call(report_context, &mut out, index);
                }
            }
            "response.function_call_output.delta" | "response.function_call_output.done" => {
                let tool_use_id = value
                    .get("call_id")
                    .or_else(|| value.get("tool_call_id"))
                    .or_else(|| value.get("item_id"))
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("call_auto_0")
                    .to_string();
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let index = self.tool_index_for_key(
                    Some(format!("function_call_output:{tool_use_id}")),
                    output_index,
                );
                let content = self.tool_result_content(
                    value
                        .get("delta")
                        .or_else(|| value.get("output"))
                        .or_else(|| value.get("content")),
                );
                let name = value
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map(ToOwned::to_owned);
                self.emit_missing_tool_result(
                    report_context,
                    &mut out,
                    index,
                    tool_use_id,
                    name,
                    &content,
                );
            }
            event_type if openai_responses_hosted_tool_output_item_type(event_type).is_some() => {
                let item_type = openai_responses_hosted_tool_output_item_type(event_type)
                    .expect("guarded by is_some");
                let tool_use_id = value
                    .get("call_id")
                    .or_else(|| value.get("tool_call_id"))
                    .or_else(|| value.get("item_id"))
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("call_auto_0")
                    .to_string();
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let index = self
                    .tool_index_for_key(Some(format!("{item_type}:{tool_use_id}")), output_index);
                let content = self.tool_result_content(
                    value
                        .get("delta")
                        .or_else(|| value.get("output"))
                        .or_else(|| value.get("content")),
                );
                let name = openai_responses_hosted_tool_output_name(item_type)
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        value
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .map(ToOwned::to_owned)
                    });
                self.emit_missing_tool_result(
                    report_context,
                    &mut out,
                    index,
                    tool_use_id,
                    name,
                    &content,
                );
            }
            "response.output_item.done" => {
                let Some(item) = value.get("item").and_then(Value::as_object) else {
                    return Ok(out);
                };
                if agent_bridge_stream_enabled(report_context) {
                    validate_agent_bridge_stream_function_call(item)?;
                }
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                self.emit_output_item_event(
                    report_context,
                    &mut out,
                    value,
                    item,
                    output_index,
                    true,
                )?;
            }
            "response.aether_reasoning_fallback" if agent_bridge_stream_enabled(report_context) => {
                let Some(signature) = value.get("signature").and_then(Value::as_str) else {
                    return Ok(out);
                };
                if signature.is_empty() {
                    return Ok(out);
                }
                self.ensure_started(report_context, &mut out);
                let (id, model) = self.identity(report_context);
                out.push(CanonicalStreamFrame {
                    id,
                    model,
                    event: CanonicalStreamEvent::ReasoningSignature(signature.to_string()),
                });
            }
            "response.incomplete" => {
                let Some(response) = value.get("response").and_then(Value::as_object) else {
                    return Ok(out);
                };
                if agent_bridge_stream_enabled(report_context) {
                    for item in response
                        .get("output")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_object)
                    {
                        validate_agent_bridge_stream_function_call(item)?;
                    }
                }
                self.ensure_started(report_context, &mut out);
                let (id, model) = self.identity(report_context);
                self.emit_response_output_items(report_context, &mut out, response)?;
                self.emit_agent_bridge_reasoning_fallbacks(report_context, &mut out, value);

                self.flush_unstarted_tool_calls(&id, &model, &mut out);
                out.push(CanonicalStreamFrame {
                    id,
                    model,
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some(openai_responses_incomplete_finish_reason(value)),
                        usage: canonical_usage_from_openai_usage(response.get("usage")),
                    },
                });
                self.finished = true;
            }
            "keepalive" | "ping" => {}
            event_type if openai_responses_stream_event_is_known_noop(event_type) => {
                self.ensure_started(report_context, &mut out);
            }
            event_type if openai_stream_payload_is_terminal_error(value) => {
                self.finished = true;
                let mut payload = value.clone();
                if event_type != "response.failed"
                    && event_type != "response.incomplete"
                    && event_type != "error"
                {
                    payload = openai_stream_terminal_error_body(value).unwrap_or(payload);
                    if let Some(object) = payload.as_object_mut() {
                        object.insert(
                            "type".to_string(),
                            Value::String("response.failed".to_string()),
                        );
                    }
                }
                out.push(self.unknown_frame(report_context, payload));
            }
            "response.completed" | "response.done" => {
                let Some(response) = value.get("response").and_then(Value::as_object) else {
                    return Ok(out);
                };
                if agent_bridge_stream_enabled(report_context) {
                    for item in response
                        .get("output")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_object)
                    {
                        validate_agent_bridge_stream_function_call(item)?;
                    }
                }
                self.ensure_started(report_context, &mut out);
                let (id, model) = self.identity(report_context);
                self.emit_response_output_items(report_context, &mut out, response)?;
                self.emit_agent_bridge_reasoning_fallbacks(report_context, &mut out, value);

                let finish_reason = if self.tool_calls.is_empty() {
                    Some("stop".to_string())
                } else {
                    Some("tool_calls".to_string())
                };
                self.flush_unstarted_tool_calls(&id, &model, &mut out);
                out.push(CanonicalStreamFrame {
                    id,
                    model,
                    event: CanonicalStreamEvent::Finish {
                        finish_reason,
                        usage: canonical_usage_from_openai_usage(response.get("usage")),
                    },
                });
                self.finished = true;
            }
            _ => {
                out.push(self.unknown_frame(report_context, value.clone()));
            }
        }

        Ok(out)
    }

    /// 终态仍未取得函数名的调用：canonical 保留空名补发 start 与剩余参数，
    /// 不再静默丢弃；由目标客户端 emitter 在终态统一决定拒绝或透传。
    fn flush_unstarted_tool_calls(
        &mut self,
        id: &str,
        model: &str,
        out: &mut Vec<CanonicalStreamFrame>,
    ) {
        if self.terminal_only {
            return;
        }
        for (index, state) in &mut self.tool_calls {
            if state.started_emitted {
                continue;
            }
            out.push(CanonicalStreamFrame {
                id: id.to_string(),
                model: model.to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: *index,
                    call_id: if state.call_id.is_empty() {
                        build_generated_tool_call_id(*index)
                    } else {
                        state.call_id.clone()
                    },
                    name: state.name.clone(),
                },
            });
            state.started_emitted = true;
            if state.emitted_arguments_len > state.arguments.len() {
                state.emitted_arguments_len = 0;
            }
            let pending = state
                .arguments
                .get(state.emitted_arguments_len..)
                .unwrap_or_default()
                .to_string();
            if pending.is_empty() {
                continue;
            }
            state.emitted_arguments_len = state.arguments.len();
            out.push(CanonicalStreamFrame {
                id: id.to_string(),
                model: model.to_string(),
                event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                    index: *index,
                    arguments: pending,
                },
            });
        }
    }

    pub fn finish(
        &mut self,
        report_context: &Value,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        if !self.started || self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        let (id, model) = self.identity(report_context);
        let finish_reason = if self.tool_calls.is_empty() {
            Some("stop".to_string())
        } else {
            Some("tool_calls".to_string())
        };
        let mut out = Vec::new();
        self.flush_unstarted_tool_calls(&id, &model, &mut out);
        out.push(CanonicalStreamFrame {
            id,
            model,
            event: CanonicalStreamEvent::Finish {
                finish_reason,
                usage: None,
            },
        });
        Ok(out)
    }
}

/// Reads a Responses reasoning item's raw chain-of-thought.
///
/// Raw thinking lives on `content` (`reasoning_text` parts); `summary` is the
/// summarised view and is only consulted when `content` carries nothing, so
/// items produced by other Aether versions still yield their thinking.
fn reasoning_item_text(item: &Map<String, Value>) -> String {
    let mut text = reasoning_item_parts_text(item.get("content"), "reasoning_text");
    if text.is_empty() {
        text = reasoning_item_parts_text(item.get("summary"), "summary_text");
    }
    text
}

fn reasoning_item_parts_text(raw: Option<&Value>, expected_type: &str) -> String {
    raw.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|part| part.get("type").and_then(Value::as_str) == Some(expected_type))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<String>()
}

#[derive(Default)]
pub struct OpenAIChatClientEmitter {
    response_id: Option<String>,
    model: Option<String>,
    actual_service_tier: Option<String>,
    started: bool,
    finished: bool,
    next_tool_call_index: usize,
    tool_call_index_by_canonical: BTreeMap<usize, usize>,
    /// 上一 reasoning 段已结束，分隔符延迟到下一段 reasoning 文本时再补发，
    /// 避免 reasoning-only 输出留下尾随空行。
    reasoning_separator_pending: bool,
    /// 当前 reasoning 段是否已发射过文本；空段不产生分隔符。
    reasoning_content_emitted: bool,
}

#[derive(Clone, Default)]
/// 记录一个 Responses 客户端工具调用及其签名 carrier 的输出位置。
struct OpenAIResponsesClientToolState {
    call_id: String,
    name: String,
    namespace: Option<String>,
    arguments: String,
    /// 编码后的 Gemini 工具签名 carrier；只用于跨格式 Responses 输出。
    thought_signature_carrier: Option<String>,
    /// carrier 对应的 Responses output_index，用于完成快照保持事件顺序。
    thought_signature_output_index: Option<usize>,
    output_index: Option<usize>,
    web_search: bool,
    /// Responses 客户端原始工具身份（namespace/custom/tool_search）。
    restore: Option<ResponsesToolRestore>,
}

impl OpenAIResponsesClientToolState {
    fn custom_input(&self, namespaced: bool) -> Option<String> {
        if !namespaced {
            return custom_tool_input_from_arguments(
                &parse_tool_arguments_value(&self.arguments),
                false,
            )
            .or_else(|| Some(self.arguments.clone()));
        }
        let arguments = serde_json::from_str::<Value>(&self.arguments).ok()?;
        custom_tool_input_from_arguments(&arguments, true)
    }
}

#[derive(Clone, Default)]
struct OpenAIResponsesClientToolResultState {
    tool_use_id: String,
    name: Option<String>,
    content: String,
    output_index: Option<usize>,
    item_started: bool,
}

fn parse_tool_arguments_value(arguments: &str) -> Value {
    serde_json::from_str::<Value>(arguments)
        .unwrap_or_else(|_| Value::String(arguments.to_string()))
}

fn web_search_query_from_arguments(arguments: &str) -> String {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|value| {
            value
                .get("query")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| value.as_str().map(ToOwned::to_owned))
        })
        .unwrap_or_default()
}

#[derive(Default)]
pub struct OpenAIResponsesClientEmitter {
    response_id: Option<String>,
    model: Option<String>,
    actual_service_tier: Option<String>,
    created_at: Option<i64>,
    message_item_id: Option<String>,
    reasoning_item_id: Option<String>,
    /// 规范流来源是否为 Claude；只有 Claude 签名才编码为 Aether carrier。
    claude_reasoning_source: bool,
    started: bool,
    finished: bool,
    sequence_number: u64,
    next_output_index: usize,
    reasoning_item_started: bool,
    reasoning_part_started: bool,
    reasoning_output_index: Option<usize>,
    /// 已关闭的 reasoning 输出项，按 output_index 排序后进入终态快照。
    reasoning_items: BTreeMap<usize, Value>,
    /// 已关闭的 assistant message 输出项；被工具/reasoning 打断的文本独立成项。
    message_items: BTreeMap<usize, Value>,
    /// 当前 thinking 块的签名增量；同一块的多次 delta 原样拼接。
    reasoning_signature: String,
    text_item_started: bool,
    text_part_started: bool,
    message_output_index: Option<usize>,
    /// Citations projected onto the answer text, kept on the finished message
    /// item so non-incremental clients see them too.
    annotations: Vec<Value>,
    text: String,
    reasoning: String,
    reasoning_part: String,
    reasoning_summary_parts: Vec<String>,
    tool_calls: BTreeMap<usize, OpenAIResponsesClientToolState>,
    tool_results: BTreeMap<usize, OpenAIResponsesClientToolResultState>,
    image_generation_items: BTreeMap<usize, Value>,
    opaque_output_items: BTreeMap<usize, Value>,
    opaque_output_indexes: BTreeMap<String, usize>,
    completed_history_response: Option<Value>,
    namespace_tool_aliases: NamespaceToolAliases,
    /// 续接请求的上一响应工具身份是否不可用；为 true 时严格流式路径必须 fail closed。
    namespace_tool_identity_unavailable: bool,
    /// 失败前已观察到的 usage（来自流式 usage 事件）；失败终态必须保留。
    known_usage: Option<CanonicalUsage>,
}

impl OpenAIChatClientEmitter {
    pub(crate) fn set_actual_service_tier(&mut self, value: Option<&str>) {
        if value.is_some_and(|value| {
            self.actual_service_tier
                .as_deref()
                .is_some_and(|current| current.eq_ignore_ascii_case(value.trim()))
        }) {
            return;
        }
        if let Some(value) = normalize_openai_service_tier(value) {
            self.actual_service_tier = Some(value);
        }
    }

    fn encode_chunk(&self, mut chunk: Value) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if let (Some(service_tier), Some(object)) =
            (self.actual_service_tier.as_ref(), chunk.as_object_mut())
        {
            object.insert(
                "service_tier".to_string(),
                Value::String(service_tier.clone()),
            );
        }
        encode_json_sse(None, &chunk)
    }

    fn update_identity(&mut self, frame: &CanonicalStreamFrame) {
        self.response_id = Some(frame.id.clone());
        self.model = Some(frame.model.clone());
    }

    fn ensure_started(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.started {
            return Ok(Vec::new());
        }
        self.started = true;
        self.encode_chunk(build_openai_chat_role_chunk(
            self.response_id
                .as_deref()
                .unwrap_or("chatcmpl-local-stream"),
            self.model.as_deref().unwrap_or("unknown"),
        ))
    }

    fn chat_tool_call_index(&mut self, canonical_index: usize) -> usize {
        if let Some(index) = self.tool_call_index_by_canonical.get(&canonical_index) {
            return *index;
        }
        let index = self.next_tool_call_index;
        self.next_tool_call_index += 1;
        self.tool_call_index_by_canonical
            .insert(canonical_index, index);
        index
    }

    /// 将规范帧写为 Chat SSE；Gemini 工具签名无 Chat 等价字段，故不输出。
    pub fn emit(&mut self, frame: CanonicalStreamFrame) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        self.update_identity(&frame);
        match frame.event {
            CanonicalStreamEvent::Start => self.ensure_started(),
            CanonicalStreamEvent::TextDelta(text) => {
                let mut out = self.ensure_started()?;
                out.extend(
                    self.encode_chunk(build_openai_chat_chunk(
                        self.response_id
                            .as_deref()
                            .unwrap_or("chatcmpl-local-stream"),
                        self.model.as_deref().unwrap_or("unknown"),
                        text,
                        None,
                        None,
                    ))?,
                );
                Ok(out)
            }
            CanonicalStreamEvent::ReasoningDelta(text) => {
                let mut out = self.ensure_started()?;
                if self.reasoning_separator_pending {
                    // 只有确实存在下一段 reasoning 文本时才补分隔符，避免尾随 "\n\n"。
                    self.reasoning_separator_pending = false;
                    out.extend(self.encode_chunk(json!({
                        "id": self.response_id
                            .as_deref()
                            .unwrap_or("chatcmpl-local-stream"),
                        "object": "chat.completion.chunk",
                        "model": self.model.as_deref().unwrap_or("unknown"),
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "reasoning_content": "\n\n",
                            },
                            "finish_reason": Value::Null
                        }]
                    }))?);
                }
                self.reasoning_content_emitted = true;
                out.extend(self.encode_chunk(json!({
                    "id": self.response_id
                        .as_deref()
                        .unwrap_or("chatcmpl-local-stream"),
                    "object": "chat.completion.chunk",
                    "model": self.model.as_deref().unwrap_or("unknown"),
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "reasoning_content": text,
                        },
                        "finish_reason": Value::Null
                    }]
                }))?);
                Ok(out)
            }
            CanonicalStreamEvent::ReasoningSummaryDone => {
                // CPA strategy: 段落之间用 "\n\n" 分隔，但延迟到下一段 reasoning
                // 文本到达时才发射；空段和 reasoning-only 结尾都不产生多余分隔符。
                self.reasoning_separator_pending |= self.reasoning_content_emitted;
                self.reasoning_content_emitted = false;
                Ok(Vec::new())
            }
            CanonicalStreamEvent::Citations(citations) => {
                let annotations = canonical_citations_to_openai_annotations(&citations);
                if annotations.is_empty() {
                    return Ok(Vec::new());
                }
                let mut out = self.ensure_started()?;
                out.extend(self.encode_chunk(json!({
                    "id": self.response_id
                        .as_deref()
                        .unwrap_or("chatcmpl-local-stream"),
                    "object": "chat.completion.chunk",
                    "model": self.model.as_deref().unwrap_or("unknown"),
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "annotations": annotations,
                        },
                        "finish_reason": Value::Null
                    }]
                }))?);
                Ok(out)
            }
            CanonicalStreamEvent::ReasoningSignature(_) => Ok(Vec::new()),
            CanonicalStreamEvent::ReasoningRedacted(_) => Ok(Vec::new()),
            CanonicalStreamEvent::ContentPart(part) => {
                let placeholder = openai_stream_placeholder_for_content_part(&part);
                let mut out = self.ensure_started()?;
                out.extend(
                    self.encode_chunk(build_openai_chat_chunk(
                        self.response_id
                            .as_deref()
                            .unwrap_or("chatcmpl-local-stream"),
                        self.model.as_deref().unwrap_or("unknown"),
                        placeholder,
                        None,
                        None,
                    ))?,
                );
                Ok(out)
            }
            CanonicalStreamEvent::ImageGenerationCall { item, .. } => {
                let Some(part) = content_part_from_openai_image_generation_item(&item) else {
                    return Ok(Vec::new());
                };
                let placeholder = openai_stream_placeholder_for_content_part(&part);
                let mut out = self.ensure_started()?;
                out.extend(
                    self.encode_chunk(build_openai_chat_chunk(
                        self.response_id
                            .as_deref()
                            .unwrap_or("chatcmpl-local-stream"),
                        self.model.as_deref().unwrap_or("unknown"),
                        placeholder,
                        None,
                        None,
                    ))?,
                );
                Ok(out)
            }
            CanonicalStreamEvent::OpenAiResponsesOutputItem { .. } => {
                Err(AiSurfaceFinalizeError::new(
                    "OpenAI Responses output items cannot be converted losslessly to OpenAI Chat",
                ))
            }
            CanonicalStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let mut out = self.ensure_started()?;
                let chat_index = self.chat_tool_call_index(index);
                out.extend(
                    self.encode_chunk(build_openai_chat_chunk(
                        self.response_id
                            .as_deref()
                            .unwrap_or("chatcmpl-local-stream"),
                        self.model.as_deref().unwrap_or("unknown"),
                        String::new(),
                        Some(vec![json!({
                            "index": chat_index,
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": "",
                            }
                        })]),
                        None,
                    ))?,
                );
                Ok(out)
            }
            CanonicalStreamEvent::ToolCallSignature { .. } => Ok(Vec::new()),
            CanonicalStreamEvent::ToolCallArgumentsDelta { index, arguments } => {
                let mut out = self.ensure_started()?;
                let chat_index = self.chat_tool_call_index(index);
                out.extend(self.encode_chunk(json!({
                    "id": self.response_id
                        .as_deref()
                        .unwrap_or("chatcmpl-local-stream"),
                    "object": "chat.completion.chunk",
                    "model": self.model.as_deref().unwrap_or("unknown"),
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": chat_index,
                                "function": {
                                    "arguments": arguments,
                                }
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                }))?);
                Ok(out)
            }
            CanonicalStreamEvent::ToolResultDelta {
                index: _,
                tool_use_id,
                name,
                content,
            } => {
                let mut out = self.ensure_started()?;
                let mut delta = Map::new();
                delta.insert("role".to_string(), Value::String("tool".to_string()));
                delta.insert("tool_call_id".to_string(), Value::String(tool_use_id));
                if let Some(name) = name.filter(|value| !value.trim().is_empty()) {
                    delta.insert("name".to_string(), Value::String(name));
                }
                delta.insert("content".to_string(), Value::String(content));
                out.extend(self.encode_chunk(json!({
                    "id": self.response_id
                        .as_deref()
                        .unwrap_or("chatcmpl-local-stream"),
                    "object": "chat.completion.chunk",
                    "model": self.model.as_deref().unwrap_or("unknown"),
                    "choices": [{
                        "index": 0,
                        "delta": Value::Object(delta),
                        "finish_reason": Value::Null
                    }]
                }))?);
                Ok(out)
            }
            CanonicalStreamEvent::UnknownEvent(payload)
                if openai_stream_terminal_error_body(&payload).is_some() =>
            {
                self.finished = true;
                let error_body = openai_stream_terminal_error_body(&payload).unwrap_or(payload);
                encode_json_sse(None, &error_body)
            }
            CanonicalStreamEvent::UnknownEvent(_) => Ok(Vec::new()),
            CanonicalStreamEvent::Finish {
                finish_reason,
                usage,
            } => {
                if self.finished {
                    return Ok(Vec::new());
                }
                let mut out = self.ensure_started()?;
                out.extend(
                    self.encode_chunk(build_openai_chat_finish_chunk(
                        self.response_id
                            .as_deref()
                            .unwrap_or("chatcmpl-local-stream"),
                        self.model.as_deref().unwrap_or("unknown"),
                        finish_reason.as_deref(),
                    ))?,
                );
                if let Some(usage) = usage {
                    out.extend(
                        self.encode_chunk(build_openai_chat_usage_chunk_from_usage(
                            self.response_id
                                .as_deref()
                                .unwrap_or("chatcmpl-local-stream"),
                            self.model.as_deref().unwrap_or("unknown"),
                            &usage,
                        ))?,
                    );
                }
                out.extend(encode_done_sse());
                self.finished = true;
                Ok(out)
            }
        }
    }

    pub fn finish(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if !self.started || self.finished {
            return Ok(Vec::new());
        }
        let out = self.encode_chunk(build_openai_chat_finish_chunk(
            self.response_id
                .as_deref()
                .unwrap_or("chatcmpl-local-stream"),
            self.model.as_deref().unwrap_or("unknown"),
            None,
        ))?;
        self.finished = true;
        let mut bytes = out;
        bytes.extend(encode_done_sse());
        Ok(bytes)
    }
}

impl OpenAIResponsesClientEmitter {
    pub(crate) fn with_report_context(report_context: &Value) -> Self {
        // 仅 Claude 来源的 ReasoningSignature 属于 Anthropic 签名；Gemini 的
        // thoughtSignature 必须继续按原有语义丢弃，不能借道 Claude carrier。
        let provider_format = report_context
            .get("provider_stream_event_api_format")
            .or_else(|| report_context.get("provider_stream_api_format"))
            .or_else(|| report_context.get("provider_api_format"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let namespace_tool_aliases = NamespaceToolAliases::try_from_report_context(report_context);
        Self {
            claude_reasoning_source: format_is_claude_messages(&provider_format),
            namespace_tool_identity_unavailable: namespace_tool_aliases.is_err(),
            namespace_tool_aliases: namespace_tool_aliases.unwrap_or_default(),
            ..Self::default()
        }
    }

    pub(crate) fn set_actual_service_tier(&mut self, value: Option<&str>) {
        if value.is_some_and(|value| {
            self.actual_service_tier
                .as_deref()
                .is_some_and(|current| current.eq_ignore_ascii_case(value.trim()))
        }) {
            return;
        }
        if let Some(value) = normalize_openai_service_tier(value) {
            self.actual_service_tier = Some(value);
        }
    }

    /// 记录失败前已观察到的 usage；后续更完整的值覆盖旧值。
    pub(crate) fn set_known_usage(&mut self, usage: Option<&CanonicalUsage>) {
        let Some(usage) = usage else {
            return;
        };
        if self.known_usage.as_ref() == Some(usage) {
            return;
        }
        self.known_usage = Some(usage.clone());
    }

    fn failure_usage(&self, body: &Value) -> CanonicalUsage {
        body.get("response")
            .and_then(|response| response.get("usage"))
            .or_else(|| body.get("usage"))
            .and_then(|usage| canonical_usage_from_openai_usage(Some(usage)))
            .or_else(|| self.known_usage.clone())
            .unwrap_or_default()
    }

    /// 失败载荷自带身份时补全尚未确立的字段，不覆盖已累积的稳定身份。
    fn absorb_failure_identity(&mut self, hints: &Map<String, Value>) {
        if self.response_id.is_none() {
            if let Some(id) = hints
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                self.response_id = Some(id.to_string());
            }
        }
        if self.model.is_none() {
            if let Some(model) = hints
                .get("model")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                self.model = Some(model.to_string());
            }
        }
        if self.created_at.is_none() {
            if let Some(created_at) = hints.get("created_at").and_then(Value::as_i64) {
                self.created_at = Some(created_at);
            }
        }
        if self.actual_service_tier.is_none() {
            self.set_actual_service_tier(hints.get("service_tier").and_then(Value::as_str));
        }
    }

    fn failed_response_from_payload(
        &self,
        error_body: &Value,
        payload: Option<&Map<String, Value>>,
    ) -> Result<Value, AiSurfaceFinalizeError> {
        let error = error_body
            .get("error")
            .cloned()
            .unwrap_or_else(|| json!({ "message": "Upstream stream ended with an error" }));
        let mut response = self.failed_response(self.failure_usage(error_body), error)?;
        if let Some(output) = payload
            .and_then(|payload| payload.get("output"))
            .filter(|output| output.as_array().is_some_and(|output| !output.is_empty()))
        {
            // 上游已提供权威的失败输出时原样保留（含其 item 状态）。
            response["output"] = output.clone();
        }
        Ok(response)
    }

    fn response_id(&self) -> &str {
        self.response_id.as_deref().unwrap_or("resp-local-stream")
    }

    pub(crate) fn completed_response_for_history(&self) -> Option<&Value> {
        self.completed_history_response.as_ref()
    }

    fn model(&self) -> &str {
        self.model.as_deref().unwrap_or("unknown")
    }

    fn message_item_id(&self) -> String {
        self.message_item_id.clone().unwrap_or_else(|| {
            openai_responses_message_item_id(
                self.response_id(),
                self.message_output_index.unwrap_or(0),
            )
        })
    }

    fn reasoning_item_id(&self) -> String {
        self.reasoning_item_id.clone().unwrap_or_else(|| {
            // 每个 reasoning 块拥有独立 output_index；ID 必须与之对应，
            // 否则多个块会共享同一个合成 item ID，回放时被按身份去重。
            openai_responses_synthetic_reasoning_item_id(
                self.response_id(),
                self.reasoning_output_index.unwrap_or(0),
            )
        })
    }

    fn tool_call_item_id(&self, index: usize) -> String {
        format!(
            "fc_{}_{}",
            self.response_id().trim_start_matches("resp_"),
            index
        )
    }

    fn ensure_message_item_id(&mut self) -> String {
        if self.message_item_id.is_none() {
            let output_index = self.message_output_index.unwrap_or(0);
            self.message_item_id = Some(openai_responses_message_item_id(
                self.response_id(),
                output_index,
            ));
        }
        self.message_item_id()
    }

    fn ensure_reasoning_item_id(&mut self) -> String {
        if self.reasoning_item_id.is_none() {
            let output_index = self.reasoning_output_index.unwrap_or(0);
            self.reasoning_item_id = Some(openai_responses_synthetic_reasoning_item_id(
                self.response_id(),
                output_index,
            ));
        }
        self.reasoning_item_id()
    }

    fn in_progress_response(&self) -> Value {
        let mut response = json!({
            "id": self.response_id(),
            "object": "response",
            "model": self.model(),
            "status": "in_progress",
            "output": [],
        });
        if let (Some(created_at), Some(response_object)) =
            (self.created_at, response.as_object_mut())
        {
            response_object.insert("created_at".to_string(), Value::from(created_at));
        }
        if let (Some(service_tier), Some(response_object)) =
            (self.actual_service_tier.as_ref(), response.as_object_mut())
        {
            response_object.insert(
                "service_tier".to_string(),
                Value::String(service_tier.clone()),
            );
        }
        response
    }

    fn ensure_created_at(&mut self) -> i64 {
        if let Some(created_at) = self.created_at {
            return created_at;
        }
        let created_at = openai_responses_current_timestamp();
        self.created_at = Some(created_at);
        created_at
    }

    fn allocate_output_index(&mut self) -> usize {
        let output_index = self.next_output_index;
        self.next_output_index += 1;
        output_index
    }

    fn next_sequence_number(&mut self) -> u64 {
        self.sequence_number += 1;
        self.sequence_number
    }

    fn encode_response_event(
        &mut self,
        event: &str,
        mut payload: Value,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "sequence_number".to_string(),
                Value::from(self.next_sequence_number()),
            );
        }
        encode_json_sse(Some(event), &payload)
    }

    fn update_identity(&mut self, frame: &CanonicalStreamFrame) {
        self.response_id = Some(frame.id.clone().replace("chatcmpl", "resp"));
        self.model = Some(frame.model.clone());
    }

    fn ensure_started(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.started {
            return Ok(Vec::new());
        }
        self.ensure_created_at();
        self.started = true;
        let mut out = self.encode_response_event(
            "response.created",
            json!({
                "type": "response.created",
                "response": self.in_progress_response(),
            }),
        )?;
        out.extend(self.encode_response_event(
            "response.in_progress",
            json!({
                "type": "response.in_progress",
                "response": self.in_progress_response(),
            }),
        )?);
        Ok(out)
    }

    fn ensure_reasoning_output_index(&mut self) -> usize {
        if let Some(output_index) = self.reasoning_output_index {
            return output_index;
        }
        let output_index = self.allocate_output_index();
        self.reasoning_output_index = Some(output_index);
        output_index
    }

    fn current_reasoning_summary_index(&self) -> usize {
        self.reasoning_summary_parts.len()
    }

    fn reasoning_texts(&self) -> Vec<String> {
        let mut parts = self.reasoning_summary_parts.clone();
        if self.reasoning_part_started && !self.reasoning_part.is_empty() {
            parts.push(self.reasoning_part.clone());
        }
        if parts.is_empty() && !self.reasoning.trim().is_empty() {
            parts.push(self.reasoning.clone());
        }
        parts
    }

    /// 编码当前 thinking 块的 Aether carrier；仅 Claude 来源且确有签名时存在。
    /// 超限签名必须 fail closed，不能静默丢弃后继续输出成功终态。
    fn reasoning_carrier(&self) -> Result<Option<String>, AiSurfaceFinalizeError> {
        if !self.claude_reasoning_source || self.reasoning_signature.trim().is_empty() {
            return Ok(None);
        }
        encode_claude_reasoning_signature_carrier(self.reasoning_signature.as_str())
            .map(Some)
            .ok_or_else(|| {
                AiSurfaceFinalizeError::new(
                    "Claude thinking signature exceeds the Aether carrier bound",
                )
            })
    }

    fn reasoning_item_value_with_status(
        &self,
        status: &str,
    ) -> Result<Value, AiSurfaceFinalizeError> {
        let content = openai_responses_reasoning_text_parts(self.reasoning_texts());
        let mut item = json!({
            "type": "reasoning",
            "id": self.reasoning_item_id(),
            "status": status,
            // Raw thinking goes on `content` only. Mirroring it onto `summary`
            // makes Codex (which renders both channels) print it twice.
            "summary": [],
            "content": content,
        });
        if let Some(carrier) = self.reasoning_carrier()? {
            item["encrypted_content"] = Value::String(carrier);
        }
        Ok(item)
    }

    fn reasoning_item_value(&self) -> Result<Value, AiSurfaceFinalizeError> {
        self.reasoning_item_value_with_status("completed")
    }

    /// 终态快照中的 reasoning 项：已关闭块加上尚未关闭的当前块。
    fn reasoning_output_items(
        &self,
        open_status: &str,
    ) -> Result<Vec<(usize, Value)>, AiSurfaceFinalizeError> {
        let mut items = self
            .reasoning_items
            .iter()
            .map(|(output_index, item)| (*output_index, item.clone()))
            .collect::<Vec<_>>();
        if self.reasoning_item_started {
            items.push((
                self.reasoning_output_index.unwrap_or(0),
                self.reasoning_item_value_with_status(open_status)?,
            ));
        }
        Ok(items)
    }

    /// 关闭当前 reasoning 项并记录其 output_index，使多个 thinking 块在终态中保持原顺序。
    fn close_reasoning_item(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if !self.reasoning_item_started {
            return Ok(Vec::new());
        }
        let output_index = self.reasoning_output_index.unwrap_or(0);
        let item_id = self.reasoning_item_id();
        let mut out = Vec::new();
        if self.reasoning_part_started {
            let part_index = self.current_reasoning_summary_index();
            let part_text = self.reasoning_part.clone();
            out.extend(self.encode_reasoning_text_done_events(
                &item_id,
                output_index,
                part_index,
                part_text.as_str(),
            )?);
            self.reasoning_summary_parts.push(part_text);
            self.reasoning_part.clear();
            self.reasoning_part_started = false;
        }
        let item = self.reasoning_item_value()?;
        out.extend(self.encode_response_event(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "response_id": self.response_id(),
                "output_index": output_index,
                "item": item,
            }),
        )?);
        self.reasoning_items.insert(output_index, item);
        self.reset_reasoning_block();
        Ok(out)
    }

    fn reset_reasoning_block(&mut self) {
        self.reasoning_item_started = false;
        self.reasoning_part_started = false;
        self.reasoning_output_index = None;
        self.reasoning_item_id = None;
        self.reasoning.clear();
        self.reasoning_part.clear();
        self.reasoning_summary_parts.clear();
        self.reasoning_signature.clear();
    }

    /// 立即产出一个完整的 redacted_thinking reasoning 项（无文本、只有 Aether carrier）。
    fn emit_redacted_reasoning_item(
        &mut self,
        data: &str,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let Some(carrier) = encode_claude_redacted_thinking_carrier(data) else {
            return Err(AiSurfaceFinalizeError::new(
                "Claude redacted thinking block exceeds the Aether carrier bound",
            ));
        };
        let mut out = self.close_reasoning_item()?;
        out.extend(self.close_text_item()?);
        out.extend(self.ensure_started()?);
        let output_index = self.allocate_output_index();
        let item = json!({
            "type": "reasoning",
            "id": openai_responses_synthetic_reasoning_item_id(self.response_id(), output_index),
            "status": "completed",
            "summary": [],
            "encrypted_content": carrier,
        });
        out.extend(self.encode_response_event(
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "response_id": self.response_id(),
                "output_index": output_index,
                "item": item,
            }),
        )?);
        out.extend(self.encode_response_event(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "response_id": self.response_id(),
                "output_index": output_index,
                "item": item,
            }),
        )?);
        self.reasoning_items.insert(output_index, item);
        Ok(out)
    }

    fn encode_reasoning_text_delta(
        &mut self,
        text: &str,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let item_id = self.reasoning_item_id();
        let output_index = self.reasoning_output_index.unwrap_or(0);
        let part_index = self.current_reasoning_summary_index();
        self.encode_response_event(
            "response.reasoning_text.delta",
            json!({
                "type": "response.reasoning_text.delta",
                "response_id": self.response_id(),
                "item_id": item_id,
                "output_index": output_index,
                "content_index": part_index,
                "delta": text,
            }),
        )
    }

    fn encode_reasoning_text_done_events(
        &mut self,
        item_id: &str,
        output_index: usize,
        part_index: usize,
        part_text: &str,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        self.encode_response_event(
            "response.reasoning_text.done",
            json!({
                "type": "response.reasoning_text.done",
                "response_id": self.response_id(),
                "item_id": item_id,
                "output_index": output_index,
                "content_index": part_index,
                "text": part_text,
            }),
        )
    }

    fn message_item_value_with_status(&self, status: &str) -> Value {
        json!({
            "type": "message",
            "id": self.message_item_id(),
            "role": "assistant",
            "status": status,
            "content": [{
                "type": "output_text",
                "text": self.text.as_str(),
                "annotations": self.annotations.as_slice(),
            }],
        })
    }

    /// 终态快照中的 message 项：已关闭段加上仍在累积的当前段。
    fn message_output_items(&self, open_status: &str) -> Vec<(usize, Value)> {
        let mut items = self
            .message_items
            .iter()
            .map(|(output_index, item)| (*output_index, item.clone()))
            .collect::<Vec<_>>();
        if self.text_item_started {
            items.push((
                self.message_output_index.unwrap_or(0),
                self.message_item_value_with_status(open_status),
            ));
        }
        items
    }

    /// 关闭当前文本段；工具/reasoning 打断后再次输出文本会分配新的 message item，
    /// 从而保持 carrier 块与文本段的原始交错顺序。
    fn close_text_item(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if !self.text_item_started {
            return Ok(Vec::new());
        }
        let item_id = self.message_item_id();
        let output_index = self.message_output_index.unwrap_or(0);
        let mut out = Vec::new();
        if self.text_part_started {
            out.extend(self.encode_response_event(
                "response.output_text.done",
                json!({
                    "type": "response.output_text.done",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item_id": item_id.clone(),
                    "content_index": 0,
                    "text": self.text.as_str(),
                }),
            )?);
            out.extend(self.encode_response_event(
                "response.content_part.done",
                json!({
                    "type": "response.content_part.done",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item_id": item_id.clone(),
                    "content_index": 0,
                    "part": {
                        "type": "output_text",
                        "text": self.text.as_str(),
                        "annotations": self.annotations.as_slice(),
                    }
                }),
            )?);
        }
        let item = self.message_item_value_with_status("completed");
        out.extend(self.encode_response_event(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "response_id": self.response_id(),
                "output_index": output_index,
                "item": item,
            }),
        )?);
        self.message_items.insert(output_index, item);
        self.text_item_started = false;
        self.text_part_started = false;
        self.message_output_index = None;
        self.message_item_id = None;
        self.text.clear();
        self.annotations.clear();
        Ok(out)
    }

    fn ensure_message_output_index(&mut self) -> usize {
        if let Some(output_index) = self.message_output_index {
            return output_index;
        }
        let output_index = self.allocate_output_index();
        self.message_output_index = Some(output_index);
        output_index
    }

    fn ensure_tool_output_index(&mut self, index: usize) -> usize {
        if let Some(output_index) = self
            .tool_calls
            .get(&index)
            .and_then(|state| state.output_index)
        {
            return output_index;
        }
        let output_index = self.allocate_output_index();
        self.tool_calls.entry(index).or_default().output_index = Some(output_index);
        output_index
    }

    fn ensure_tool_result_output_index(&mut self, index: usize) -> usize {
        if let Some(output_index) = self
            .tool_results
            .get(&index)
            .and_then(|state| state.output_index)
        {
            return output_index;
        }
        let output_index = self.allocate_output_index();
        self.tool_results.entry(index).or_default().output_index = Some(output_index);
        output_index
    }

    fn ensure_image_generation_output_index(&mut self, index: usize) -> usize {
        self.next_output_index = self.next_output_index.max(index.saturating_add(1));
        index
    }

    fn ensure_reasoning_item_started(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let mut out = self.close_text_item()?;
        out.extend(self.ensure_started()?);
        let output_index = self.ensure_reasoning_output_index();
        let item_id = self.ensure_reasoning_item_id();
        if !self.reasoning_item_started {
            out.extend(self.encode_response_event(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item": {
                        "type": "reasoning",
                        "id": item_id.clone(),
                        "summary": [],
                        "content": [],
                    }
                }),
            )?);
            self.reasoning_item_started = true;
        }
        Ok(out)
    }

    fn ensure_text_item_started(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let mut out = self.ensure_started()?;
        let output_index = self.ensure_message_output_index();
        let item_id = self.ensure_message_item_id();
        if !self.text_item_started {
            out.extend(self.encode_response_event(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item": {
                        "type": "message",
                        "id": item_id.clone(),
                        "status": "in_progress",
                        "role": "assistant",
                        "content": [],
                    }
                }),
            )?);
            self.text_item_started = true;
        }
        if !self.text_part_started {
            out.extend(self.encode_response_event(
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item_id": item_id,
                    "content_index": 0,
                    "part": {
                        "type": "output_text",
                        "text": "",
                        "annotations": [],
                    }
                }),
            )?);
            self.text_part_started = true;
        }
        Ok(out)
    }

    fn finish_text_item(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        self.close_text_item()
    }

    fn finish_reasoning_item(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        self.close_reasoning_item()
    }

    fn finish_tool_items(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let mut out = Vec::new();
        let indices = self.tool_calls.keys().copied().collect::<Vec<_>>();
        for index in indices {
            let output_index = self.ensure_tool_output_index(index);
            let state = self.tool_calls.get(&index).cloned().unwrap_or_default();
            let call_id = if state.call_id.is_empty() {
                build_generated_tool_call_id(index)
            } else {
                state.call_id.clone()
            };
            let item_id = self.tool_call_item_id(index);
            let name = if state.name.is_empty() {
                "unknown".to_string()
            } else {
                state.name.clone()
            };
            if let Some(restore) = state.restore.as_ref() {
                if let Some((namespace, custom_name)) = restore.custom_text_identity() {
                    let input = state.custom_input(namespace.is_some()).ok_or_else(|| {
                        AiSurfaceFinalizeError::new("custom tool arguments require a string input")
                    })?;
                    out.extend(self.encode_response_event(
                        "response.custom_tool_call_input.delta",
                        json!({
                            "type": "response.custom_tool_call_input.delta",
                            "response_id": self.response_id(),
                            "output_index": output_index,
                            "item_id": item_id.clone(),
                            "call_id": call_id.clone(),
                            "name": custom_name,
                            "delta": input,
                        }),
                    )?);
                    out.extend(self.encode_response_event(
                        "response.custom_tool_call_input.done",
                        json!({
                            "type": "response.custom_tool_call_input.done",
                            "response_id": self.response_id(),
                            "output_index": output_index,
                            "item_id": item_id.clone(),
                            "call_id": call_id.clone(),
                            "name": custom_name,
                            "input": input,
                        }),
                    )?);
                    let mut item = json!({
                        "type": "custom_tool_call",
                        "id": item_id,
                        "call_id": call_id,
                        "name": custom_name,
                        "input": input,
                        "status": "completed",
                    });
                    if let (Some(namespace), Some(item)) = (namespace, item.as_object_mut()) {
                        item.insert(
                            "namespace".to_string(),
                            Value::String(namespace.to_string()),
                        );
                    }
                    out.extend(self.encode_response_event(
                        "response.output_item.done",
                        json!({
                            "type": "response.output_item.done",
                            "response_id": self.response_id(),
                            "output_index": output_index,
                            "item": item,
                        }),
                    )?);
                    continue;
                }
                if restore.is_client_tool_search() {
                    out.extend(self.encode_response_event(
                        "response.output_item.done",
                        json!({
                            "type": "response.output_item.done",
                            "response_id": self.response_id(),
                            "output_index": output_index,
                            "item": {
                                "type": "tool_search_call",
                                "id": item_id,
                                "call_id": call_id,
                                "execution": "client",
                                "arguments": tool_search_call_arguments(
                                    &parse_tool_arguments_value(state.arguments.as_str()),
                                ),
                                "status": "completed",
                            }
                        }),
                    )?);
                    continue;
                }
            }
            if state.web_search {
                out.extend(self.encode_response_event(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "response_id": self.response_id(),
                        "output_index": output_index,
                        "item": {
                            "type": "web_search_call",
                            "id": item_id,
                            "status": "completed",
                            "action": {
                                "type": "search",
                                "query": web_search_query_from_arguments(&state.arguments),
                            },
                        }
                    }),
                )?);
                continue;
            }
            out.extend(self.encode_response_event(
                "response.function_call_arguments.done",
                json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item_id": item_id.clone(),
                    "call_id": call_id.clone(),
                    "name": name,
                    "arguments": state.arguments.as_str(),
                }),
            )?);
            let mut completed_item = json!({
                "type": "function_call",
                "id": item_id.clone(),
                "call_id": call_id,
                "name": name,
                "arguments": state.arguments.as_str(),
                "status": "completed",
            });
            if let (Some(namespace), Some(item)) =
                (state.namespace.clone(), completed_item.as_object_mut())
            {
                item.insert("namespace".to_string(), Value::String(namespace));
            }
            out.extend(self.encode_response_event(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item": completed_item,
                }),
            )?);
        }
        Ok(out)
    }

    fn finish_tool_result_items(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let mut out = Vec::new();
        let indices = self.tool_results.keys().copied().collect::<Vec<_>>();
        for index in indices {
            let output_index = self.ensure_tool_result_output_index(index);
            let state = self.tool_results.get(&index).cloned().unwrap_or_default();
            let item_id = if state.tool_use_id.is_empty() {
                build_generated_tool_call_id(index)
            } else {
                state.tool_use_id.clone()
            };
            let mut item = Map::new();
            item.insert(
                "type".to_string(),
                Value::String("function_call_output".to_string()),
            );
            item.insert("id".to_string(), Value::String(format!("{item_id}_output")));
            item.insert("call_id".to_string(), Value::String(item_id));
            if let Some(name) = state
                .name
                .as_ref()
                .filter(|value| !value.trim().is_empty())
                .cloned()
            {
                item.insert("name".to_string(), Value::String(name));
            }
            item.insert("output".to_string(), Value::String(state.content.clone()));
            out.extend(self.encode_response_event(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "response_id": self.response_id(),
                    "output_index": output_index,
                    "item": Value::Object(item),
                }),
            )?);
        }
        Ok(out)
    }

    fn emit_image_generation_call_item(
        &mut self,
        index: usize,
        item: Value,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let mut out = self.ensure_started()?;
        let output_index = self.ensure_image_generation_output_index(index);
        let mut item = item.as_object().cloned().unwrap_or_default();
        item.insert(
            "type".to_string(),
            Value::String("image_generation_call".to_string()),
        );
        if !item.contains_key("id") {
            item.insert(
                "id".to_string(),
                Value::String(format!("{}_ig_{}", self.response_id(), output_index)),
            );
        }
        if !item.contains_key("status") {
            item.insert("status".to_string(), Value::String("completed".to_string()));
        }
        let item = Value::Object(item);
        self.image_generation_items
            .insert(output_index, item.clone());
        out.extend(self.encode_response_event(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "response_id": self.response_id(),
                "output_index": output_index,
                "item": item,
            }),
        )?);
        Ok(out)
    }

    /// 构造 Responses 终态快照，并按分配顺序合并签名 carrier、消息与工具调用。
    fn terminal_response(
        &self,
        usage: CanonicalUsage,
        status: &str,
        incomplete_reason: Option<&str>,
        error: Option<Value>,
    ) -> Result<Value, AiSurfaceFinalizeError> {
        let mut ordered_output = Vec::new();
        // 失败终态只标记未完成的 reasoning/工具项，绝不伪造成功完成。
        let item_status = if status == "failed" {
            "incomplete"
        } else {
            "completed"
        };
        ordered_output.extend(self.reasoning_output_items(item_status)?);
        ordered_output.extend(self.message_output_items(item_status));
        for (index, state) in &self.tool_calls {
            if let (Some(output_index), Some(carrier)) = (
                state.thought_signature_output_index,
                state.thought_signature_carrier.as_ref(),
            ) {
                ordered_output.push((
                    output_index,
                    json!({
                        "type": "reasoning",
                        "id": openai_responses_synthetic_reasoning_item_id(
                            self.response_id(),
                            output_index,
                        ),
                        "status": "completed",
                        "encrypted_content": carrier,
                        "summary": [],
                    }),
                ));
            }
            if let Some(output_index) = state.output_index {
                let call_id = if state.call_id.is_empty() {
                    build_generated_tool_call_id(*index)
                } else {
                    state.call_id.clone()
                };
                let item_id = self.tool_call_item_id(*index);
                if let Some(restore) = state.restore.as_ref() {
                    if let Some((namespace, custom_name)) = restore.custom_text_identity() {
                        // Failure snapshots retain unfinished input, without emitting a tool-done event.
                        let input = state
                            .custom_input(namespace.is_some())
                            .unwrap_or_else(|| state.arguments.clone());
                        let mut item = json!({
                            "type": "custom_tool_call",
                            "id": item_id,
                            "call_id": call_id,
                            "name": custom_name,
                            "input": input,
                            "status": item_status,
                        });
                        if let (Some(namespace), Some(item)) = (namespace, item.as_object_mut()) {
                            item.insert(
                                "namespace".to_string(),
                                Value::String(namespace.to_string()),
                            );
                        }
                        ordered_output.push((output_index, item));
                        continue;
                    }
                    if restore.is_client_tool_search() {
                        ordered_output.push((
                            output_index,
                            json!({
                                "type": "tool_search_call",
                                "id": item_id,
                                "call_id": call_id,
                                "execution": "client",
                                "arguments": tool_search_call_arguments(
                                    &parse_tool_arguments_value(state.arguments.as_str()),
                                ),
                                "status": item_status,
                            }),
                        ));
                        continue;
                    }
                }
                if state.web_search {
                    ordered_output.push((
                        output_index,
                        json!({
                            "type": "web_search_call",
                            "id": item_id,
                            // 失败终态不得把未完成的 hosted 搜索伪装成 completed。
                            "status": item_status,
                            "action": {
                                "type": "search",
                                "query": web_search_query_from_arguments(&state.arguments),
                            },
                        }),
                    ));
                    continue;
                }
                let mut item = json!({
                    "type": "function_call",
                    "id": item_id.clone(),
                    "call_id": call_id,
                    "name": if state.name.is_empty() {
                        "unknown".to_string()
                    } else {
                        state.name.clone()
                    },
                    "arguments": state.arguments.clone(),
                    "status": item_status,
                });
                if let (Some(namespace), Some(item)) =
                    (state.namespace.clone(), item.as_object_mut())
                {
                    item.insert("namespace".to_string(), Value::String(namespace));
                }
                ordered_output.push((output_index, item));
            }
        }
        for (index, state) in &self.tool_results {
            if let Some(output_index) = state.output_index {
                let item_id = if state.tool_use_id.is_empty() {
                    build_generated_tool_call_id(*index)
                } else {
                    state.tool_use_id.clone()
                };
                let mut item = Map::new();
                item.insert(
                    "type".to_string(),
                    Value::String("function_call_output".to_string()),
                );
                item.insert("id".to_string(), Value::String(format!("{item_id}_output")));
                item.insert("call_id".to_string(), Value::String(item_id));
                if let Some(name) = state
                    .name
                    .as_ref()
                    .filter(|value| !value.trim().is_empty())
                    .cloned()
                {
                    item.insert("name".to_string(), Value::String(name));
                }
                item.insert("output".to_string(), Value::String(state.content.clone()));
                ordered_output.push((output_index, Value::Object(item)));
            }
        }
        for (output_index, item) in &self.image_generation_items {
            ordered_output.push((*output_index, item.clone()));
        }
        for (output_index, item) in &self.opaque_output_items {
            ordered_output.push((*output_index, item.clone()));
        }
        ordered_output.sort_by_key(|(output_index, _)| *output_index);

        let mut response = json!({
            "id": self.response_id(),
            "object": "response",
            "status": status,
            "model": self.model(),
            "output": ordered_output
                .into_iter()
                .map(|(_, item)| item)
                .collect::<Vec<_>>(),
            "usage": openai_responses_usage_from_usage(&usage),
        });
        if let Some(reason) = incomplete_reason {
            response["incomplete_details"] = json!({ "reason": reason });
        }
        if let Some(error) = error {
            response["error"] = error;
        }
        if let Some(response_object) = response.as_object_mut() {
            if let Some(created_at) = self.created_at {
                response_object.insert("created_at".to_string(), Value::from(created_at));
            }
            ensure_modern_openai_responses_response_fields(response_object);
            if let Some(service_tier) = self.actual_service_tier.as_ref() {
                response_object.insert(
                    "service_tier".to_string(),
                    Value::String(service_tier.clone()),
                );
            }
        }
        Ok(response)
    }

    fn completed_response(&self, usage: CanonicalUsage) -> Result<Value, AiSurfaceFinalizeError> {
        self.terminal_response(usage, "completed", None, None)
    }

    fn incomplete_response(
        &self,
        usage: CanonicalUsage,
        reason: &str,
    ) -> Result<Value, AiSurfaceFinalizeError> {
        self.terminal_response(usage, "incomplete", Some(reason), None)
    }

    fn failed_response(
        &self,
        usage: CanonicalUsage,
        error: Value,
    ) -> Result<Value, AiSurfaceFinalizeError> {
        self.terminal_response(usage, "failed", None, Some(error))
    }

    pub(crate) fn finish_with_authoritative_response_event(
        &mut self,
        response: Value,
        event_type: &'static str,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.finished {
            return Ok(Vec::new());
        }
        if !matches!(
            event_type,
            "response.completed" | "response.incomplete" | "response.failed"
        ) {
            return Err(AiSurfaceFinalizeError::new(format!(
                "unsupported authoritative OpenAI Responses terminal event: {event_type}"
            )));
        }
        let response_object = response.as_object().ok_or_else(|| {
            AiSurfaceFinalizeError::new(
                "authoritative OpenAI Responses terminal payload must be an object",
            )
        })?;
        self.set_actual_service_tier(response_object.get("service_tier").and_then(Value::as_str));
        if let Some(response_id) = response_object
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            self.response_id = Some(response_id.to_string());
        }
        if let Some(model) = response_object
            .get("model")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            self.model = Some(model.to_string());
        }
        if let Some(created_at) = response_object.get("created_at").and_then(Value::as_i64) {
            self.created_at = Some(created_at);
        }

        let mut out = self.ensure_started()?;
        if event_type == "response.failed" {
            // 失败终态不得补发 output_item.done/参数校验，也不能伪装成功工具完成；
            // 已累积的部分内容只通过权威 response.output 呈现。
        } else {
            out.extend(self.finish_reasoning_item()?);
            out.extend(self.finish_text_item()?);
            out.extend(self.finish_tool_items()?);
            out.extend(self.finish_tool_result_items()?);
        }
        if event_type == "response.completed" {
            self.completed_history_response = Some(response.clone());
        }
        out.extend(self.encode_response_event(
            event_type,
            json!({
                "type": event_type,
                "response": response,
            }),
        )?);
        self.finished = true;
        Ok(out)
    }

    /// 将规范帧写为 Responses SSE；Gemini 工具签名编码为定向合成 reasoning item。
    pub fn emit(&mut self, frame: CanonicalStreamFrame) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.finished {
            // 成功或失败终态之后的所有增量都必须惰性，保证恰好一个终态。
            return Ok(Vec::new());
        }
        self.update_identity(&frame);
        match frame.event {
            CanonicalStreamEvent::Start => self.ensure_started(),
            CanonicalStreamEvent::TextDelta(text) => {
                let mut out = self.close_reasoning_item()?;
                out.extend(self.ensure_text_item_started()?);
                self.text.push_str(&text);
                out.extend(self.encode_response_event(
                    "response.output_text.delta",
                    json!({
                        "type": "response.output_text.delta",
                        "response_id": self.response_id(),
                        "output_index": self.message_output_index.unwrap_or(0),
                        "item_id": self.message_item_id(),
                        "content_index": 0,
                        "delta": text,
                    }),
                )?);
                Ok(out)
            }
            CanonicalStreamEvent::ReasoningDelta(text) => {
                let mut out = self.ensure_reasoning_item_started()?;
                self.reasoning_part_started = true;
                self.reasoning.push_str(&text);
                self.reasoning_part.push_str(&text);
                out.extend(self.encode_reasoning_text_delta(&text)?);
                Ok(out)
            }
            CanonicalStreamEvent::Citations(citations) => {
                let annotations = canonical_citations_to_openai_annotations(&citations);
                if annotations.is_empty() {
                    return Ok(Vec::new());
                }
                // The text item has to exist before an annotation can point at
                // it, and the annotations are also kept on the item itself so
                // clients that only read `response.completed` still see them.
                let mut out = self.ensure_text_item_started()?;
                let item_id = self.message_item_id();
                let output_index = self.message_output_index.unwrap_or(0);
                for annotation in annotations {
                    let annotation_index = self.annotations.len();
                    self.annotations.push(annotation.clone());
                    out.extend(self.encode_response_event(
                        "response.output_text.annotation.added",
                        json!({
                            "type": "response.output_text.annotation.added",
                            "response_id": self.response_id(),
                            "output_index": output_index,
                            "item_id": item_id,
                            "content_index": 0,
                            "annotation_index": annotation_index,
                            "annotation": annotation,
                        }),
                    )?);
                }
                Ok(out)
            }
            CanonicalStreamEvent::ReasoningSummaryDone => {
                // 每个 thinking 块拥有独立 output_index，关闭后下一块重新分配。
                self.close_reasoning_item()
            }
            CanonicalStreamEvent::ReasoningSignature(signature) => {
                if !self.claude_reasoning_source {
                    // Gemini thoughtSignature 等非 Claude 签名没有 Responses 对等字段。
                    return Ok(Vec::new());
                }
                let out = self.ensure_reasoning_item_started()?;
                let mut combined = self.reasoning_signature.clone();
                combined.push_str(&signature);
                if encode_claude_reasoning_signature_carrier(combined.as_str()).is_none() {
                    return Err(AiSurfaceFinalizeError::new(
                        "Claude thinking signature exceeds the Aether carrier bound",
                    ));
                }
                self.reasoning_signature = combined;
                Ok(out)
            }
            CanonicalStreamEvent::ReasoningRedacted(data) => {
                self.emit_redacted_reasoning_item(data.as_str())
            }
            CanonicalStreamEvent::ContentPart(part) => {
                let placeholder = openai_stream_placeholder_for_content_part(&part);
                let mut out = self.close_reasoning_item()?;
                out.extend(self.ensure_text_item_started()?);
                self.text.push_str(&placeholder);
                out.extend(self.encode_response_event(
                    "response.output_text.delta",
                    json!({
                        "type": "response.output_text.delta",
                        "response_id": self.response_id(),
                        "output_index": self.message_output_index.unwrap_or(0),
                        "item_id": self.message_item_id(),
                        "content_index": 0,
                        "delta": placeholder,
                    }),
                )?);
                Ok(out)
            }
            CanonicalStreamEvent::ImageGenerationCall { index, item } => {
                let mut out = self.close_reasoning_item()?;
                out.extend(self.close_text_item()?);
                out.extend(self.emit_image_generation_call_item(index, item)?);
                Ok(out)
            }
            CanonicalStreamEvent::OpenAiResponsesOutputItem {
                output_index,
                item,
                raw_event,
            } => {
                let event_type = raw_event
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|value| {
                        matches!(
                            *value,
                            "response.output_item.added" | "response.output_item.done"
                        )
                    })
                    .ok_or_else(|| {
                        AiSurfaceFinalizeError::new(
                            "OpenAI Responses output item event must be added or done",
                        )
                    })?
                    .to_string();
                let item_key = item
                    .as_object()
                    .map(OpenAIResponsesProviderState::output_item_key)
                    .unwrap_or_else(|| item.to_string());
                let materialized_output_index = if let Some(output_index) = output_index {
                    self.next_output_index =
                        self.next_output_index.max(output_index.saturating_add(1));
                    self.opaque_output_indexes.insert(item_key, output_index);
                    output_index
                } else if let Some(output_index) = self.opaque_output_indexes.get(&item_key) {
                    *output_index
                } else {
                    let output_index = self.allocate_output_index();
                    self.opaque_output_indexes.insert(item_key, output_index);
                    output_index
                };
                let mut out = self.close_reasoning_item()?;
                out.extend(self.close_text_item()?);
                out.extend(self.ensure_started()?);
                if event_type == "response.output_item.done" {
                    self.opaque_output_items
                        .insert(materialized_output_index, item);
                }
                out.extend(encode_json_sse(Some(event_type.as_str()), &raw_event)?);
                Ok(out)
            }
            CanonicalStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let mut out = self.close_reasoning_item()?;
                out.extend(self.close_text_item()?);
                out.extend(self.ensure_started()?);
                if self.namespace_tool_identity_unavailable {
                    // 续接响应缺少上一响应的工具身份：继续输出会把 provider 别名
                    // 当成客户端 Responses 名称，必须严格失败。
                    return Err(AiSurfaceFinalizeError::new(
                        "previous response tool identity context is unavailable",
                    ));
                }
                let output_index = self.ensure_tool_output_index(index);
                let response_id = self.response_id().to_string();
                let item_id = self.tool_call_item_id(index);
                let restore = self.namespace_tool_aliases.restore_tool_call(&name);
                let emitted_name = restore.responses_name(&name).to_string();
                let emitted_namespace = restore.namespace().map(ToOwned::to_owned);
                let custom_text = restore.custom_text_identity().is_some();
                let client_search = restore.is_client_tool_search();
                let web_search = !custom_text
                    && !client_search
                    && self
                        .namespace_tool_aliases
                        .emits_hosted_web_search_call(&name);
                let state = self.tool_calls.entry(index).or_default();
                state.call_id = call_id.clone();
                state.name = emitted_name;
                state.namespace = emitted_namespace;
                state.web_search = web_search;
                state.restore = Some(restore);
                let emitted_call_id = state.call_id.clone();
                let emitted_name = state.name.clone();
                let emitted_namespace = state.namespace.clone();
                let mut item = if web_search {
                    json!({
                        "type": "web_search_call",
                        "id": item_id,
                        "status": "in_progress",
                        "action": {
                            "type": "search",
                            "query": "",
                        },
                    })
                } else if custom_text {
                    json!({
                        "type": "custom_tool_call",
                        "id": item_id,
                        "call_id": emitted_call_id,
                        "name": emitted_name,
                        "input": "",
                        "status": "in_progress",
                    })
                } else if client_search {
                    json!({
                        "type": "tool_search_call",
                        "id": item_id,
                        "call_id": emitted_call_id,
                        "execution": "client",
                        "arguments": {},
                        "status": "in_progress",
                    })
                } else {
                    json!({
                        "type": "function_call",
                        "id": item_id,
                        "call_id": emitted_call_id,
                        "name": emitted_name,
                        "arguments": "",
                        "status": "in_progress",
                    })
                };
                if let (Some(namespace), Some(item)) = (emitted_namespace, item.as_object_mut()) {
                    item.insert("namespace".to_string(), Value::String(namespace));
                }
                out.extend(self.encode_response_event(
                    "response.output_item.added",
                    json!({
                        "type": "response.output_item.added",
                        "response_id": response_id,
                        "output_index": output_index,
                        "item": item
                    }),
                )?);
                Ok(out)
            }
            CanonicalStreamEvent::ToolCallSignature { index, signature } => {
                let direction = if self
                    .tool_calls
                    .get(&index)
                    .and_then(|state| state.output_index)
                    .is_some()
                {
                    GeminiToolSignatureCarrierDirection::Previous
                } else {
                    GeminiToolSignatureCarrierDirection::Next
                };
                let Some(carrier) =
                    encode_gemini_tool_signature_carrier_with_direction(&signature, direction)
                else {
                    return Ok(Vec::new());
                };
                if self
                    .tool_calls
                    .get(&index)
                    .and_then(|state| state.thought_signature_carrier.as_deref())
                    == Some(carrier.as_str())
                {
                    return Ok(Vec::new());
                }

                let mut out = self.ensure_started()?;
                let output_index = self.allocate_output_index();
                let item = json!({
                    "type": "reasoning",
                    "id": openai_responses_synthetic_reasoning_item_id(
                        self.response_id(),
                        output_index,
                    ),
                    "status": "completed",
                    "encrypted_content": carrier,
                    "summary": [],
                });
                let state = self.tool_calls.entry(index).or_default();
                state.thought_signature_carrier = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                state.thought_signature_output_index = Some(output_index);
                out.extend(self.encode_response_event(
                    "response.output_item.added",
                    json!({
                        "type": "response.output_item.added",
                        "response_id": self.response_id(),
                        "output_index": output_index,
                        "item": item,
                    }),
                )?);
                out.extend(self.encode_response_event(
                    "response.output_item.done",
                    json!({
                        "type": "response.output_item.done",
                        "response_id": self.response_id(),
                        "output_index": output_index,
                        "item": item,
                    }),
                )?);
                Ok(out)
            }
            CanonicalStreamEvent::ToolCallArgumentsDelta { index, arguments } => {
                let mut out = self.ensure_started()?;
                let output_index = self.ensure_tool_output_index(index);
                let response_id = self.response_id().to_string();
                let state = self.tool_calls.entry(index).or_default();
                state.arguments.push_str(&arguments);
                let suppress_delta = state.restore.as_ref().is_some_and(|restore| {
                    restore.custom_text_identity().is_some() || restore.is_client_tool_search()
                });
                if state.web_search || suppress_delta {
                    return Ok(out);
                }
                let call_id = if state.call_id.is_empty() {
                    build_generated_tool_call_id(index)
                } else {
                    state.call_id.clone()
                };
                let item_id = self.tool_call_item_id(index);
                out.extend(self.encode_response_event(
                    "response.function_call_arguments.delta",
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "response_id": response_id,
                        "output_index": output_index,
                        "item_id": item_id,
                        "call_id": call_id,
                        "delta": arguments,
                    }),
                )?);
                Ok(out)
            }
            CanonicalStreamEvent::ToolResultDelta {
                index,
                tool_use_id,
                name,
                content,
            } => {
                let mut out = self.close_reasoning_item()?;
                out.extend(self.close_text_item()?);
                out.extend(self.ensure_started()?);
                let output_index = self.ensure_tool_result_output_index(index);
                let response_id = self.response_id().to_string();
                let state = self.tool_results.entry(index).or_default();
                if state.tool_use_id.is_empty() {
                    state.tool_use_id = tool_use_id.clone();
                }
                if name.is_some() {
                    state.name = name.clone();
                }
                let emitted_tool_use_id = if state.tool_use_id.is_empty() {
                    tool_use_id
                } else {
                    state.tool_use_id.clone()
                };
                if !state.item_started {
                    let mut item = Map::new();
                    item.insert(
                        "type".to_string(),
                        Value::String("function_call_output".to_string()),
                    );
                    item.insert(
                        "id".to_string(),
                        Value::String(format!("{emitted_tool_use_id}_output")),
                    );
                    item.insert(
                        "call_id".to_string(),
                        Value::String(emitted_tool_use_id.clone()),
                    );
                    if let Some(name) = state
                        .name
                        .as_ref()
                        .filter(|value| !value.trim().is_empty())
                        .cloned()
                    {
                        item.insert("name".to_string(), Value::String(name));
                    }
                    item.insert("output".to_string(), Value::String(String::new()));
                    out.extend(self.encode_response_event(
                        "response.output_item.added",
                        json!({
                            "type": "response.output_item.added",
                            "response_id": response_id,
                            "output_index": output_index,
                            "item": Value::Object(item),
                        }),
                    )?);
                    self.tool_results.entry(index).or_default().item_started = true;
                }
                self.tool_results
                    .entry(index)
                    .or_default()
                    .content
                    .push_str(&content);
                if !content.is_empty() {
                    out.extend(self.encode_response_event(
                        "response.function_call_output.delta",
                        json!({
                            "type": "response.function_call_output.delta",
                            "response_id": self.response_id(),
                            "output_index": output_index,
                            "item_id": format!("{emitted_tool_use_id}_output"),
                            "call_id": emitted_tool_use_id,
                            "delta": content,
                        }),
                    )?);
                }
                Ok(out)
            }
            CanonicalStreamEvent::UnknownEvent(payload)
                if openai_stream_terminal_error_body(&payload).is_some() =>
            {
                if self.finished {
                    return Ok(Vec::new());
                }
                self.finished = true;
                self.ensure_created_at();
                let hints = payload.get("response").and_then(Value::as_object).cloned();
                if let Some(hints) = hints.as_ref() {
                    self.absorb_failure_identity(hints);
                }
                let Some(mut error_body) = openai_stream_terminal_error_body(&payload) else {
                    return Ok(Vec::new());
                };
                if let Some(response) = payload.get("response") {
                    // failure_usage 从 response.usage 读取已知用量；原始终止事件必须保真。
                    if let Some(body) = error_body.as_object_mut() {
                        body.insert("response".to_string(), response.clone());
                    }
                }
                let response = self.failed_response_from_payload(&error_body, hints.as_ref())?;
                self.encode_response_event(
                    "response.failed",
                    json!({
                        "type": "response.failed",
                        "response": response,
                    }),
                )
            }
            CanonicalStreamEvent::UnknownEvent(_) => Ok(Vec::new()),
            CanonicalStreamEvent::Finish {
                finish_reason,
                usage,
            } => {
                if self.finished {
                    return Ok(Vec::new());
                }
                let mut out = self.ensure_started()?;
                out.extend(self.finish_reasoning_item()?);
                out.extend(self.finish_text_item()?);
                out.extend(self.finish_tool_items()?);
                out.extend(self.finish_tool_result_items()?);
                let usage = usage.unwrap_or_default();
                let (event_type, response) = match finish_reason.as_deref() {
                    Some("length") => (
                        "response.incomplete",
                        self.incomplete_response(usage, "max_output_tokens")?,
                    ),
                    Some("content_filter") => (
                        "response.incomplete",
                        self.incomplete_response(usage, "content_filter")?,
                    ),
                    _ => ("response.completed", self.completed_response(usage)?),
                };
                if event_type == "response.completed" {
                    self.completed_history_response = Some(response.clone());
                }
                out.extend(self.encode_response_event(
                    event_type,
                    json!({
                        "type": event_type,
                        "response": response,
                    }),
                )?);
                self.finished = true;
                Ok(out)
            }
        }
    }

    pub fn emit_error(&mut self, error_body: Value) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.finished {
            return Ok(Vec::new());
        }
        if error_body.get("error").is_none() {
            return Ok(Vec::new());
        }
        self.finished = true;
        self.ensure_created_at();
        let hints = error_body
            .get("response")
            .and_then(Value::as_object)
            .cloned();
        if let Some(hints) = hints.as_ref() {
            self.absorb_failure_identity(hints);
        }
        let response = self.failed_response_from_payload(&error_body, hints.as_ref())?;
        let mut bytes = self.encode_response_event(
            "response.failed",
            json!({
                "type": "response.failed",
                "response": response,
            }),
        )?;
        if error_body.pointer("/error/code").and_then(Value::as_str)
            == Some("stream_missing_terminal_event")
        {
            bytes.extend_from_slice(b"data: [DONE]\n\n");
        }
        Ok(bytes)
    }

    pub fn finish(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if !self.started || self.finished {
            return Ok(Vec::new());
        }
        self.emit(CanonicalStreamFrame {
            id: self
                .response_id
                .clone()
                .unwrap_or_else(|| "resp-local-stream".to_string()),
            model: self.model.clone().unwrap_or_else(|| "unknown".to_string()),
            event: CanonicalStreamEvent::Finish {
                finish_reason: None,
                usage: None,
            },
        })
    }
}

fn openai_stream_placeholder_for_content_part(part: &CanonicalContentPart) -> String {
    match part {
        CanonicalContentPart::ImageUrl(url) => {
            if url.starts_with("data:") {
                "[Image]".to_string()
            } else {
                format!("[Image: {url}]")
            }
        }
        CanonicalContentPart::File {
            reference,
            mime_type,
            filename,
            ..
        } => reference
            .as_ref()
            .map(|value| format!("[File: {value}]"))
            .or_else(|| filename.as_ref().map(|value| format!("[File: {value}]")))
            .or_else(|| mime_type.as_ref().map(|value| format!("[File: {value}]")))
            .unwrap_or_else(|| "[File]".to_string()),
        CanonicalContentPart::Audio { format, .. } => format!("[Audio: {format}]"),
    }
}

fn openai_tool_result_content_from_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(value) => value.to_string(),
    }
}

fn tool_arguments_from_maybe_json_string(value: Option<&Value>, fallback_key: &str) -> String {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return String::new();
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Object(_)) => trimmed.to_string(),
                Ok(parsed) => single_field_tool_arguments(fallback_key, parsed),
                Err(_) => single_field_tool_arguments(fallback_key, Value::String(text.clone())),
            }
        }
        Some(value @ Value::Object(_)) => value.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(value) => single_field_tool_arguments(fallback_key, value.clone()),
    }
}

fn single_field_tool_arguments(key: &str, value: Value) -> String {
    let mut arguments = Map::new();
    arguments.insert(key.to_string(), value);
    Value::Object(arguments).to_string()
}

fn tool_arguments_from_named_fields(item: &Map<String, Value>, field_names: &[&str]) -> String {
    let mut arguments = Map::new();
    for field_name in field_names {
        if let Some(value) = item.get(*field_name) {
            arguments.insert((*field_name).to_string(), value.clone());
        }
    }
    if arguments.is_empty() {
        String::new()
    } else {
        Value::Object(arguments).to_string()
    }
}

fn openai_responses_stream_event_is_known_noop(event_type: &str) -> bool {
    matches!(
        event_type,
        "response.queued"
            | "response.metadata"
            | "response.output_text.annotation.added"
            | "response.audio.delta"
            | "response.audio.done"
            | "response.code_interpreter_call.in_progress"
            | "response.code_interpreter_call.interpreting"
            | "response.code_interpreter_call.completed"
            | "response.code_interpreter_call_code.delta"
            | "response.code_interpreter_call_code.done"
            | "response.file_search_call.in_progress"
            | "response.file_search_call.searching"
            | "response.file_search_call.completed"
            | "response.image_generation_call.in_progress"
            | "response.image_generation_call.generating"
            | "response.image_generation_call.partial_image"
            | "response.image_generation_call.completed"
            | "response.mcp_call.in_progress"
            | "response.mcp_call.completed"
            | "response.mcp_call.failed"
            | "response.mcp_call_arguments.delta"
            | "response.mcp_call_arguments.done"
            | "response.mcp_list_tools.in_progress"
            | "response.mcp_list_tools.completed"
            | "response.mcp_list_tools.failed"
            | "response.web_search_call.in_progress"
            | "response.web_search_call.searching"
            | "response.web_search_call.completed"
            | "response.local_shell_call.in_progress"
            | "response.local_shell_call.running"
            | "response.local_shell_call.completed"
            | "response.local_shell_call.failed"
            | "response.shell_call.in_progress"
            | "response.shell_call.running"
            | "response.shell_call.completed"
            | "response.shell_call.failed"
            | "response.apply_patch_call.in_progress"
            | "response.apply_patch_call.running"
            | "response.apply_patch_call.completed"
            | "response.apply_patch_call.failed"
            | "response.computer_call.in_progress"
            | "response.computer_call.running"
            | "response.computer_call.completed"
            | "response.computer_call.failed"
    )
}

fn openai_responses_hosted_tool_output_item_type(event_type: &str) -> Option<&'static str> {
    match event_type {
        "response.custom_tool_call_output.delta" | "response.custom_tool_call_output.done" => {
            Some("custom_tool_call_output")
        }
        "response.local_shell_call_output.delta" | "response.local_shell_call_output.done" => {
            Some("local_shell_call_output")
        }
        "response.shell_call_output.delta" | "response.shell_call_output.done" => {
            Some("shell_call_output")
        }
        "response.apply_patch_call_output.delta" | "response.apply_patch_call_output.done" => {
            Some("apply_patch_call_output")
        }
        "response.computer_call_output.delta" | "response.computer_call_output.done" => {
            Some("computer_call_output")
        }
        _ => None,
    }
}

fn openai_responses_hosted_tool_output_name(item_type: &str) -> Option<&'static str> {
    match item_type {
        "local_shell_call_output" => Some("local_shell"),
        "shell_call_output" => Some("shell"),
        "apply_patch_call_output" => Some("apply_patch"),
        "computer_call_output" => Some("computer"),
        _ => None,
    }
}

fn openai_responses_incomplete_finish_reason(payload: &Value) -> String {
    let reason = payload
        .get("response")
        .and_then(Value::as_object)
        .and_then(|response| response.get("incomplete_details"))
        .and_then(Value::as_object)
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match reason {
        "content_filter" => "content_filter",
        "tool_calls" | "function_call" => "tool_calls",
        _ => "length",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::claude::messages::stream::ClaudeClientEmitter;
    use crate::formats::claude::messages::stream::ClaudeProviderState;
    use crate::formats::gemini::generate_content::stream::GeminiClientEmitter;
    use crate::formats::openai::responses::encode_gemini_tool_signature_carrier;

    fn data_line(value: Value) -> Vec<u8> {
        format!("data: {}\n", value).into_bytes()
    }

    fn terminal_frames(frames: Vec<CanonicalStreamFrame>) -> Vec<CanonicalStreamFrame> {
        frames
            .into_iter()
            .filter(|frame| {
                matches!(
                    frame.event,
                    CanonicalStreamEvent::Start
                        | CanonicalStreamEvent::UnknownEvent(_)
                        | CanonicalStreamEvent::Finish { .. }
                )
            })
            .collect()
    }

    fn assert_no_responses_observation_content(state: &OpenAIResponsesProviderState) {
        assert!(state.text_parts.is_empty());
        assert_eq!(state.reasoning.capacity(), 0);
        assert!(state.reasoning_parts.is_empty());
        assert!(state
            .tool_calls
            .values()
            .all(|tool| tool.arguments.capacity() == 0));
        assert!(state.tool_results.is_empty());
        assert!(state.image_item_keys.is_empty());
        assert!(state
            .opaque_completed_item_keys
            .iter()
            .all(|key| matches!(key, OpenAIResponsesOutputItemKey::Digest(_))));
    }

    #[test]
    fn openai_responses_terminal_observation_does_not_retain_long_stream_content() {
        let context = json!({"provider_api_format": "openai:responses"});
        let mut observed = OpenAIResponsesProviderState::terminal_observation();
        let mut full = OpenAIResponsesProviderState::default();
        let initial = json!({
            "type": "response.output_item.added", "output_index": 0,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": ""}
        });
        assert_eq!(
            observed.push_event(&context, &initial).unwrap(),
            terminal_frames(full.push_event(&context, &initial).unwrap())
        );
        let text = "x".repeat(1024);
        let events = [
            json!({"type": "response.output_text.delta", "delta": text, "output_index": 3}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": text, "summary_index": 0}),
            json!({"type": "response.function_call_arguments.delta", "delta": text, "output_index": 0}),
            json!({"type": "response.custom_tool_call_input.delta", "delta": text, "output_index": 1}),
            json!({"type": "response.function_call_output.delta", "delta": text, "output_index": 2, "call_id": "call_1"}),
        ];
        for iteration in 0..2048 {
            for event in &events {
                let frames = observed.push_event(&context, event).unwrap();
                assert!(frames.is_empty());
                if iteration < 32 {
                    assert_eq!(
                        frames,
                        terminal_frames(full.push_event(&context, event).unwrap())
                    );
                }
            }
            assert_no_responses_observation_content(&observed);
        }
        assert_eq!(observed.tool_calls.len(), 2);
        assert_eq!(observed.tool_index_by_key, full.tool_index_by_key);
        assert!(full.text_parts.values().any(|text| text.len() == 32 * 1024));
        assert_eq!(full.reasoning.len(), 32 * 1024);
        assert_eq!(
            full.reasoning_parts
                .values()
                .map(String::len)
                .sum::<usize>(),
            32 * 1024
        );
        assert_eq!(full.tool_calls[&0].arguments.len(), 32 * 1024);
        assert!(!full.tool_results.is_empty());
        assert_eq!(
            observed.finish(&context).unwrap(),
            full.finish(&context).unwrap()
        );
    }

    #[test]
    fn openai_responses_terminal_observation_skips_completed_content_and_images() {
        let context = json!({});
        let text = "x".repeat(64 * 1024);
        let items = [
            json!({"type": "message", "content": [{"type": "output_text", "text": text}]}),
            json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": text}]}),
            json!({"type": "custom_tool_call", "input": text, "name": "custom"}),
            json!({"type": "shell_call", "action": {"command": text}}),
            json!({"type": "apply_patch_call", "operation": {"patch": text}}),
            json!({"type": "computer_call", "action": {"keys": [text]}}),
            json!({"type": "function_call_output", "output": text}),
            json!({"type": "custom_tool_call_output", "output": {"text": text}}),
            json!({"type": "image_generation_call", "result": text, "status": "completed"}),
        ];
        let mut observed = OpenAIResponsesProviderState::terminal_observation();
        let mut full = OpenAIResponsesProviderState::default();
        for (index, item) in items.iter().enumerate() {
            let event =
                json!({"type": "response.output_item.done", "output_index": index, "item": item});
            assert_eq!(
                observed.push_event(&context, &event).unwrap(),
                terminal_frames(full.push_event(&context, &event).unwrap())
            );
            assert_no_responses_observation_content(&observed);
        }
        let completed = json!({"type": "response.completed", "response": {
            "id": "resp_complete", "model": "model", "service_tier": "Priority",
            "output": items, "usage": {"input_tokens": 100, "output_tokens": 20, "input_tokens_details": {"cached_tokens": 0}}
        }});
        assert_eq!(
            observed.push_event(&context, &completed).unwrap(),
            terminal_frames(full.push_event(&context, &completed).unwrap())
        );
        assert_eq!(observed.actual_service_tier(), Some("priority"));
        assert_no_responses_observation_content(&observed);
    }

    #[test]
    fn openai_responses_terminal_observation_hashes_opaque_keys_without_changing_deduplication() {
        let context = json!({});
        let text = "x".repeat(64 * 1024);
        let items = [
            json!({"type": "future_item", "id": "id:with:separators", "encrypted_content": text}),
            json!({"type": "compaction", "encrypted_content": text}),
            json!({"type": "future_item", "payload": {"text": text, "escaped": "\n\"\\"}}),
        ];
        let mut observed = OpenAIResponsesProviderState::terminal_observation();
        let mut full = OpenAIResponsesProviderState::default();
        for item in &items {
            let object = item.as_object().unwrap();
            let normal_key = OpenAIResponsesProviderState::output_item_key(object);
            let expected: [u8; 32] = Sha256::digest(normal_key.as_bytes()).into();
            let OpenAIResponsesOutputItemKey::Digest(actual) =
                observed.retained_output_item_key(object)
            else {
                panic!("observation must retain only an opaque item digest");
            };
            assert_eq!(actual, expected);
            let event = json!({"type": "response.output_item.done", "item": item});
            for _ in 0..2 {
                assert_eq!(
                    observed.push_event(&context, &event).unwrap(),
                    terminal_frames(full.push_event(&context, &event).unwrap())
                );
            }
        }
        assert_eq!(observed.opaque_completed_item_keys.len(), items.len());
        assert_no_responses_observation_content(&observed);
        let mut final_items = items.to_vec();
        final_items.push(json!({"type": "future_item", "id": "new_item"}));
        let final_event =
            json!({"type": "response.completed", "response": {"output": final_items}});
        let frames = observed.push_event(&context, &final_event).unwrap();
        assert_eq!(
            frames,
            terminal_frames(full.push_event(&context, &final_event).unwrap())
        );
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_)))
                .count(),
            1
        );
    }

    #[test]
    fn openai_responses_terminal_observation_preserves_tool_identity_validation() {
        let context = json!({"original_request_body": {"tools": [{
            "type": "namespace", "name": "reports", "description": "Reporting tools", "tools": [{
                "type": "function", "name": "write_report", "parameters": {"type": "object"}
            }]
        }]}});
        let expected_alias = NamespaceToolAliases::from_report_context(&context)
            .chat_name("reports", "write_report")
            .expect("fixture must contain a valid namespace tool")
            .to_owned();
        let mut observed = OpenAIResponsesProviderState::terminal_observation();
        let mut full = OpenAIResponsesProviderState::default();
        let events = [
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 0, "delta": "{"}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {
                "type": "function_call", "id": "fc_1", "namespace": "reports", "name": "write_report", "arguments": ""
            }}),
            json!({"type": "response.function_call_arguments.done", "item_id": "fc_1", "call_id": "call_1", "namespace": "reports", "arguments": "{}"}),
            json!({"type": "response.function_call_output.delta", "call_id": "call_1", "output_index": 7, "delta": "result"}),
            json!({"type": "response.function_call_arguments.done", "item_id": "fc_other", "name": "ordinary", "arguments": "{}"}),
            json!({"type": "response.function_call_arguments.done", "item_id": "fc_1", "namespace": "missing", "arguments": "{}"}),
            json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "id": "invalid", "name": "read", "caller": {"type": "future"}, "arguments": "{}"
            }}),
            json!({"type": "response.output_item.done", "item": {"content": "missing type"}}),
            json!({"type": "response.future.delta", "payload": "unsupported"}),
        ];
        let mut unknowns = 0;
        for (step, event) in events.into_iter().enumerate() {
            let frames = observed.push_event(&context, &event).unwrap();
            assert_eq!(
                frames,
                terminal_frames(full.push_event(&context, &event).unwrap())
            );
            unknowns += frames
                .iter()
                .filter(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_)))
                .count();
            assert_eq!(observed.tool_index_by_key, full.tool_index_by_key);
            assert_eq!(observed.last_tool_index, full.last_tool_index);
            assert_eq!(observed.tool_calls.len(), full.tool_calls.len());
            for (index, tool) in &observed.tool_calls {
                assert_eq!(tool.name, full.tool_calls[index].name);
                assert_eq!(tool.call_id, full.tool_calls[index].call_id);
            }
            if step == 1 || step == 2 {
                assert_eq!(unknowns, 0);
                assert_eq!(observed.tool_calls[&0].name, expected_alias);
                assert_eq!(
                    observed.tool_calls[&0].call_id,
                    if step == 1 { "" } else { "call_1" }
                );
            }
            assert_no_responses_observation_content(&observed);
        }
        assert_eq!(unknowns, 4);
        let observed_finish = observed.finish(&context).unwrap();
        let full_finish = full.finish(&context).unwrap();
        // 新契约：完整态在终态补发从未 start 的调用（canonical 保留身份与参数，
        // 不再静默丢弃）；观察态保持零内容帧，仅产出终态帧。
        assert_eq!(full_finish.len(), 3);
        assert!(matches!(
            &full_finish[0].event,
            CanonicalStreamEvent::ToolCallStart { index, call_id, name }
                if *index == 7 && call_id == "call_auto_7" && name == "ordinary"
        ));
        assert!(matches!(
            &full_finish[1].event,
            CanonicalStreamEvent::ToolCallArgumentsDelta { index, arguments }
                if *index == 7 && arguments == "{}"
        ));
        assert_eq!(observed_finish, vec![full_finish[2].clone()]);
    }

    #[test]
    fn openai_chat_terminal_observation_does_not_buffer_arguments_before_identity() {
        let context = json!({});
        let mut observed = OpenAIChatProviderState::terminal_observation();
        let mut full = OpenAIChatProviderState::default();
        let delta = json!({"choices": [{"delta": {
            "content": "x".repeat(1024), "reasoning_content": "r".repeat(1024),
            "tool_calls": [{"index": 0, "function": {"arguments": "a".repeat(1024)}}]
        }}]});
        for iteration in 0..2048 {
            let frames = observed
                .push_line(&context, data_line(delta.clone()))
                .unwrap();
            if iteration < 32 {
                assert_eq!(
                    frames,
                    terminal_frames(full.push_line(&context, data_line(delta.clone())).unwrap())
                );
            }
            assert!(observed.tool_calls.is_empty());
        }
        assert_eq!(full.tool_calls[&(0, 0)].pending_arguments.len(), 32 * 1024);
        for event in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "read", "arguments": "end"}}]}}]}),
            json!({"choices": [{"delta": {"future": "unknown"}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 0}}, "service_tier": "Flex"}),
        ] {
            assert_eq!(
                observed
                    .push_line(&context, data_line(event.clone()))
                    .unwrap(),
                terminal_frames(full.push_line(&context, data_line(event)).unwrap())
            );
        }
        assert_eq!(observed.actual_service_tier(), Some("flex"));
        assert!(observed.tool_calls.is_empty());
        assert_eq!(
            observed.finish(&context).unwrap(),
            full.finish(&context).unwrap()
        );
    }

    #[test]
    fn chat_choices_sharing_tool_index_are_not_merged() {
        use crate::formats::shared::stream_core::StreamingStandardFormatMatrix;
        use crate::formats::shared::sync_products::aggregate_standard_chat_stream_sync_response;

        let chunks = [(0, "first"), (1, "second")].map(|(index, name)| {
            data_line(
                json!({"choices": [{"index": index, "delta": {"tool_calls": [{
                    "index": 0, "id": name, "type": "function",
                    "function": {"name": name, "arguments": "{}"}
                }]}}]}),
            )
        });
        for target in [
            "openai:responses",
            "claude:messages",
            "gemini:generate_content",
        ] {
            let context =
                json!({"provider_api_format": "openai:chat", "client_api_format": target});
            let mut matrix = StreamingStandardFormatMatrix::default();
            matrix.transform_line(&context, chunks[0].clone()).unwrap();
            let rejection =
                String::from_utf8(matrix.transform_line(&context, chunks[1].clone()).unwrap())
                    .unwrap();
            assert!(
                rejection.contains("cannot be converted losslessly"),
                "{target}: {rejection}"
            );
            assert!(!rejection.contains("second"), "{target}: {rejection}");
            assert!(matrix.finish(&context).unwrap().is_empty());
        }

        let mut wire = Vec::new();
        for chunk in chunks {
            wire.extend(chunk);
            wire.push(b'\n');
        }
        wire.extend_from_slice(b"data: [DONE]\n\n");
        let chat = aggregate_standard_chat_stream_sync_response(&wire, "openai:chat").unwrap();
        for (index, name) in ["first", "second"].iter().enumerate() {
            let call = &chat["choices"][index]["message"]["tool_calls"][0];
            assert_eq!(call["id"], *name);
            assert_eq!(call["function"]["arguments"], "{}");
        }
    }

    fn response_sequence_numbers(sse: &str) -> Vec<u64> {
        let mut sequence_numbers = Vec::new();
        for payload in sse.lines().filter_map(|line| line.strip_prefix("data: ")) {
            let Ok(value) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            let Some(ty) = value.get("type").and_then(Value::as_str) else {
                continue;
            };
            if !ty.starts_with("response.") {
                continue;
            }
            if let Some(sequence_number) = value.get("sequence_number").and_then(Value::as_u64) {
                sequence_numbers.push(sequence_number);
            }
        }
        sequence_numbers
    }

    fn sse_json_events(sse: &str) -> Vec<Value> {
        sse.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
            .collect()
    }

    fn terminal_response_event(events: &[Value]) -> Value {
        events
            .iter()
            .find(|event| {
                matches!(
                    event.get("type").and_then(Value::as_str),
                    Some("response.completed" | "response.incomplete" | "response.failed")
                )
            })
            .unwrap_or_else(|| panic!("terminal response event missing: {events:?}"))
            .get("response")
            .cloned()
            .expect("terminal event should carry a response object")
    }

    fn response_reasoning_text_done_parts(sse: &str) -> Vec<(u64, String)> {
        let mut parts = Vec::new();
        for block in sse.split("\n\n") {
            let mut event_name = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("event: ") {
                    event_name = Some(value);
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = Some(value);
                }
            }
            if event_name != Some("response.reasoning_text.done") {
                continue;
            }
            let Some(data) = data else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            let Some(part_index) = value
                .get("content_index")
                .or_else(|| value.get("summary_index"))
                .and_then(Value::as_u64)
            else {
                continue;
            };
            let Some(text) = value.get("text").and_then(Value::as_str) else {
                continue;
            };
            parts.push((part_index, text.to_string()));
        }
        parts
    }

    fn openai_chat_tool_call_indices(sse: &str) -> Vec<u64> {
        let mut indices = Vec::new();
        for payload in sse.lines().filter_map(|line| line.strip_prefix("data: ")) {
            let Ok(value) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            let Some(tool_calls) = value
                .pointer("/choices/0/delta/tool_calls")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for tool_call in tool_calls {
                if let Some(index) = tool_call.get("index").and_then(Value::as_u64) {
                    indices.push(index);
                }
            }
        }
        indices
    }

    #[test]
    fn openai_chat_provider_state_emits_unknown_events_for_unrecognized_deltas() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_unknown_123",
                    "model": "gpt-5.4",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "future_delta_type": {
                                "payload": true
                            }
                        }
                    }]
                })),
            )
            .expect("unknown delta should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::UnknownEvent(ref payload)
                if payload.get("delta")
                    .and_then(|delta| delta.get("future_delta_type"))
                    .is_some()
        )));
    }

    #[test]
    fn openai_chat_provider_state_reads_openrouter_reasoning_once() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "gen-openrouter-123",
                    "model": "stealth/ox-alpha",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "content": "",
                            "role": "assistant",
                            "reasoning": " me translate the",
                            "reasoning_details": [{
                                "type": "reasoning.text",
                                "text": " me translate the",
                                "format": "unknown",
                                "index": 0
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                })),
            )
            .expect("openrouter reasoning delta should parse");

        let reasoning = frames
            .iter()
            .filter_map(|frame| match frame.event {
                CanonicalStreamEvent::ReasoningDelta(ref text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        // `reasoning` and `reasoning_details` repeat the same text, so only one
        // of the two may reach the client.
        assert_eq!(reasoning, vec![" me translate the"]);
        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_))));
    }

    #[test]
    fn openai_chat_provider_state_still_reads_deepseek_reasoning_content() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl-deepseek",
                    "model": "deepseek-reasoner",
                    "choices": [{
                        "index": 0,
                        "delta": {"role": "assistant", "reasoning_content": "let me work it out"},
                        "finish_reason": Value::Null
                    }]
                })),
            )
            .expect("deepseek reasoning delta should parse");

        let reasoning = frames
            .iter()
            .filter_map(|frame| match frame.event {
                CanonicalStreamEvent::ReasoningDelta(ref text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning, vec!["let me work it out"]);
        // A single reasoning block carries no index, so nothing may close a part.
        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::ReasoningSummaryDone)));
        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_))));
    }

    #[test]
    fn openai_chat_provider_state_splits_reasoning_details_on_block_index() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let reasoning_chunk = |index: u64, text: &str| {
            data_line(json!({
                "id": "gen-openrouter-123",
                "model": "stealth/ox-alpha",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "content": "",
                        "role": "assistant",
                        "reasoning_details": [{
                            "type": "reasoning.text",
                            "text": text,
                            "index": index
                        }]
                    },
                    "finish_reason": Value::Null
                }]
            }))
        };
        let mut frames = state
            .push_line(&report_context, reasoning_chunk(0, "first"))
            .expect("first reasoning block should parse");
        frames.extend(
            state
                .push_line(&report_context, reasoning_chunk(1, "second"))
                .expect("second reasoning block should parse"),
        );

        let reasoning = frames
            .iter()
            .filter_map(|frame| match frame.event {
                CanonicalStreamEvent::ReasoningDelta(ref text) => Some(text.as_str()),
                CanonicalStreamEvent::ReasoningSummaryDone => Some("<part-done>"),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning, vec!["first", "<part-done>", "second"]);
    }

    #[test]
    fn openai_chat_reasoning_only_stream_reaches_responses_clients() {
        // Regression: OpenRouter streams a long reasoning phase as chunks whose
        // `delta.content` is an empty string and whose text sits under
        // `reasoning`.  Dropping those chunks left Responses clients with
        // nothing after `response.in_progress` until they timed the stream out.
        let mut state = OpenAIChatProviderState::default();
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let report_context = json!({});
        let mut bytes = Vec::new();
        for piece in ["Let", " me think."] {
            let frames = state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "id": "gen-openrouter-123",
                        "model": "stealth/ox-alpha",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "content": "",
                                "role": "assistant",
                                "reasoning": piece,
                                "reasoning_details": [{
                                    "type": "reasoning.text",
                                    "text": piece,
                                    "format": "unknown",
                                    "index": 0
                                }]
                            },
                            "finish_reason": Value::Null
                        }]
                    })),
                )
                .expect("reasoning chunk should parse");
            for frame in frames {
                bytes.extend(emitter.emit(frame).expect("frame should encode"));
            }
        }

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.reasoning_text.delta\n"));
        assert!(!sse.contains("event: response.reasoning_summary_text.delta\n"));
        assert!(sse.contains("\"delta\":\"Let\""));
        assert!(sse.contains("\"delta\":\" me think.\""));
    }

    #[test]
    fn openai_chat_provider_state_waits_for_real_tool_call_identity() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let mut frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_tool_123",
                    "model": "deepseek-v4-flash",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "function": {"arguments": "{\"path\":"}
                            }]
                        }
                    }]
                })),
            )
            .expect("arguments-first delta should parse");
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_tool_123",
                        "model": "deepseek-v4-flash",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "function": {"name": "security_scan", "arguments": "\"src\"}"}
                                }]
                            }
                        }]
                    })),
                )
                .expect("name delta should parse"),
        );

        assert!(!frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { .. }
                | CanonicalStreamEvent::ToolCallArgumentsDelta { .. }
        )));

        let identified = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_tool_123",
                    "model": "deepseek-v4-flash",
                    "choices": [{
                        "index": 0,
                        "delta": {"tool_calls": [{"index": 0, "id": "call_security_123"}]}
                    }]
                })),
            )
            .expect("id delta should parse");

        assert!(matches!(
            identified.first().map(|frame| &frame.event),
            Some(CanonicalStreamEvent::ToolCallStart { call_id, name, .. })
                if call_id == "call_security_123" && name == "security_scan"
        ));
        assert!(matches!(
            identified.get(1).map(|frame| &frame.event),
            Some(CanonicalStreamEvent::ToolCallArgumentsDelta { arguments, .. })
                if arguments == "{\"path\":\"src\"}"
        ));
    }

    #[test]
    fn openai_responses_provider_state_emits_unknown_events_for_unknown_response_types() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.future.delta",
                    "response": {
                        "id": "resp_unknown_123",
                        "model": "gpt-5.4"
                    },
                    "delta": {
                        "payload": true
                    }
                })),
            )
            .expect("unknown response event should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::UnknownEvent(ref payload)
                if payload.get("type").and_then(Value::as_str) == Some("response.future.delta")
        )));
    }

    #[test]
    fn openai_responses_provider_state_recognizes_compaction_output_without_index() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let raw_event = json!({
            "type": "response.output_item.done",
            "item": {
                "type": "compaction",
                "encrypted_content": "ENCRYPTED_CONTEXT_COMPACTION_SUMMARY"
            }
        });
        let frames = state
            .push_line(&report_context, data_line(raw_event.clone()))
            .expect("compaction output item should parse");

        assert!(frames.iter().any(|frame| matches!(
            &frame.event,
            CanonicalStreamEvent::OpenAiResponsesOutputItem {
                output_index: None,
                item,
                raw_event: emitted_event,
            } if item["type"] == "compaction" && emitted_event == &raw_event
        )));
        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_))));

        let terminal = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp-compact",
                        "usage": {
                            "input_tokens": 0,
                            "output_tokens": 0,
                            "total_tokens": 0
                        }
                    }
                })),
            )
            .expect("completed response should parse");
        assert!(terminal
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::Finish { .. })));
        assert!(!terminal
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_))));
    }

    #[test]
    fn openai_responses_provider_state_maps_tool_search_output_items() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        for event in [
            json!({
                "type": "response.output_item.added",
                "response_id": "resp_tool_search",
                "output_index": 0,
                "item": {
                    "type": "tool_search_call",
                    "id": "tsc_123",
                    "call_id": "call_123",
                    "execution": "client",
                    "arguments": {"goal": "find shipping tools"},
                    "status": "completed"
                }
            }),
            json!({
                "type": "response.output_item.done",
                "response_id": "resp_tool_search",
                "output_index": 1,
                "item": {
                    "type": "tool_search_output",
                    "id": "tso_123",
                    "call_id": "call_123",
                    "execution": "client",
                    "tools": [{"type": "function", "name": "get_shipping_eta"}],
                    "status": "completed"
                }
            }),
        ] {
            frames.extend(
                state
                    .push_line(&report_context, data_line(event))
                    .expect("tool search output item should parse"),
            );
        }

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart {
                ref call_id,
                ref name,
                ..
            } if call_id == "call_123" && name == "tool_search"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallArgumentsDelta { ref arguments, .. }
                if arguments == "{\"goal\":\"find shipping tools\"}"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolResultDelta {
                ref tool_use_id,
                name: Some(ref name),
                ref content,
                ..
            } if tool_use_id == "call_123"
                && name == "tool_search"
                && content.contains("get_shipping_eta")
        )));
    }

    #[test]
    fn openai_responses_provider_state_rejects_function_call_provenance() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.added",
                    "response_id": "resp_ptc_123",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_123",
                        "call_id": "call_123",
                        "status": "completed",
                        "name": "lookup",
                        "arguments": "{}",
                        "caller": {"type": "program", "id": "program_123"}
                    }
                })),
            )
            .expect("function call event should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::UnknownEvent(ref payload)
                if payload.get("caller").is_some()
        )));
        assert!(!frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { .. }
                | CanonicalStreamEvent::ToolCallArgumentsDelta { .. }
        )));
    }

    #[test]
    fn openai_responses_provider_state_accepts_chat_backed_function_call_metadata() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.added",
                    "response_id": "resp_chat_metadata_123",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_chat_metadata_123",
                        "call_id": "call_chat_metadata_123",
                        "status": "completed",
                        "name": "lookup",
                        "arguments": "{\"query\":\"aether\"}",
                        "internal_chat_message_metadata_passthrough": {
                            "turn_id": "turn_123"
                        },
                        "metadata": {
                            "source": "chat"
                        }
                    }
                })),
            )
            .expect("chat-backed function call event should parse");

        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_))));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart {
                index: 0,
                ref call_id,
                ref name,
            } if call_id == "call_chat_metadata_123" && name == "lookup"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallArgumentsDelta {
                index: 0,
                ref arguments,
            } if arguments == "{\"query\":\"aether\"}"
        )));
    }

    #[test]
    fn openai_responses_provider_state_rejects_unpaired_function_call_metadata() {
        let mut state = OpenAIResponsesProviderState::default();
        let frames = state
            .push_line(
                &json!({}),
                data_line(json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_metadata_only_123",
                        "call_id": "call_metadata_only_123",
                        "status": "completed",
                        "name": "lookup",
                        "arguments": "{}",
                        "metadata": {"semantic": true}
                    }
                })),
            )
            .expect("function call event should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::UnknownEvent(ref payload)
                if payload.get("metadata").is_some()
        )));
        assert!(!frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { .. }
                | CanonicalStreamEvent::ToolCallArgumentsDelta { .. }
        )));
    }

    #[test]
    fn openai_responses_provider_state_rejects_chat_metadata_for_non_openai_clients() {
        let mut state = OpenAIResponsesProviderState::default();
        let frames = state
            .push_line(
                &json!({"client_api_format": "claude:messages"}),
                data_line(json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_chat_metadata_123",
                        "call_id": "call_chat_metadata_123",
                        "status": "completed",
                        "name": "lookup",
                        "arguments": "{}",
                        "metadata": {"source": "chat"},
                        "internal_chat_message_metadata_passthrough": {
                            "turn_id": "turn_123"
                        }
                    }
                })),
            )
            .expect("function call event should parse");

        assert!(frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent(_))));
    }

    #[test]
    fn openai_responses_provider_state_treats_failed_event_as_terminal() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.failed",
                    "response": {
                        "id": "resp_failed_123",
                        "model": "gpt-5.4",
                        "status": "failed",
                        "error": {
                            "message": "policy failure",
                            "type": "invalid_request_error",
                            "code": "cyber_policy"
                        }
                    }
                })),
            )
            .expect("failed response event should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::UnknownEvent(ref payload)
                if payload.get("type").and_then(Value::as_str) == Some("response.failed")
        )));
        assert!(state
            .finish(&report_context)
            .expect("terminal failure should not synthesize completion")
            .is_empty());
    }

    #[test]
    fn openai_usage_derives_missing_input_tokens_from_total() {
        let usage = canonical_usage_from_openai_usage(Some(&json!({
            "output_tokens": 177,
            "output_tokens_details": {
                "reasoning_tokens": 7,
            },
            "total_tokens": 20_612,
            "input_tokens_details": {
                "cached_tokens": 19_840,
            },
        })))
        .expect("usage should parse");

        assert_eq!(usage.input_tokens, 20_435);
        assert!(usage.input_tokens_include_cache);
        assert_eq!(usage.output_tokens, 177);
        assert_eq!(usage.cache_read_tokens, 19_840);
        assert_eq!(usage.reasoning_tokens, 7);
    }

    #[test]
    fn openai_chat_provider_state_accepts_usage_only_terminal_chunk() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let _ = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_123",
                    "object": "chat.completion.chunk",
                    "model": "gpt-5.4",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop",
                    }],
                })),
            )
            .expect("finish chunk should parse");
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "usage": {
                        "input_tokens": 26,
                        "input_tokens_details": {
                            "cached_tokens": 0,
                        },
                        "output_tokens": 144,
                        "output_tokens_details": {
                            "reasoning_tokens": 10,
                        },
                        "total_tokens": 170,
                    },
                })),
            )
            .expect("usage-only chunk should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::Finish {
                finish_reason: Some(ref reason),
                usage: Some(CanonicalUsage {
                    input_tokens: 26,
                    output_tokens: 144,
                    cache_read_tokens: 0,
                    reasoning_tokens: 10,
                    ..
                }),
            } if reason == "stop"
        )));
    }

    #[test]
    fn openai_responses_provider_state_extracts_response_completed_usage() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_063494bbd780be940169eb8191c4ec8191916347b2080805ee",
                        "object": "response",
                        "model": "gpt-5.5",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 26,
                            "input_tokens_details": {
                                "cached_tokens": 0,
                                "cache_write_tokens": 6,
                            },
                            "output_tokens": 137,
                            "output_tokens_details": {
                                "reasoning_tokens": 0,
                            },
                            "total_tokens": 163,
                        },
                    },
                    "sequence_number": 139,
                })),
            )
            .expect("completed event should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::Finish {
                usage: Some(CanonicalUsage {
                    input_tokens: 26,
                    output_tokens: 137,
                    cache_creation_tokens: 6,
                    cache_read_tokens: 0,
                    ..
                }),
                ..
            }
        )));
    }

    #[test]
    fn openai_responses_client_emitter_emits_doc_like_text_events() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let start = CanonicalStreamFrame {
            id: "chatcmpl_stream_123".to_string(),
            model: "gpt-5.4".to_string(),
            event: CanonicalStreamEvent::Start,
        };
        let text = CanonicalStreamFrame {
            id: "chatcmpl_stream_123".to_string(),
            model: "gpt-5.4".to_string(),
            event: CanonicalStreamEvent::TextDelta("Hello".to_string()),
        };
        let finish = CanonicalStreamFrame {
            id: "chatcmpl_stream_123".to_string(),
            model: "gpt-5.4".to_string(),
            event: CanonicalStreamEvent::Finish {
                finish_reason: Some("stop".to_string()),
                usage: Some(CanonicalUsage {
                    input_tokens: 1,
                    output_tokens: 2,
                    total_tokens: 3,
                    ..CanonicalUsage::default()
                }),
            },
        };

        let mut bytes = emitter.emit(start).expect("start should encode");
        bytes.extend(emitter.emit(text).expect("text should encode"));
        bytes.extend(emitter.emit(finish).expect("finish should encode"));

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.created\n"));
        assert!(sse.contains("event: response.in_progress\n"));
        assert!(sse.contains("event: response.output_item.added\n"));
        assert!(sse.contains("event: response.content_part.added\n"));
        assert!(sse.contains("event: response.output_text.delta\n"));
        assert!(sse.contains("event: response.output_text.done\n"));
        assert!(sse.contains("event: response.content_part.done\n"));
        assert!(sse.contains("event: response.output_item.done\n"));
        assert!(sse.contains("event: response.completed\n"));
        assert!(sse.contains("\"response_id\":\"resp_stream_123\""));
        assert!(sse.contains("\"item_id\":\"msg_aether_"));
        assert!(sse.contains("\"text\":\"Hello\""));
        assert!(sse.contains("\"output_text\":\"Hello\""));
        assert!(sse.contains("\"created_at\":"));
        assert!(sse.contains("\"completed_at\":"));
        assert_eq!(response_sequence_numbers(&sse), (1..=9).collect::<Vec<_>>());
    }

    #[test]
    fn openai_responses_client_emitter_forwards_failed_unknown_event() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_failed_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::UnknownEvent(json!({
                    "type": "response.failed",
                    "response": {
                        "id": "resp_failed_123",
                        "model": "gpt-5.4",
                        "status": "failed",
                        "error": {
                            "message": "policy failure",
                            "type": "invalid_request_error",
                            "code": "cyber_policy"
                        }
                    }
                })),
            })
            .expect("failed response event should encode");
        let mut all = bytes;
        all.extend(
            emitter
                .finish()
                .expect("failed stream should not synthesize completion"),
        );

        let sse = String::from_utf8(all).expect("sse should be utf8");
        assert!(sse.contains("event: response.failed\n"));
        assert!(sse.contains("\"message\":\"policy failure\""));
        assert!(!sse.contains("event: response.completed\n"));
    }

    #[test]
    fn openai_responses_client_emitter_keeps_text_item_id_stable_after_text_started() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "msg_first".to_string(),
                model: "claude-haiku-4-5-20251001".to_string(),
                event: CanonicalStreamEvent::TextDelta("Hel".to_string()),
            })
            .expect("first text should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "msg_second".to_string(),
                    model: "claude-haiku-4-5-20251001".to_string(),
                    event: CanonicalStreamEvent::TextDelta("lo".to_string()),
                })
                .expect("second text should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("\"item_id\":\"msg_aether_"));
        assert!(!sse.contains("msg_second_msg"));
    }

    #[test]
    fn openai_responses_provider_state_accepts_done_events_without_deltas() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.created",
                        "response": {
                            "id": "resp_123",
                            "model": "gpt-5.4",
                        }
                    })),
                )
                .expect("created should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.output_text.done",
                        "response_id": "resp_123",
                        "output_index": 0,
                        "item_id": "resp_123_msg",
                        "content_index": 0,
                        "text": "Hello",
                    })),
                )
                .expect("text done should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.function_call_arguments.done",
                        "response_id": "resp_123",
                        "output_index": 1,
                        "item_id": "call_123",
                        "call_id": "call_123",
                        "arguments": "{\"city\":\"SF\"}",
                    })),
                )
                .expect("arguments done should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_123",
                            "object": "response",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [{
                                "type": "message",
                                "id": "resp_123_msg",
                                "role": "assistant",
                                "status": "completed",
                                "content": [{
                                    "type": "output_text",
                                    "text": "Hello",
                                    "annotations": [],
                                }]
                            }, {
                                "type": "function_call",
                                "id": "call_123",
                                "call_id": "call_123",
                                "name": "get_weather",
                                "arguments": "{\"city\":\"SF\"}",
                            }],
                            "usage": {
                                "input_tokens": 1,
                                "output_tokens": 2,
                                "total_tokens": 3,
                            }
                        }
                    })),
                )
                .expect("completed should parse"),
        );

        assert!(matches!(
            frames.first().map(|frame| &frame.event),
            Some(CanonicalStreamEvent::Start)
        ));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::TextDelta(ref text) if text == "Hello"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { ref call_id, .. } if call_id == "call_123"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallArgumentsDelta { ref arguments, .. }
                if arguments == "{\"city\":\"SF\"}"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::Finish {
                finish_reason: Some(ref reason),
                usage: Some(CanonicalUsage {
                    input_tokens: 1,
                    output_tokens: 2,
                    total_tokens: 3,
                    ..
                }),
            } if reason == "tool_calls"
        )));
    }

    #[test]
    fn openai_responses_provider_state_accepts_refusal_events() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.refusal.delta",
                        "response_id": "resp_refusal_123",
                        "output_index": 0,
                        "item_id": "msg_refusal_123",
                        "content_index": 0,
                        "delta": "I can't",
                    })),
                )
                .expect("refusal delta should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.refusal.done",
                        "response_id": "resp_refusal_123",
                        "output_index": 0,
                        "item_id": "msg_refusal_123",
                        "content_index": 0,
                        "refusal": "I can't help with that.",
                    })),
                )
                .expect("refusal done should parse"),
        );

        assert!(frames.iter().any(|frame| matches!(
            &frame.event,
            CanonicalStreamEvent::TextDelta(text) if text == "I can't"
        )));
        assert!(frames.iter().any(|frame| matches!(
            &frame.event,
            CanonicalStreamEvent::TextDelta(text) if text == " help with that."
        )));
    }

    #[test]
    fn openai_responses_provider_state_does_not_duplicate_text_snapshot_deltas() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        for event in [
            json!({
                "type": "response.output_text.delta",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "delta": {
                    "text": "Hello",
                }
            }),
            json!({
                "type": "response.output_text.delta",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "delta": {
                    "text": "Hello world",
                }
            }),
            json!({
                "type": "response.output_text.delta",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "delta": {
                    "text": "Hello",
                }
            }),
            json!({
                "type": "response.output_text.done",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "text": "Hello world",
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_snapshot_delta",
                    "object": "response",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "id": "msg_snapshot_delta",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{
                            "type": "output_text",
                            "text": "Hello world",
                            "annotations": [],
                        }]
                    }],
                }
            }),
        ] {
            frames.extend(
                state
                    .push_line(&report_context, data_line(event))
                    .expect("responses text event should parse"),
            );
        }

        let text = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "Hello world");
    }

    #[test]
    fn openai_responses_provider_state_dedupes_text_snapshots_per_output_item() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        for event in [
            json!({
                "type": "response.output_text.delta",
                "response_id": "resp_multi_message",
                "output_index": 0,
                "item_id": "msg_1",
                "content_index": 0,
                "delta": "First message.",
            }),
            json!({
                "type": "response.output_text.done",
                "response_id": "resp_multi_message",
                "output_index": 0,
                "item_id": "msg_1",
                "content_index": 0,
                "text": "First message.",
            }),
            json!({
                "type": "response.output_item.done",
                "response_id": "resp_multi_message",
                "output_index": 0,
                "item": {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": "First message.",
                    }],
                },
            }),
            json!({
                "type": "response.output_text.delta",
                "response_id": "resp_multi_message",
                "output_index": 1,
                "item_id": "msg_2",
                "content_index": 0,
                "delta": "Second message.",
            }),
            json!({
                "type": "response.output_text.done",
                "response_id": "resp_multi_message",
                "output_index": 1,
                "item_id": "msg_2",
                "content_index": 0,
                "text": "Second message.",
            }),
            json!({
                "type": "response.content_part.done",
                "response_id": "resp_multi_message",
                "output_index": 1,
                "item_id": "msg_2",
                "content_index": 0,
                "part": {
                    "type": "output_text",
                    "text": "Second message.",
                },
            }),
            json!({
                "type": "response.output_item.done",
                "response_id": "resp_multi_message",
                "output_index": 1,
                "item": {
                    "type": "message",
                    "id": "msg_2",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": "Second message.",
                    }],
                },
            }),
        ] {
            frames.extend(
                state
                    .push_line(&report_context, data_line(event))
                    .expect("responses text event should parse"),
            );
        }

        let text = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "First message.Second message.");
    }

    #[test]
    fn openai_responses_provider_state_replays_gemini_signature_carrier_to_client() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let signature = "skip_thought_signature_validator";
        let carrier = encode_gemini_tool_signature_carrier(signature)
            .expect("signature carrier should encode");
        let reasoning_item = json!({
            "type": "reasoning",
            "id": "rs_signature_0",
            "status": "completed",
            "encrypted_content": carrier,
            "summary": []
        });
        let events = [
            json!({
                "type": "response.output_item.added",
                "response_id": "resp_signed_fallback",
                "output_index": 0,
                "item": reasoning_item
            }),
            json!({
                "type": "response.output_item.done",
                "response_id": "resp_signed_fallback",
                "output_index": 0,
                "item": reasoning_item
            }),
            json!({
                "type": "response.output_item.added",
                "response_id": "resp_signed_fallback",
                "output_index": 1,
                "item": {
                    "type": "function_call",
                    "id": "fc_signed_1",
                    "call_id": "call_signed_1",
                    "name": "fabric_exec",
                    "arguments": "{\"code\":\"return 1\"}",
                    "status": "completed"
                }
            }),
        ];
        let mut frames = Vec::new();
        for event in events {
            frames.extend(
                state
                    .push_line(&report_context, data_line(event))
                    .expect("Responses event should parse"),
            );
        }

        let signature_index = frames
            .iter()
            .position(|frame| {
                matches!(
                    frame.event,
                    CanonicalStreamEvent::ToolCallSignature {
                        index: 1,
                        ref signature
                    } if signature == "skip_thought_signature_validator"
                )
            })
            .expect("signature event should be restored");
        let call_index = frames
            .iter()
            .position(|frame| {
                matches!(
                    frame.event,
                    CanonicalStreamEvent::ToolCallStart { index: 1, .. }
                )
            })
            .expect("tool call should be emitted");
        assert!(signature_index < call_index);
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(
                    frame.event,
                    CanonicalStreamEvent::ToolCallSignature { .. }
                ))
                .count(),
            1,
            "added and done snapshots must not duplicate the signature"
        );

        let mut emitter = GeminiClientEmitter::default();
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend(emitter.emit(frame).expect("Gemini frame should encode"));
        }
        let sse = String::from_utf8(bytes).expect("Gemini SSE should be UTF-8");
        assert!(sse.contains("\"name\":\"fabric_exec\""));
        assert!(sse.contains("\"thoughtSignature\":\"skip_thought_signature_validator\""));
    }

    #[test]
    fn openai_responses_provider_state_delays_arguments_until_tool_name_is_known() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let arguments = r#"{"file_path":"D:/projects/UIAutoTest/docs/prd/msr.md","offset":0,"limit":2000,"pages":""}"#;
        let mut frames = Vec::new();

        let delta_frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.function_call_arguments.delta",
                    "response_id": "resp_read_123",
                    "output_index": 0,
                    "item_id": "fc_read_123",
                    "delta": arguments,
                })),
            )
            .expect("arguments delta should parse");

        assert!(matches!(
            delta_frames.first().map(|frame| &frame.event),
            Some(CanonicalStreamEvent::Start)
        ));
        assert!(!delta_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { .. }
                | CanonicalStreamEvent::ToolCallArgumentsDelta { .. }
        )));
        frames.extend(delta_frames);

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.function_call_arguments.done",
                        "response_id": "resp_read_123",
                        "output_index": 0,
                        "item_id": "fc_read_123",
                        "item": {
                            "type": "function_call",
                            "id": "fc_read_123",
                            "call_id": "call_read_123",
                            "name": "Read",
                            "arguments": arguments,
                        }
                    })),
                )
                .expect("arguments done should parse"),
        );

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart {
                ref call_id,
                ref name,
                ..
            } if call_id == "call_read_123" && name == "Read"
        )));
        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallArgumentsDelta {
                ref arguments,
                ..
            } if arguments.contains(r#""pages":"""#)
        )));

        let mut emitter = ClaudeClientEmitter::default();
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend(emitter.emit(frame).expect("claude frame should encode"));
        }
        bytes.extend(
            emitter
                .finish()
                .expect("claude stream finish should encode"),
        );
        let sse = String::from_utf8(bytes).expect("claude sse should be utf8");

        assert!(sse.contains("\"name\":\"Read\""));
        assert!(sse.contains("\\\"limit\\\":2000"));
        assert!(!sse.contains("\\\"pages\\\":\\\"\\\""));
    }

    #[test]
    fn openai_responses_provider_state_resolves_done_only_namespace_identity() {
        let report_context = json!({
            "original_request_body": {
                "tools": [
                    {
                        "type": "function",
                        "name": "write_report",
                        "parameters": {"type": "object"}
                    },
                    {
                        "type": "namespace",
                        "name": "reports",
                        "description": "Reporting tools",
                        "tools": [{
                            "type": "function",
                            "name": "write_report",
                            "parameters": {"type": "object"}
                        }]
                    }
                ]
            }
        });
        let expected_alias = NamespaceToolAliases::from_report_context(&report_context)
            .chat_name("reports", "write_report")
            .expect("namespace alias")
            .to_string();
        let mut state = OpenAIResponsesProviderState::default();

        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": "resp_done_only_namespace",
                    "output_index": 0,
                    "item_id": "fc_done_only_namespace",
                    "call_id": "call_done_only_namespace",
                    "namespace": "reports",
                    "name": "write_report",
                    "arguments": "{}"
                })),
            )
            .expect("done-only namespace call should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart {
                ref call_id,
                ref name,
                ..
            } if call_id == "call_done_only_namespace" && name == &expected_alias
        )));
    }

    #[test]
    fn openai_responses_provider_state_keeps_namespace_alias_until_delayed_call_id() {
        let report_context = json!({
            "original_request_body": {
                "tools": [
                    {
                        "type": "function",
                        "name": "write_report",
                        "parameters": {"type": "object"}
                    },
                    {
                        "type": "namespace",
                        "name": "reports",
                        "description": "Reporting tools",
                        "tools": [{
                            "type": "function",
                            "name": "write_report",
                            "parameters": {"type": "object"}
                        }]
                    }
                ]
            }
        });
        let expected_alias = NamespaceToolAliases::from_report_context(&report_context)
            .chat_name("reports", "write_report")
            .expect("namespace alias")
            .to_string();
        let mut state = OpenAIResponsesProviderState::default();

        let added = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.added",
                    "response_id": "resp_delayed_namespace",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_delayed_namespace",
                        "namespace": "reports",
                        "name": "write_report",
                        "arguments": ""
                    }
                })),
            )
            .expect("namespace item should parse");
        assert!(!added
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::ToolCallStart { .. })));

        let done = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": "resp_delayed_namespace",
                    "output_index": 0,
                    "item_id": "fc_delayed_namespace",
                    "call_id": "call_delayed_namespace",
                    "name": "write_report",
                    "arguments": "{\"path\":\"reports/finding.md\"}"
                })),
            )
            .expect("delayed namespace call identity should parse");

        assert!(done.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart {
                ref call_id,
                ref name,
                ..
            } if call_id == "call_delayed_namespace" && name == &expected_alias
        )));
        assert!(!done.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { ref name, .. }
                if name == "write_report" && name != &expected_alias
        )));
    }

    #[test]
    fn openai_responses_provider_state_waits_for_call_id_distinct_from_item_id() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});

        let item_frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.added",
                    "response_id": "resp_delayed_call_id",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_delayed_call_id",
                        "name": "Read",
                        "arguments": ""
                    }
                })),
            )
            .expect("function-call item should parse");
        assert!(!item_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { .. }
                | CanonicalStreamEvent::ToolCallArgumentsDelta { .. }
        )));

        let delta_frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.function_call_arguments.delta",
                    "response_id": "resp_delayed_call_id",
                    "output_index": 0,
                    "item_id": "fc_delayed_call_id",
                    "delta": "{\"path\":"
                })),
            )
            .expect("arguments delta should be buffered");
        assert!(!delta_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { .. }
                | CanonicalStreamEvent::ToolCallArgumentsDelta { .. }
        )));

        let identity_frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": "resp_delayed_call_id",
                    "output_index": 0,
                    "item_id": "fc_delayed_call_id",
                    "item": {
                        "type": "function_call",
                        "id": "fc_delayed_call_id",
                        "call_id": "call_delayed_call_id",
                        "name": "Read",
                        "arguments": "{\"path\":\"src/lib.rs\"}"
                    },
                    "arguments": "{\"path\":\"src/lib.rs\"}"
                })),
            )
            .expect("real call identity should flush buffered arguments");

        assert!(identity_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart {
                ref call_id,
                ref name,
                ..
            } if call_id == "call_delayed_call_id" && name == "Read"
        )));
        assert!(!identity_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallStart { ref call_id, .. }
                if call_id == "fc_delayed_call_id"
        )));
        assert!(identity_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolCallArgumentsDelta { ref arguments, .. }
                if arguments == "{\"path\":\"src/lib.rs\"}"
        )));
    }

    #[test]
    fn openai_responses_provider_state_parses_function_call_output_as_tool_result() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.created",
                        "response": {
                            "id": "resp_123",
                            "model": "gpt-5.4",
                        }
                    })),
                )
                .expect("created should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.function_call_output.done",
                        "response_id": "resp_123",
                        "output_index": 2,
                        "call_id": "call_123",
                        "name": "lookup",
                        "output": {"ok": true},
                    })),
                )
                .expect("tool result should parse"),
        );

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolResultDelta {
                index: 2,
                ref tool_use_id,
                name: Some(ref name),
                ref content,
            } if tool_use_id == "call_123" && name == "lookup" && content == "{\"ok\":true}"
        )));
    }

    #[test]
    fn openai_responses_provider_state_ignores_hosted_tool_progress_events() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        for event_type in [
            "response.local_shell_call.in_progress",
            "response.local_shell_call.running",
            "response.local_shell_call.completed",
            "response.apply_patch_call.in_progress",
            "response.apply_patch_call.completed",
            "response.computer_call.in_progress",
            "response.computer_call.completed",
        ] {
            frames.extend(
                state
                    .push_line(
                        &report_context,
                        data_line(json!({
                            "type": event_type,
                            "response_id": "resp_123",
                            "output_index": 0,
                            "item_id": "call_123",
                        })),
                    )
                    .expect("hosted tool progress event should parse"),
            );
        }

        assert!(frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::Start)));
        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::UnknownEvent { .. })));
    }

    #[test]
    fn openai_responses_provider_state_parses_hosted_tool_output_as_tool_result() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.local_shell_call_output.done",
                    "response_id": "resp_123",
                    "output_index": 3,
                    "call_id": "call_shell_123",
                    "output": {
                        "stdout": "ok\n",
                        "stderr": "",
                        "outcome": "success"
                    },
                })),
            )
            .expect("hosted tool result should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ToolResultDelta {
                index: 3,
                ref tool_use_id,
                name: Some(ref name),
                ref content,
            } if tool_use_id == "call_shell_123"
                && name == "local_shell"
                && content.contains("\"stdout\":\"ok\\n\"")
        )));
    }

    #[test]
    fn openai_responses_provider_state_preserves_image_generation_calls() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_img_123",
                        "model": "gpt-image-2",
                        "output": [{
                            "id": "ig_123",
                            "type": "image_generation_call",
                            "status": "completed",
                            "output_format": "png",
                            "result": "aGVsbG8="
                        }],
                        "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
                    }
                })),
            )
            .expect("completed event should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ImageGenerationCall {
                index: 0,
                ref item,
            } if item["type"] == json!("image_generation_call")
                && item["result"] == json!("aGVsbG8=")
        )));
    }

    #[test]
    fn openai_responses_provider_state_waits_for_final_image_generation_item() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});

        let added_frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {
                        "id": "ig_123",
                        "type": "image_generation_call",
                        "status": "generating",
                        "output_format": "png",
                        "result": "early"
                    }
                })),
            )
            .expect("added event should parse");

        assert!(!added_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ImageGenerationCall { .. }
        )));

        let done_frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "id": "ig_123",
                        "type": "image_generation_call",
                        "status": "completed",
                        "output_format": "png",
                        "result": "final"
                    }
                })),
            )
            .expect("done event should parse");

        assert!(done_frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ImageGenerationCall {
                index: 0,
                ref item,
            } if item["status"] == json!("completed") && item["result"] == json!("final")
        )));
    }

    #[test]
    fn openai_responses_client_emitter_emits_image_generation_call_events() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_img_123".to_string(),
                model: "gpt-image-2".to_string(),
                event: CanonicalStreamEvent::ImageGenerationCall {
                    index: 0,
                    item: json!({
                        "id": "ig_123",
                        "type": "image_generation_call",
                        "status": "completed",
                        "output_format": "png",
                        "result": "aGVsbG8="
                    }),
                },
            })
            .expect("image event should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_img_123".to_string(),
                    model: "gpt-image-2".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.output_item.done\n"));
        assert!(sse.contains("\"type\":\"image_generation_call\""));
        assert!(sse.contains("\"result\":\"aGVsbG8=\""));
        assert!(sse.contains("\"output\":["));
        assert!(sse.contains("\"id\":\"ig_123\""));
    }

    #[test]
    fn openai_responses_client_emitter_emits_function_call_output_events() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::ToolResultDelta {
                    index: 1,
                    tool_use_id: "call_123".to_string(),
                    name: Some("lookup".to_string()),
                    content: "{\"ok\":true}".to_string(),
                },
            })
            .expect("tool result should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_123".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.function_call_output.delta\n"));
        assert!(sse.contains("\"type\":\"function_call_output\""));
        assert!(sse.contains("\"call_id\":\"call_123\""));
        assert!(sse.contains("\"output\":\"{\\\"ok\\\":true}\""));
    }

    #[test]
    fn openai_responses_client_emitter_keeps_call_id_distinct_and_stable() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_tool_identity_123".to_string(),
                model: "deepseek-v4-flash".to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_security_123".to_string(),
                    name: "security_scan".to_string(),
                },
            })
            .expect("tool start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_tool_identity_123".to_string(),
                    model: "deepseek-v4-flash".to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: 0,
                        arguments: "{\"depth\":\"deep\"}".to_string(),
                    },
                })
                .expect("tool arguments should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_tool_identity_123".to_string(),
                    model: "deepseek-v4-flash".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("tool_calls".to_string()),
                        usage: None,
                    },
                })
                .expect("tool finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let item_id = "fc_tool_identity_123_0";
        assert!(sse.contains(&format!("\"id\":\"{item_id}\"")));
        assert!(sse.contains(&format!("\"item_id\":\"{item_id}\"")));
        assert!(sse.contains("\"call_id\":\"call_security_123\""));
        assert!(!sse.contains("\"id\":\"call_security_123\""));
        assert!(
            sse.find("event: response.output_item.added")
                < sse.find("event: response.function_call_arguments.delta")
        );
        assert!(
            sse.find("event: response.function_call_arguments.delta")
                < sse.find("event: response.function_call_arguments.done")
        );
        assert!(
            sse.find("event: response.function_call_arguments.done")
                < sse.find("event: response.output_item.done")
        );
        assert!(
            sse.find("event: response.output_item.done") < sse.find("event: response.completed")
        );
    }

    /// 验证调用前到达的 Gemini 签名在 Responses 流中先于函数调用 carrier 输出。
    #[test]
    fn openai_responses_client_emitter_carries_gemini_tool_signature() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_signed_tool_123".to_string(),
                model: "gemini-3-flash-preview".to_string(),
                event: CanonicalStreamEvent::ToolCallSignature {
                    index: 0,
                    signature: "opaque-tool-signature".to_string(),
                },
            })
            .expect("tool signature should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_signed_tool_123".to_string(),
                    model: "gemini-3-flash-preview".to_string(),
                    event: CanonicalStreamEvent::ToolCallStart {
                        index: 0,
                        call_id: "call_123".to_string(),
                        name: "lookup".to_string(),
                    },
                })
                .expect("tool call should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_signed_tool_123".to_string(),
                    model: "gemini-3-flash-preview".to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: 0,
                        arguments: "{\"query\":\"rust\"}".to_string(),
                    },
                })
                .expect("tool arguments should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_signed_tool_123".to_string(),
                    model: "gemini-3-flash-preview".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("tool_calls".to_string()),
                        usage: None,
                    },
                })
                .expect("tool finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let carrier = encode_gemini_tool_signature_carrier("opaque-tool-signature")
            .expect("signature carrier");
        let carrier_index = sse.find(&carrier).expect("carrier in Responses stream");
        let call_index = sse
            .find("\"call_id\":\"call_123\"")
            .expect("function call in Responses stream");
        assert!(carrier_index < call_index);
        assert!(sse.contains("\"encrypted_content\""));
        assert!(sse.contains("event: response.completed\n"));
    }

    /// 验证调用后到达的 Gemini 签名使用 previous 方向并保持晚于函数调用。
    #[test]
    fn openai_responses_client_emitter_carries_late_gemini_tool_signature() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_late_signed_tool_123".to_string(),
                model: "gemini-3-flash-preview".to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_123".to_string(),
                    name: "lookup".to_string(),
                },
            })
            .expect("tool call should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_late_signed_tool_123".to_string(),
                    model: "gemini-3-flash-preview".to_string(),
                    event: CanonicalStreamEvent::ToolCallSignature {
                        index: 0,
                        signature: "opaque-late-tool-signature".to_string(),
                    },
                })
                .expect("late tool signature should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_late_signed_tool_123".to_string(),
                    model: "gemini-3-flash-preview".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("tool_calls".to_string()),
                        usage: None,
                    },
                })
                .expect("tool finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let carrier = encode_gemini_tool_signature_carrier_with_direction(
            "opaque-late-tool-signature",
            GeminiToolSignatureCarrierDirection::Previous,
        )
        .expect("late signature carrier");
        let call_index = sse
            .find("\"call_id\":\"call_123\"")
            .expect("function call in Responses stream");
        let carrier_index = sse
            .find(&carrier)
            .expect("late carrier in Responses stream");
        assert!(call_index < carrier_index);
        assert!(sse.contains("event: response.completed\n"));
    }

    /// 验证真实 Gemini 流经 Responses SSE 与历史输入后，函数调用签名仍能回到 Gemini 请求。
    #[test]
    fn gemini_stream_tool_signature_roundtrips_through_responses_history() {
        let report_context = json!({});
        let mut provider =
            crate::formats::gemini::generate_content::stream::GeminiProviderState::default();
        let frames = provider
            .push_line(
                &report_context,
                data_line(json!({
                    "responseId": "resp_stream_signature_roundtrip",
                    "modelVersion": "gemini-3-flash-preview",
                    "candidates": [{
                        "index": 0,
                        "content": {
                            "parts": [{
                                "functionCall": {
                                    "id": "call_weather",
                                    "name": "get_weather",
                                    "args": {"city": "Shanghai"}
                                },
                                "thoughtSignature": "opaque-stream-tool-signature"
                            }]
                        },
                        "finishReason": "STOP"
                    }]
                })),
            )
            .expect("Gemini stream should parse");

        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend(emitter.emit(frame).expect("Responses frame should encode"));
        }
        let completed = String::from_utf8(bytes)
            .expect("Responses SSE should be UTF-8")
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
            .find(|event| event["type"] == "response.completed")
            .expect("Responses stream should contain a completed event");
        let mut input = completed["response"]["output"]
            .as_array()
            .expect("completed response output")
            .clone();
        input.push(json!({
            "type": "function_call_output",
            "call_id": "call_weather",
            "output": "sunny"
        }));

        let converted = crate::formats::registry::convert_request_pure(
            "openai:responses",
            "gemini:generate_content",
            &json!({"model": "gemini-3-flash-preview", "input": input}),
        )
        .expect("Responses history should convert back to Gemini")
        .value;
        assert_eq!(
            converted["contents"][0]["parts"][0]["thoughtSignature"],
            "opaque-stream-tool-signature"
        );
    }

    #[test]
    fn openai_responses_client_emitter_emits_web_search_call_item() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_123".to_string(),
                model: "gpt-5-5-low".to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_ws_1".to_string(),
                    name: "web_search".to_string(),
                },
            })
            .expect("tool start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_123".to_string(),
                    model: "gpt-5-5-low".to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: 0,
                        arguments: r#"{"query":"today tech"}"#.to_string(),
                    },
                })
                .expect("arguments should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_123".to_string(),
                    model: "gpt-5-5-low".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("tool_calls".to_string()),
                        usage: None,
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.output_item.added\n"));
        assert!(sse.contains(r#""type":"web_search_call""#));
        assert!(sse.contains(r#""status":"in_progress""#));
        assert!(sse.contains(r#""query":"""#));
        assert!(sse.contains(r#""type":"search""#));
        assert!(sse.contains("event: response.output_item.done\n"));
        assert!(sse.contains(r#""query":"today tech""#));
        assert!(!sse.contains("response.function_call_arguments.delta"));
    }

    #[test]
    fn openai_responses_client_emitter_keeps_client_declared_web_search_function_as_function_call()
    {
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&json!({
            "original_request_body": {
                "tools": [{
                    "type": "function",
                    "name": "web_search",
                    "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
                }]
            }
        }));
        let mut bytes = Vec::new();
        for event in [
            CanonicalStreamEvent::ToolCallStart {
                index: 0,
                call_id: "call_ws_1".to_string(),
                name: "web_search".to_string(),
            },
            CanonicalStreamEvent::ToolCallArgumentsDelta {
                index: 0,
                arguments: r#"{"query":"today tech"}"#.to_string(),
            },
            CanonicalStreamEvent::Finish {
                finish_reason: Some("tool_calls".to_string()),
                usage: None,
            },
        ] {
            bytes.extend(
                emitter
                    .emit(CanonicalStreamFrame {
                        id: "resp_123".to_string(),
                        model: "gemini-3.8-flash".to_string(),
                        event,
                    })
                    .expect("event should encode"),
            );
        }

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(!sse.contains("web_search_call"));
        assert!(sse.contains(r#""type":"function_call""#));
        assert!(sse.contains(r#""call_id":"call_ws_1""#));
        assert!(sse.contains(r#""name":"web_search""#));
        assert!(sse.contains("response.function_call_arguments.delta"));
    }

    #[test]
    fn openai_responses_provider_state_accepts_legacy_outtext_delta_alias() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.created",
                        "response": {
                            "id": "resp_legacy_123",
                            "model": "gpt-5.4",
                        }
                    })),
                )
                .expect("created should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.outtext.delta",
                        "response_id": "resp_legacy_123",
                        "output_index": 0,
                        "item_id": "resp_legacy_123_msg",
                        "content_index": 0,
                        "delta": "Hello from legacy alias",
                    })),
                )
                .expect("legacy text delta should parse"),
        );

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::TextDelta(ref text) if text == "Hello from legacy alias"
        )));
    }

    #[test]
    fn openai_chat_client_emitter_emits_reasoning_content_chunks() {
        let mut emitter = OpenAIChatClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "chatcmpl_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "chatcmpl_123".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningDelta("because".to_string()),
                })
                .expect("reasoning should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("\"reasoning_content\":\"because\""));
    }

    /// reasoning-only 输出不得留下尾随分隔符；多段 reasoning 仍以 "\n\n" 分隔。
    #[test]
    fn openai_chat_client_emitter_defers_reasoning_separator_until_next_section() {
        let reasoning_content = |sse: &str| {
            sse_json_events(sse)
                .iter()
                .filter_map(|event| {
                    event
                        .pointer("/choices/0/delta/reasoning_content")
                        .and_then(Value::as_str)
                })
                .collect::<String>()
        };
        let encode = |events: Vec<CanonicalStreamEvent>| {
            let mut emitter = OpenAIChatClientEmitter::default();
            let mut bytes = Vec::new();
            for event in events {
                bytes.extend(
                    emitter
                        .emit(CanonicalStreamFrame {
                            id: "chatcmpl_sep".to_string(),
                            model: "gpt-5.4".to_string(),
                            event,
                        })
                        .expect("event should encode"),
                );
            }
            String::from_utf8(bytes).expect("sse should be utf8")
        };
        let finish = || CanonicalStreamEvent::Finish {
            finish_reason: Some("stop".to_string()),
            usage: None,
        };

        let single = encode(vec![
            CanonicalStreamEvent::ReasoningDelta("plan".to_string()),
            CanonicalStreamEvent::ReasoningSummaryDone,
            finish(),
        ]);
        assert_eq!(reasoning_content(&single), "plan", "{single}");

        let multiple = encode(vec![
            CanonicalStreamEvent::ReasoningDelta("one".to_string()),
            CanonicalStreamEvent::ReasoningSummaryDone,
            CanonicalStreamEvent::ReasoningDelta("two".to_string()),
            CanonicalStreamEvent::ReasoningSummaryDone,
            finish(),
        ]);
        assert_eq!(reasoning_content(&multiple), "one\n\ntwo", "{multiple}");
    }

    #[test]
    fn openai_chat_client_emitter_renders_image_parts_as_placeholder() {
        let mut emitter = OpenAIChatClientEmitter::default();
        let bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "chatcmpl_img_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::ContentPart(CanonicalContentPart::ImageUrl(
                    "data:image/png;base64,iVBORw0KGgo=".to_string(),
                )),
            })
            .expect("image should encode");

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("[Image]"));
    }

    #[test]
    fn openai_chat_client_emitter_normalizes_sparse_tool_call_indices() {
        let mut emitter = OpenAIChatClientEmitter::default();
        let mut bytes = Vec::new();

        for event in [
            CanonicalStreamEvent::ToolCallStart {
                index: 1,
                call_id: "call_first".to_string(),
                name: "first_tool".to_string(),
            },
            CanonicalStreamEvent::ToolCallArgumentsDelta {
                index: 1,
                arguments: "{\"first\":".to_string(),
            },
            CanonicalStreamEvent::ToolCallStart {
                index: 3,
                call_id: "call_second".to_string(),
                name: "second_tool".to_string(),
            },
            CanonicalStreamEvent::ToolCallArgumentsDelta {
                index: 3,
                arguments: "{\"second\":true}".to_string(),
            },
            CanonicalStreamEvent::ToolCallArgumentsDelta {
                index: 1,
                arguments: "true}".to_string(),
            },
        ] {
            bytes.extend(
                emitter
                    .emit(CanonicalStreamFrame {
                        id: "chatcmpl_sparse".to_string(),
                        model: "claude-opus-4-6".to_string(),
                        event,
                    })
                    .expect("tool event should encode"),
            );
        }

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert_eq!(openai_chat_tool_call_indices(&sse), vec![0, 0, 1, 1, 0]);
    }

    #[test]
    fn openai_chat_client_emitter_emits_usage_only_final_chunk() {
        let mut emitter = OpenAIChatClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "chatcmpl_789".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "chatcmpl_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::TextDelta("Hello".to_string()),
                })
                .expect("text should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "chatcmpl_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: Some(CanonicalUsage {
                            input_tokens: 1,
                            input_tokens_include_cache: true,
                            output_tokens: 2,
                            total_tokens: 3,
                            cache_creation_tokens: 5,
                            cache_read_tokens: 4,
                            reasoning_tokens: 1,
                            ..CanonicalUsage::default()
                        }),
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("\"finish_reason\":\"stop\""));
        assert!(sse.contains("\"choices\":[]"));
        assert!(sse.contains("\"prompt_tokens\":1"));
        assert!(sse.contains("\"completion_tokens\":2"));
        assert!(sse.contains("\"completion_tokens_details\":{\"reasoning_tokens\":1}"));
        assert!(sse.contains("\"cache_write_tokens\":5"));
        assert!(!sse.contains("\"cached_creation_tokens\""));
        assert!(sse.contains("\"cached_tokens\":4"));
        assert!(sse.contains("\"total_tokens\":3"));
        assert!(sse.contains("data: [DONE]\n\n"));
    }

    #[test]
    fn openai_chat_provider_state_accepts_usage_only_final_chunk() {
        let mut state = OpenAIChatProviderState::default();
        let report_context = json!({});
        let mut frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_456",
                    "object": "chat.completion.chunk",
                    "model": "gpt-5.4",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "content": "Hello",
                        },
                        "finish_reason": Value::Null,
                    }]
                })),
            )
            .expect("first chunk should parse");
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_456",
                        "object": "chat.completion.chunk",
                        "model": "gpt-5.4",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop",
                        }],
                        "usage": {},
                    })),
                )
                .expect("stop chunk should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_456",
                        "object": "chat.completion.chunk",
                        "model": "gpt-5.4",
                        "choices": [],
                        "usage": {
                            "prompt_tokens": 1,
                            "completion_tokens": 2,
                            "total_tokens": 3,
                        }
                    })),
                )
                .expect("usage chunk should parse"),
        );

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::Finish {
                finish_reason: Some(ref reason),
                usage: Some(CanonicalUsage {
                    input_tokens: 1,
                    output_tokens: 2,
                    total_tokens: 3,
                    ..
                }),
            } if reason == "stop"
        )));
    }

    #[test]
    fn openai_responses_client_emitter_includes_reasoning_in_completed_response() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_123".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningDelta("because".to_string()),
                })
                .expect("reasoning should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_123".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: Some(CanonicalUsage {
                            input_tokens: 1,
                            output_tokens: 2,
                            total_tokens: 3,
                            cache_creation_tokens: 5,
                            cache_read_tokens: 4,
                            reasoning_tokens: 1,
                            ..CanonicalUsage::default()
                        }),
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("\"type\":\"reasoning\""));
        assert!(sse.contains("\"text\":\"because\""));
        assert!(sse.contains("\"output_tokens_details\":{\"reasoning_tokens\":1}"));
        assert!(sse.contains("\"input_tokens_details\""));
        assert!(sse.contains("\"cache_write_tokens\":5"));
        assert!(!sse.contains("\"cached_creation_tokens\""));
        assert!(sse.contains("\"cached_tokens\":4"));
    }

    #[test]
    fn openai_responses_client_emitter_emits_doc_like_reasoning_events() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_456".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_456".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningDelta("step".to_string()),
                })
                .expect("reasoning should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_456".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.reasoning_text.delta\n"));
        assert!(sse.contains("event: response.reasoning_text.done\n"));
        assert!(sse.contains("\"type\":\"reasoning_text\""));
        // Raw chain-of-thought must not be duplicated onto the summary channel:
        // Codex renders both, so emitting both makes the thinking panel repeat.
        assert!(!sse.contains("event: response.reasoning_summary_text.delta\n"));
        assert!(!sse.contains("event: response.reasoning_summary_text.done\n"));
        assert!(!sse.contains("event: response.reasoning_summary_part.added\n"));
        assert!(!sse.contains("event: response.reasoning_summary_part.done\n"));
        let reasoning_item_id = openai_responses_synthetic_reasoning_item_id("resp_456", 0);
        assert!(sse.contains(&format!("\"item_id\":\"{reasoning_item_id}\"")));
        assert!(sse.contains("\"type\":\"reasoning\""));
        assert_eq!(response_sequence_numbers(&sse), (1..=7).collect::<Vec<_>>());
    }

    #[test]
    fn openai_responses_client_emitter_closes_distinct_reasoning_parts() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_789".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningDelta("alpha".to_string()),
                })
                .expect("first reasoning should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningSummaryDone,
                })
                .expect("first boundary should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningDelta("beta".to_string()),
                })
                .expect("second reasoning should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningSummaryDone,
                })
                .expect("second boundary should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_789".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        // 每个 thinking 块现在拥有独立 output_index/item，块内 content_index 从 0 重新开始。
        assert_eq!(
            response_reasoning_text_done_parts(&sse),
            vec![(0, "alpha".to_string()), (0, "beta".to_string())]
        );
        let response = terminal_response_event(&sse_json_events(&sse));
        let output = response["output"].as_array().expect("output array");
        let reasoning_items = output
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .collect::<Vec<_>>();
        assert_eq!(reasoning_items.len(), 2, "{response}");
        assert_eq!(reasoning_items[0]["content"][0]["text"], "alpha");
        assert_eq!(reasoning_items[1]["content"][0]["text"], "beta");
    }

    /// Regression: raw thinking must reach the client exactly once.
    ///
    /// Codex renders both the `content` (`reasoning_text`) and `summary`
    /// (`summary_text`) channels, so emitting the same chain-of-thought on both
    /// made its thinking panel print every line twice.
    #[test]
    fn openai_responses_client_emitter_sends_raw_thinking_once() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_once".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        for text in ["Let", " me", " think."] {
            bytes.extend(
                emitter
                    .emit(CanonicalStreamFrame {
                        id: "resp_once".to_string(),
                        model: "gpt-5.4".to_string(),
                        event: CanonicalStreamEvent::ReasoningDelta(text.to_string()),
                    })
                    .expect("reasoning delta should encode"),
            );
        }
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_once".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::ReasoningSummaryDone,
                })
                .expect("reasoning boundary should encode"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_once".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                    },
                })
                .expect("finish should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        // Each thinking chunk is streamed on exactly one channel. The same delta
        // used to be mirrored onto `reasoning_summary_text.delta`, so clients that
        // render both channels (Codex) printed every chunk twice.
        assert_eq!(
            sse.matches("event: response.reasoning_text.delta\n")
                .count(),
            3,
            "one delta event per thinking chunk: {sse}"
        );
        assert!(!sse.contains("event: response.reasoning_summary_text.delta\n"));
        assert!(!sse.contains("event: response.reasoning_summary_text.done\n"));
        assert!(!sse.contains("\"type\":\"summary_text\""));
        // The completed item carries the thinking on `content`, not `summary`.
        assert!(
            sse.contains("\"content\":[{\"type\":\"reasoning_text\",\"text\":\"Let me think.\"}]"),
            "{sse}"
        );
        assert!(sse.contains("\"summary\":[]"), "{sse}");
    }

    #[test]
    fn openai_responses_client_emitter_emits_failed_event_with_sequence_number() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let mut bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_err_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::Start,
            })
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_err_123".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::TextDelta("Hi".to_string()),
                })
                .expect("text should encode"),
        );
        bytes.extend(
            emitter
                .emit_error(json!({
                    "error": {
                        "message": "boom",
                        "type": "server_error",
                        "code": "internal",
                    }
                }))
                .expect("error should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.failed\n"));
        assert!(sse.contains("\"message\":\"boom\""));
        assert!(!sse.contains("event: response.completed\n"));
        assert_eq!(response_sequence_numbers(&sse), (1..=6).collect::<Vec<_>>());
    }

    /// R1：可见内容与部分工具参数之后失败时，终态必须携带完整累积 Response 和已知 usage，
    /// 且不得补发成功工具完成或 response.completed。
    #[test]
    fn openai_responses_client_emitter_failed_terminal_accumulates_output_tools_and_usage() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let frame = |event: CanonicalStreamEvent| CanonicalStreamFrame {
            id: "chatcmpl_partial_123".to_string(),
            model: "gpt-5.4".to_string(),
            event,
        };
        let mut bytes = emitter
            .emit(frame(CanonicalStreamEvent::Start))
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::TextDelta("hello".to_string())))
                .expect("text should encode"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_partial".to_string(),
                    name: "lookup".to_string(),
                }))
                .expect("tool start should encode"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallArgumentsDelta {
                    index: 0,
                    arguments: "{\"query\":".to_string(),
                }))
                .expect("partial arguments should encode"),
        );
        bytes.extend(
            emitter
                .emit_error(json!({
                    "error": {
                        "message": "upstream stopped",
                        "type": "server_error",
                        "code": "stream_terminal_error",
                    },
                    "response": {
                        "usage": {
                            "input_tokens": 11,
                            "output_tokens": 4,
                            "total_tokens": 15,
                        }
                    }
                }))
                .expect("failed terminal should encode"),
        );
        // 失败后再次 Finish 必须保持惰性，绝不能再发一个终态。
        assert!(emitter
            .emit(frame(CanonicalStreamEvent::Finish {
                finish_reason: Some("stop".to_string()),
                usage: None,
            }))
            .expect("post-failure finish should be inert")
            .is_empty());
        bytes.extend(
            emitter
                .finish()
                .expect("finish after failure should be inert"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let events = sse_json_events(&sse);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "response.failed")
                .count(),
            1,
            "{sse}"
        );
        assert!(!sse.contains("event: response.completed\n"), "{sse}");
        // 文本段在工具开始前已合法关闭：允许其既有 output_item.done；
        // 失败后不得再出现任何“成功工具完成”事件。
        assert!(
            !events.iter().any(|event| {
                event["type"] == "response.output_item.done"
                    && event["item"]["type"] == "function_call"
            }),
            "{sse}"
        );
        assert!(
            !sse.contains("response.function_call_arguments.done"),
            "{sse}"
        );
        assert_eq!(response_sequence_numbers(&sse), {
            let length = response_sequence_numbers(&sse).len() as u64;
            (1..=length).collect::<Vec<_>>()
        });

        let response = terminal_response_event(&events);
        assert_eq!(response["id"], "resp_partial_123");
        assert_eq!(response["object"], "response");
        assert_eq!(response["model"], "gpt-5.4");
        assert_eq!(response["status"], "failed");
        assert!(response["created_at"].is_number(), "{response}");
        assert_eq!(response["error"]["code"], "stream_terminal_error");
        assert_eq!(response["usage"]["input_tokens"], 11);
        assert_eq!(response["usage"]["output_tokens"], 4);
        assert_eq!(response["usage"]["total_tokens"], 15);
        let output = response["output"].as_array().expect("output array");
        let message = output
            .iter()
            .find(|item| item["type"] == "message")
            .expect("accumulated message item");
        // 文本段在失败前已被工具调用合法关闭，必须保留其 completed 状态。
        assert_eq!(message["status"], "completed");
        assert_eq!(message["content"][0]["text"], "hello");
        let call = output
            .iter()
            .find(|item| item["type"] == "function_call")
            .expect("accumulated partial function call");
        assert_eq!(call["call_id"], "call_partial");
        assert_eq!(call["arguments"], "{\"query\":");
        assert_eq!(call["status"], "incomplete");
    }

    /// R1：上游 response.failed 事件同样必须补全累积输出与 usage，且只保留一个终态。
    #[test]
    fn openai_responses_client_emitter_terminal_failed_event_keeps_accumulated_output() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let frame = |event: CanonicalStreamEvent| CanonicalStreamFrame {
            id: "resp_terminal_123".to_string(),
            model: "gpt-5.4".to_string(),
            event,
        };
        let mut bytes = emitter
            .emit(frame(CanonicalStreamEvent::TextDelta(
                "visible".to_string(),
            )))
            .expect("text should encode");
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_terminal_123".to_string(),
                    model: "gpt-5.4".to_string(),
                    event: CanonicalStreamEvent::UnknownEvent(json!({
                        "type": "response.failed",
                        "response": {
                            "id": "resp_terminal_123",
                            "model": "gpt-5.4",
                            "status": "failed",
                            "error": {
                                "message": "policy failure",
                                "type": "invalid_request_error",
                                "code": "cyber_policy"
                            },
                            "usage": {
                                "input_tokens": 21,
                                "output_tokens": 5,
                                "total_tokens": 26
                            }
                        }
                    })),
                })
                .expect("terminal failed event should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let events = sse_json_events(&sse);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "response.failed")
                .count(),
            1,
            "{sse}"
        );
        let response = terminal_response_event(&events);
        assert_eq!(response["status"], "failed");
        assert_eq!(response["error"]["code"], "cyber_policy");
        assert_eq!(response["usage"]["total_tokens"], 26);
        assert_eq!(response["output"][0]["content"][0]["text"], "visible");
        assert_eq!(response["output"][0]["status"], "incomplete");
        assert!(!sse.contains("event: response.completed\n"), "{sse}");
    }

    /// R1：sync 桥接的权威 failed 终态不得补发 output_item.done/成功工具完成。
    #[test]
    fn openai_responses_client_emitter_authoritative_failure_skips_success_item_events() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        emitter
            .emit(CanonicalStreamFrame {
                id: "resp_auth_123".to_string(),
                model: "gpt-5.4".to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_auth".to_string(),
                    name: "lookup".to_string(),
                },
            })
            .expect("tool start should encode");
        let authoritative = json!({
            "id": "resp_auth_123",
            "object": "response",
            "model": "gpt-5.4",
            "status": "failed",
            "error": {"message": "failed", "type": "server_error"},
            "output": [{
                "type": "function_call",
                "id": "fc_auth_123_0",
                "call_id": "call_auth",
                "name": "lookup",
                "arguments": "{\"partial\":",
                "status": "incomplete"
            }]
        });
        let bytes = emitter
            .finish_with_authoritative_response_event(authoritative.clone(), "response.failed")
            .expect("authoritative failure should encode");
        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("event: response.failed\n"), "{sse}");
        assert!(!sse.contains("event: response.output_item.done\n"), "{sse}");
        assert!(
            !sse.contains("response.function_call_arguments.done"),
            "{sse}"
        );
        assert_eq!(
            terminal_response_event(&sse_json_events(&sse)),
            authoritative
        );
    }

    /// R2：Claude 流式签名/redacted 块经 Responses 终态保留，并按顺序回放回 Claude 请求。
    #[test]
    fn claude_stream_reasoning_carriers_roundtrip_through_responses() {
        let report_context = json!({
            "provider_api_format": "claude:messages",
            "client_api_format": "openai:responses",
        });
        let mut state = ClaudeProviderState::default();
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        let mut bytes = Vec::new();
        let events = [
            json!({"type": "message_start", "message": {
                "id": "msg_carrier_1", "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 9, "output_tokens": 0}
            }}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "first"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig_one"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "redacted_thinking", "data": "redacted_data"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "thinking_delta", "thinking": "second"}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "signature_delta", "signature": "sig_two"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3,
                "content_block": {"type": "tool_use", "id": "toolu_1", "name": "lookup",
                    "input": {"query": "aether"}}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"input_tokens": 9, "output_tokens": 12}}),
            json!({"type": "message_stop"}),
        ];
        for event in events {
            for frame in state.push_line(&report_context, data_line(event)).unwrap() {
                bytes.extend(emitter.emit(frame).expect("frame should encode"));
            }
        }
        bytes.extend(emitter.finish().expect("finish should encode"));

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let terminal = terminal_response_event(&sse_json_events(&sse));
        assert_eq!(terminal["status"], "completed");
        let output = terminal["output"].as_array().expect("output array");
        let types = output
            .iter()
            .map(|item| item["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec!["reasoning", "reasoning", "reasoning", "function_call"],
            "{terminal}"
        );
        let decoded = output
            .iter()
            .map(|item| {
                item.get("encrypted_content")
                    .and_then(Value::as_str)
                    .and_then(crate::formats::openai::responses::decode_claude_reasoning_carrier)
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            decoded[0].as_ref(),
            Some(crate::formats::openai::responses::ClaudeReasoningCarrier::Signature(signature))
                if signature == "sig_one"
        ));
        assert!(matches!(
            decoded[1].as_ref(),
            Some(crate::formats::openai::responses::ClaudeReasoningCarrier::Redacted(data))
                if data == "redacted_data"
        ));
        assert!(matches!(
            decoded[2].as_ref(),
            Some(crate::formats::openai::responses::ClaudeReasoningCarrier::Signature(signature))
                if signature == "sig_two"
        ));

        // 用终态 output 作为下一轮 Responses 输入，回放到 Claude 请求。
        let mut input = output.clone();
        input.push(json!({
            "type": "function_call_output",
            "call_id": "toolu_1",
            "output": "ok",
        }));
        input.push(json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "continue"}]
        }));
        let replay = json!({
            "model": "claude-sonnet-4-5",
            "max_output_tokens": 256,
            "reasoning": {"effort": "high"},
            "input": input,
        });
        let converted = crate::formats::registry::convert_request_pure(
            "openai:responses",
            "claude:messages",
            &replay,
        )
        .expect("carrier replay should convert to Claude")
        .value;
        let contents = converted["messages"]
            .as_array()
            .expect("Claude messages array")
            .iter()
            .map(|message| {
                (
                    message["role"].as_str().unwrap_or_default(),
                    message["content"].clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(contents[0].0, "user", "{converted}");
        assert_eq!(contents[1].0, "assistant", "{converted}");
        assert_eq!(
            contents[1].1,
            json!([
                {"type": "thinking", "thinking": "first", "signature": "sig_one"},
                {"type": "redacted_thinking", "data": "redacted_data"},
                {"type": "thinking", "thinking": "second", "signature": "sig_two"},
                {"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"query": "aether"}}
            ])
        );
        let tool_result = contents.iter().find(|(role, content)| {
            *role == "user" && content.to_string().contains("\"tool_result\"")
        });
        assert!(tool_result.is_some(), "{converted}");
    }

    /// R2：Claude 同步响应（签名 + redacted + 签名）经 Responses 输出后回放回 Claude 请求。
    #[test]
    fn claude_sync_reasoning_carriers_roundtrip_through_responses() {
        let claude_response = json!({
            "id": "msg_sync_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [
                {"type": "thinking", "thinking": "sync one", "signature": "sig_sync_1"},
                {"type": "redacted_thinking", "data": "redacted_sync"},
                {"type": "thinking", "thinking": "sync two", "signature": "sig_sync_2"},
                {"type": "tool_use", "id": "toolu_sync", "name": "lookup", "input": {"q": "x"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 5, "output_tokens": 7}
        });
        let responses = crate::formats::registry::convert_response_pure(
            "claude:messages",
            "openai:responses",
            &claude_response,
        )
        .expect("Claude response with redacted thinking should convert to Responses")
        .value;
        let output = responses["output"].as_array().expect("Responses output");
        let types = output
            .iter()
            .map(|item| item["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec!["reasoning", "reasoning", "reasoning", "function_call"],
            "{responses}"
        );

        let mut input = output.clone();
        input.push(json!({
            "type": "function_call_output",
            "call_id": "toolu_sync",
            "output": "ok",
        }));
        let replay = json!({
            "model": "claude-sonnet-4-5",
            "max_output_tokens": 256,
            "reasoning": {"effort": "high"},
            "input": input,
        });
        let converted = crate::formats::registry::convert_request_pure(
            "openai:responses",
            "claude:messages",
            &replay,
        )
        .expect("sync carrier replay should convert to Claude")
        .value;
        let assistant = converted["messages"]
            .as_array()
            .expect("Claude messages")
            .iter()
            .find(|message| message["role"] == "assistant")
            .expect("assistant message");
        assert_eq!(
            assistant["content"],
            json!([
                {"type": "thinking", "thinking": "sync one", "signature": "sig_sync_1"},
                {"type": "redacted_thinking", "data": "redacted_sync"},
                {"type": "thinking", "thinking": "sync two", "signature": "sig_sync_2"},
                {"type": "tool_use", "id": "toolu_sync", "name": "lookup", "input": {"q": "x"}}
            ])
        );
    }

    /// R2：真实 provider 密文不得被误当作 Aether Claude carrier，损坏 carrier 必须 fail closed。
    #[test]
    fn responses_reasoning_carrier_replay_ignores_foreign_ciphertext_and_rejects_malformed() {
        let foreign = json!({
            "model": "claude-sonnet-4-5",
            "max_output_tokens": 64,
            "input": [{
                "type": "reasoning",
                "id": "rs_provider",
                "encrypted_content": "real-openai-opaque-ciphertext",
                "content": [{"type": "reasoning_text", "text": "opaque"}]
            }]
        });
        let converted = crate::formats::registry::convert_request_pure(
            "openai:responses",
            "claude:messages",
            &foreign,
        )
        .expect("foreign ciphertext remains opaque provider data");
        assert!(!converted
            .value
            .to_string()
            .contains("real-openai-opaque-ciphertext"));
        let malformed = json!({
            "model": "claude-sonnet-4-5",
            "max_output_tokens": 64,
            "input": [{
                "type": "reasoning",
                "encrypted_content": "aether-claude-reasoning-carrier-v1:signature:not-base64!"
            }]
        });
        assert!(
            crate::formats::registry::convert_request_pure(
                "openai:responses",
                "claude:messages",
                &malformed,
            )
            .is_err(),
            "malformed internal carrier must fail closed"
        );
    }

    /// R4：Claude→Responses 流式工具调用恢复 custom/tool_search 形状。
    #[test]
    fn responses_stream_restores_lowered_custom_and_tool_search_items() {
        let report_context = json!({
            "provider_api_format": "claude:messages",
            "original_request_body": {
                "tools": [
                    {"type": "tool_search", "execution": "client"},
                    {"type": "custom", "name": "shell", "description": "Run a command"}
                ]
            }
        });
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        let frame = |event: CanonicalStreamEvent| CanonicalStreamFrame {
            id: "msg_stream_tools".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            event,
        };
        let mut bytes = emitter
            .emit(frame(CanonicalStreamEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_shell".to_string(),
                name: "shell".to_string(),
            }))
            .expect("custom tool start");
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallArgumentsDelta {
                    index: 0,
                    arguments: "{\"input\":\"ls\"}".to_string(),
                }))
                .expect("custom arguments"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallStart {
                    index: 1,
                    call_id: "toolu_search".to_string(),
                    name: "tool_search".to_string(),
                }))
                .expect("search tool start"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallArgumentsDelta {
                    index: 1,
                    arguments: "{\"query\":\"next\"}".to_string(),
                }))
                .expect("search arguments"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::Finish {
                    finish_reason: Some("tool_use".to_string()),
                    usage: None,
                }))
                .expect("finish"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(
            sse.contains("response.custom_tool_call_input.done"),
            "{sse}"
        );
        assert!(
            !sse.contains("response.function_call_arguments.delta"),
            "{sse}"
        );
        let response = terminal_response_event(&sse_json_events(&sse));
        let output = response["output"].as_array().expect("output array");
        let custom = output
            .iter()
            .find(|item| item["type"] == "custom_tool_call")
            .expect("custom tool call item");
        assert_eq!(custom["name"], "shell");
        assert_eq!(custom["input"], "ls");
        let search = output
            .iter()
            .find(|item| item["type"] == "tool_search_call")
            .expect("tool search call item");
        assert_eq!(search["execution"], "client");
        assert_eq!(search["arguments"], json!({"query": "next"}));
    }

    /// R2：thinking 块与文本/工具交错时，终态 output 顺序必须保持原始顺序。
    #[test]
    fn responses_stream_keeps_reasoning_and_text_segments_ordered() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let frame = |event: CanonicalStreamEvent| CanonicalStreamFrame {
            id: "resp_order_123".to_string(),
            model: "gpt-5.4".to_string(),
            event,
        };
        let mut bytes = emitter
            .emit(frame(CanonicalStreamEvent::ReasoningDelta(
                "think-one".to_string(),
            )))
            .expect("first reasoning");
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::TextDelta(
                    "answer-one".to_string(),
                )))
                .expect("first text"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_order".to_string(),
                    name: "lookup".to_string(),
                }))
                .expect("tool"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::TextDelta(
                    "answer-two".to_string(),
                )))
                .expect("second text"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ReasoningDelta(
                    "think-two".to_string(),
                )))
                .expect("second reasoning"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::Finish {
                    finish_reason: Some("stop".to_string()),
                    usage: None,
                }))
                .expect("finish"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let response = terminal_response_event(&sse_json_events(&sse));
        let output = response["output"].as_array().expect("output array");
        let types = output
            .iter()
            .map(|item| item["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec![
                "reasoning",
                "message",
                "function_call",
                "message",
                "reasoning"
            ],
            "{response}"
        );
        assert_eq!(output[1]["content"][0]["text"], "answer-one");
        assert_eq!(output[3]["content"][0]["text"], "answer-two");
    }

    #[test]
    fn openai_responses_provider_state_accepts_reasoning_summary_events() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.created",
                        "response": {
                            "id": "resp_456",
                            "model": "gpt-5.4",
                        }
                    })),
                )
                .expect("created should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.reasoning_summary_part.added",
                        "response_id": "resp_456",
                        "item_id": "resp_456_rs_0",
                        "output_index": 0,
                        "summary_index": 0,
                        "part": {
                            "type": "summary_text",
                            "text": "",
                        }
                    })),
                )
                .expect("part added should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.reasoning_summary_text.delta",
                        "response_id": "resp_456",
                        "item_id": "resp_456_rs_0",
                        "output_index": 0,
                        "summary_index": 0,
                        "delta": "step",
                    })),
                )
                .expect("delta should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.reasoning_summary_text.done",
                        "response_id": "resp_456",
                        "item_id": "resp_456_rs_0",
                        "output_index": 0,
                        "summary_index": 0,
                        "text": "step",
                    })),
                )
                .expect("done should parse"),
        );

        let reasoning = frames
            .iter()
            .filter(|frame| matches!(frame.event, CanonicalStreamEvent::ReasoningDelta(_)))
            .collect::<Vec<_>>();
        assert_eq!(reasoning.len(), 1);
        assert!(matches!(
            reasoning[0].event,
            CanonicalStreamEvent::ReasoningDelta(ref text) if text == "step"
        ));
    }

    #[test]
    fn openai_responses_provider_state_accepts_reasoning_done_without_delta() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.created",
                        "response": {
                            "id": "resp_done_only",
                            "model": "gpt-5.4",
                        }
                    })),
                )
                .expect("created should parse"),
        );
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.reasoning_summary_text.done",
                        "response_id": "resp_done_only",
                        "item_id": "resp_done_only_rs_0",
                        "output_index": 0,
                        "summary_index": 0,
                        "text": "fallback reasoning",
                    })),
                )
                .expect("reasoning done should parse"),
        );

        // part 完成不等于 thinking 块完成：签名/最终文本仍可能随 item 快照到达。
        assert!(!frames
            .iter()
            .any(|frame| matches!(frame.event, CanonicalStreamEvent::ReasoningSummaryDone)));
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(
                    &frame.event,
                    CanonicalStreamEvent::ReasoningDelta(text) if text == "fallback reasoning"
                ))
                .count(),
            1
        );

        // done-only 文本在随后的 item 快照中按 item 身份回填，不得重复发射。
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.output_item.done",
                        "response_id": "resp_done_only",
                        "output_index": 0,
                        "item": {
                            "type": "reasoning",
                            "id": "resp_done_only_rs_0",
                            "status": "completed",
                            "summary": [],
                            "content": [{
                                "type": "reasoning_text",
                                "text": "fallback reasoning",
                            }],
                        }
                    })),
                )
                .expect("reasoning item should parse"),
        );

        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(
                    &frame.event,
                    CanonicalStreamEvent::ReasoningDelta(text) if text == "fallback reasoning"
                ))
                .count(),
            1,
            "done-only reasoning text must be emitted exactly once"
        );
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(frame.event, CanonicalStreamEvent::ReasoningSummaryDone))
                .count(),
            1,
            "reasoning item completion closes exactly one thinking block"
        );
    }

    #[test]
    fn openai_responses_provider_state_does_not_duplicate_part_scoped_reasoning_done() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        for event in [
            json!({
                "type": "response.reasoning_summary_text.delta",
                "response_id": "resp_parts",
                "item_id": "resp_parts_rs_0",
                "output_index": 0,
                "summary_index": 0,
                "delta": "alpha",
            }),
            json!({
                "type": "response.reasoning_summary_text.done",
                "response_id": "resp_parts",
                "item_id": "resp_parts_rs_0",
                "output_index": 0,
                "summary_index": 0,
                "text": "alpha",
            }),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "response_id": "resp_parts",
                "item_id": "resp_parts_rs_0",
                "output_index": 0,
                "summary_index": 1,
                "delta": "beta",
            }),
            json!({
                "type": "response.reasoning_summary_text.done",
                "response_id": "resp_parts",
                "item_id": "resp_parts_rs_0",
                "output_index": 0,
                "summary_index": 1,
                "text": "beta",
            }),
        ] {
            frames.extend(
                state
                    .push_line(&report_context, data_line(event))
                    .expect("reasoning event should parse"),
            );
        }

        let reasoning = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::ReasoningDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning, vec!["alpha", "beta"]);
    }

    #[test]
    fn openai_responses_provider_state_does_not_duplicate_added_reasoning_item_summary() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();

        for event in [
            json!({
                "type": "response.output_item.added",
                "response_id": "resp_added_summary",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": "resp_added_summary_rs_0",
                    "summary": [{
                        "type": "summary_text",
                        "text": "alpha",
                    }]
                }
            }),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "response_id": "resp_added_summary",
                "item_id": "resp_added_summary_rs_0",
                "output_index": 0,
                "summary_index": 0,
                "delta": "alpha",
            }),
        ] {
            frames.extend(
                state
                    .push_line(&report_context, data_line(event))
                    .expect("reasoning event should parse"),
            );
        }

        let reasoning = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::ReasoningDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning, vec!["alpha"]);
    }

    #[test]
    fn openai_responses_provider_state_uses_reasoning_item_as_fallback() {
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let frames = state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.done",
                    "response_id": "resp_item_fallback",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": "resp_item_fallback_rs_0",
                        "summary": [{
                            "type": "summary_text",
                            "text": "item fallback reasoning",
                        }]
                    }
                })),
            )
            .expect("reasoning item should parse");

        assert!(frames.iter().any(|frame| matches!(
            frame.event,
            CanonicalStreamEvent::ReasoningDelta(ref text) if text == "item fallback reasoning"
        )));
    }

    /// output_item.done 与 completed 快照携带同一 reasoning item 时只发射一次。
    #[test]
    fn openai_responses_provider_state_dedupes_completed_reasoning_carriers() {
        let signed_carrier =
            encode_claude_reasoning_signature_carrier("sig_once").expect("carrier");
        let redacted_carrier =
            encode_claude_redacted_thinking_carrier("opaque_once").expect("carrier");
        let signed = json!({
            "type": "reasoning",
            "id": "rs_signed_once",
            "status": "completed",
            "encrypted_content": signed_carrier,
            "content": [{"type": "reasoning_text", "text": "plan"}],
            "summary": []
        });
        let redacted = json!({
            "type": "reasoning",
            "id": "rs_redacted_once",
            "status": "completed",
            "encrypted_content": redacted_carrier,
            "summary": []
        });
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();
        for item in [&signed, &redacted] {
            frames.extend(
                state
                    .push_line(
                        &report_context,
                        data_line(json!({
                            "type": "response.output_item.done",
                            "response_id": "resp_once",
                            "output_index": 0,
                            "item": item,
                        })),
                    )
                    .expect("reasoning item should parse"),
            );
        }
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_once",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [signed, redacted],
                        }
                    })),
                )
                .expect("completed snapshot should parse"),
        );

        let mut delta_plan = 0;
        let mut signatures = 0;
        let mut redacted_blocks = 0;
        let mut summary_done = 0;
        for frame in &frames {
            match &frame.event {
                CanonicalStreamEvent::ReasoningDelta(text) if text == "plan" => delta_plan += 1,
                CanonicalStreamEvent::ReasoningSignature(signature) if signature == "sig_once" => {
                    signatures += 1;
                }
                CanonicalStreamEvent::ReasoningRedacted(data) if data == "opaque_once" => {
                    redacted_blocks += 1;
                }
                CanonicalStreamEvent::ReasoningSummaryDone => summary_done += 1,
                _ => {}
            }
        }
        assert_eq!(delta_plan, 1);
        assert_eq!(signatures, 1);
        assert_eq!(redacted_blocks, 1);
        assert_eq!(summary_done, 1);
    }

    /// 不同 item 身份即使共享文本前缀也必须各自发射完整自有文本,不能借用全局前缀。
    #[test]
    fn openai_responses_provider_state_keeps_distinct_reasoning_item_texts() {
        let item = |id: &str, text: &str, signature: &str| {
            json!({
                "type": "reasoning",
                "id": id,
                "status": "completed",
                "encrypted_content": encode_claude_reasoning_signature_carrier(signature)
                    .expect("carrier"),
                "content": [{"type": "reasoning_text", "text": text}],
                "summary": []
            })
        };
        let first = item("rs_plan_one", "plan", "sig_plan_one");
        let second = item("rs_plan_two", "plan next", "sig_plan_two");
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();
        for item in [&first, &second] {
            frames.extend(
                state
                    .push_line(
                        &report_context,
                        data_line(json!({
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": item,
                        })),
                    )
                    .expect("reasoning item should parse"),
            );
        }
        frames.extend(
            state
                .push_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_plan",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [first, second],
                        }
                    })),
                )
                .expect("completed snapshot should parse"),
        );

        let deltas = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::ReasoningDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(deltas, vec!["plan", "plan next"], "{deltas:?}");
    }

    /// 相同文本的不同 item 身份仍是两个独立 thinking 块。
    #[test]
    fn openai_responses_provider_state_emits_identical_text_for_distinct_items() {
        let item = |id: &str, signature: &str| {
            json!({
                "type": "reasoning",
                "id": id,
                "status": "completed",
                "encrypted_content": encode_claude_reasoning_signature_carrier(signature)
                    .expect("carrier"),
                "content": [{"type": "reasoning_text", "text": "same"}],
                "summary": []
            })
        };
        let first = item("rs_same_one", "sig_same_one");
        let second = item("rs_same_two", "sig_same_two");
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();
        for item in [&first, &second] {
            frames.extend(
                state
                    .push_line(
                        &report_context,
                        data_line(json!({
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": item,
                        })),
                    )
                    .expect("reasoning item should parse"),
            );
        }

        let deltas = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::ReasoningDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(deltas, vec!["same", "same"], "{deltas:?}");
    }

    /// 损坏的内部 carrier 或带文本的 redacted carrier 必须终止失败,不能作为无签名 thinking。
    #[test]
    fn openai_responses_provider_state_rejects_malformed_claude_carriers() {
        let report_context = json!({});
        let mut state = OpenAIResponsesProviderState::default();
        assert!(state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": "rs_malformed",
                        "encrypted_content": "aether-claude-reasoning-carrier-v1:signature:not-base64!",
                        "content": [{"type": "reasoning_text", "text": "plan"}]
                    }
                })),
            )
            .is_err());

        let redacted_carrier =
            encode_claude_redacted_thinking_carrier("opaque_text").expect("carrier");
        let mut state = OpenAIResponsesProviderState::default();
        assert!(state
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": "rs_redacted_text",
                        "encrypted_content": redacted_carrier,
                        "content": [{"type": "reasoning_text", "text": "must not leak"}]
                    }
                })),
            )
            .is_err());
    }

    /// 两个连续签名块在块内保持文本/carrier，边界只在 item 完成（签名之后）发射。
    #[test]
    fn openai_responses_provider_state_closes_reasoning_items_after_carriers() {
        let signed = |id: &str, text: &str, signature: &str| {
            json!({
                "type": "reasoning",
                "id": id,
                "status": "completed",
                "encrypted_content": encode_claude_reasoning_signature_carrier(signature)
                    .expect("carrier"),
                "content": [{"type": "reasoning_text", "text": text}],
                "summary": []
            })
        };
        let mut state = OpenAIResponsesProviderState::default();
        let report_context = json!({});
        let mut frames = Vec::new();
        for (id, text, signature) in [
            ("rs_first", "first", "sig_first"),
            ("rs_second", "second", "sig_second"),
        ] {
            for event in [
                json!({
                    "type": "response.reasoning_text.delta",
                    "response_id": "resp_signed",
                    "item_id": id,
                    "output_index": 0,
                    "content_index": 0,
                    "delta": text,
                }),
                json!({
                    "type": "response.reasoning_text.done",
                    "response_id": "resp_signed",
                    "item_id": id,
                    "output_index": 0,
                    "content_index": 0,
                    "text": text,
                }),
                json!({
                    "type": "response.output_item.done",
                    "response_id": "resp_signed",
                    "output_index": 0,
                    "item": signed(id, text, signature),
                }),
            ] {
                frames.extend(
                    state
                        .push_line(&report_context, data_line(event))
                        .expect("reasoning event should parse"),
                );
            }
        }

        let sequence = frames
            .iter()
            .filter_map(|frame| match &frame.event {
                CanonicalStreamEvent::ReasoningDelta(text) => Some(format!("delta:{text}")),
                CanonicalStreamEvent::ReasoningSignature(signature) => {
                    Some(format!("signature:{signature}"))
                }
                CanonicalStreamEvent::ReasoningSummaryDone => Some("done".to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        // 文本完成事件（reasoning_text.done）不得先关闭块；签名必须在块边界之前到达。
        assert_eq!(
            sequence,
            vec![
                "delta:first".to_string(),
                "signature:sig_first".to_string(),
                "done".to_string(),
                "delta:second".to_string(),
                "signature:sig_second".to_string(),
                "done".to_string(),
            ]
        );

        // Responses 上游的两个签名块转成 Claude 流时，各自是带 text+signature 的独立 thinking 块。
        let mut claude = ClaudeClientEmitter::default();
        let mut claude_bytes = Vec::new();
        for frame in &frames {
            claude_bytes.extend(
                claude
                    .emit((*frame).clone())
                    .expect("reasoning frame should convert to Claude"),
            );
        }
        claude_bytes.extend(claude.finish().expect("claude finish should encode"));
        let claude_sse = String::from_utf8(claude_bytes).expect("claude sse should be utf8");
        let thinking_deltas = sse_json_events(&claude_sse)
            .iter()
            .filter(|event| event["type"] == "content_block_delta")
            .filter_map(|event| {
                let index = event["index"].as_u64().unwrap_or_default();
                match event["delta"]["type"].as_str() {
                    Some("thinking_delta") => Some((
                        index,
                        format!(
                            "thinking:{}",
                            event["delta"]["thinking"].as_str().unwrap_or_default()
                        ),
                    )),
                    Some("signature_delta") => Some((
                        index,
                        format!(
                            "signature:{}",
                            event["delta"]["signature"].as_str().unwrap_or_default()
                        ),
                    )),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            thinking_deltas,
            vec![
                (0, "thinking:first".to_string()),
                (0, "signature:sig_first".to_string()),
                (1, "thinking:second".to_string()),
                (1, "signature:sig_second".to_string()),
            ],
            "{claude_sse}"
        );
    }

    /// 两个相邻签名块获得不同 item ID，并各自把文本与签名绑定回放到 Claude。
    #[test]
    fn claude_stream_two_signed_blocks_keep_text_signature_association() {
        let report_context = json!({
            "provider_api_format": "claude:messages",
            "client_api_format": "openai:responses",
        });
        let mut state = ClaudeProviderState::default();
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        let mut bytes = Vec::new();
        let events = [
            json!({"type": "message_start", "message": {
                "id": "msg_two_signed", "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 3, "output_tokens": 0}
            }}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "first"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig_first"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "thinking_delta", "thinking": "second"}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "signature_delta", "signature": "sig_second"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"input_tokens": 3, "output_tokens": 6}}),
            json!({"type": "message_stop"}),
        ];
        for event in events {
            for frame in state.push_line(&report_context, data_line(event)).unwrap() {
                bytes.extend(emitter.emit(frame).expect("frame should encode"));
            }
        }
        bytes.extend(emitter.finish().expect("finish should encode"));

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let terminal = terminal_response_event(&sse_json_events(&sse));
        let reasoning = terminal["output"]
            .as_array()
            .expect("output array")
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .collect::<Vec<_>>();
        assert_eq!(reasoning.len(), 2, "{terminal}");
        let first_id = reasoning[0]["id"].as_str().unwrap_or_default();
        let second_id = reasoning[1]["id"].as_str().unwrap_or_default();
        assert_ne!(first_id, second_id, "reasoning items must not share an id");

        let decoded = reasoning
            .iter()
            .map(|item| {
                (
                    item["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    item.get("encrypted_content")
                        .and_then(Value::as_str)
                        .and_then(
                            crate::formats::openai::responses::decode_claude_reasoning_carrier,
                        ),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(decoded[0].0, "first");
        assert_eq!(decoded[1].0, "second");
        assert!(
            matches!(&decoded[0].1, Some(ClaudeReasoningCarrier::Signature(signature)) if signature == "sig_first"),
            "{terminal}"
        );
        assert!(
            matches!(&decoded[1].1, Some(ClaudeReasoningCarrier::Signature(signature)) if signature == "sig_second"),
            "{terminal}"
        );

        // 用终态 output 作为下一轮 Responses 输入，回放到 Claude 请求。
        let mut input = terminal["output"].as_array().expect("output array").clone();
        input.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "answer"}],
        }));
        input.push(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "continue"}],
        }));
        let replay = json!({
            "model": "claude-sonnet-4-5",
            "max_output_tokens": 64,
            "reasoning": {"effort": "high"},
            "input": input,
        });
        let converted = crate::formats::registry::convert_request_pure(
            "openai:responses",
            "claude:messages",
            &replay,
        )
        .expect("signed reasoning replay should convert to Claude")
        .value;
        let assistant = converted["messages"]
            .as_array()
            .expect("Claude messages")
            .iter()
            .find(|message| message["role"] == "assistant")
            .expect("assistant message");
        assert_eq!(
            assistant["content"][0],
            json!({"type": "thinking", "thinking": "first", "signature": "sig_first"}),
            "{converted}"
        );
        assert_eq!(
            assistant["content"][1],
            json!({"type": "thinking", "thinking": "second", "signature": "sig_second"}),
            "{converted}"
        );
    }

    /// 失败终态中未完成的 hosted web_search 不得标成 completed。
    #[test]
    fn openai_responses_client_emitter_failed_terminal_marks_hosted_search_incomplete() {
        let mut emitter = OpenAIResponsesClientEmitter::default();
        let frame = |event: CanonicalStreamEvent| CanonicalStreamFrame {
            id: "resp_search_failed".to_string(),
            model: "gpt-5.4".to_string(),
            event,
        };
        let mut bytes = emitter
            .emit(frame(CanonicalStreamEvent::Start))
            .expect("start should encode");
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_search".to_string(),
                    name: "web_search".to_string(),
                }))
                .expect("search start should encode"),
        );
        bytes.extend(
            emitter
                .emit(frame(CanonicalStreamEvent::ToolCallArgumentsDelta {
                    index: 0,
                    arguments: "{\"query\":\"aether\"}".to_string(),
                }))
                .expect("search arguments should encode"),
        );
        bytes.extend(
            emitter
                .emit_error(json!({
                    "error": {
                        "message": "upstream stopped",
                        "type": "server_error",
                        "code": "stream_terminal_error",
                    }
                }))
                .expect("failed terminal should encode"),
        );

        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let events = sse_json_events(&sse);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "response.failed")
                .count(),
            1,
            "{sse}"
        );
        assert!(!sse.contains("event: response.completed\n"), "{sse}");
        let response = terminal_response_event(&events);
        let search = response["output"]
            .as_array()
            .expect("output array")
            .iter()
            .find(|item| item["type"] == "web_search_call")
            .expect("accumulated web search call");
        assert_ne!(search["status"], "completed", "{response}");
        assert_eq!(search["status"], "incomplete");
        assert_eq!(search["action"]["query"], "aether");
    }

    /// 可见输出后的 carrier 校验失败必须能转成保留累积输出的完整失败终态。
    #[test]
    fn openai_responses_client_emitter_carrier_failure_produces_complete_failed_terminal() {
        let report_context = json!({"provider_api_format": "claude:messages"});
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        let frame = |event: CanonicalStreamEvent| CanonicalStreamFrame {
            id: "msg_carrier_failure".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            event,
        };
        emitter
            .emit(frame(CanonicalStreamEvent::ReasoningDelta(
                "visible thinking".to_string(),
            )))
            .expect("reasoning delta should encode");
        let error = emitter
            .emit(frame(CanonicalStreamEvent::ReasoningSignature(
                "aether-claude-reasoning-carrier-v1:signature:nested".to_string(),
            )))
            .expect_err("nested carrier signature must fail closed");
        let message = error.0.as_str();
        assert!(message.contains("carrier bound"), "{message}");

        let bytes = emitter
            .emit_error(json!({
                "error": {
                    "message": message,
                    "type": "server_error",
                    "code": "stream_carrier_error",
                }
            }))
            .expect("failed terminal should encode");
        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        let events = sse_json_events(&sse);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "response.failed")
                .count(),
            1,
            "{sse}"
        );
        assert!(!sse.contains("event: response.completed\n"), "{sse}");
        let response = terminal_response_event(&events);
        assert_eq!(response["status"], "failed");
        assert_eq!(response["error"]["code"], "stream_carrier_error");
        let reasoning = response["output"]
            .as_array()
            .expect("output array")
            .iter()
            .find(|item| item["type"] == "reasoning")
            .expect("accumulated reasoning item");
        assert_eq!(reasoning["status"], "incomplete");
        assert_eq!(reasoning["content"][0]["text"], "visible thinking");

        // 失败之后所有增量与再次失败都保持惰性，恰好一个终态。
        assert!(emitter
            .emit(frame(CanonicalStreamEvent::TextDelta("late".to_string())))
            .expect("post-failure emit should be inert")
            .is_empty());
        assert!(emitter
            .emit_error(json!({"error": {"message": "again"}}))
            .expect("post-failure error should be inert")
            .is_empty());
    }

    /// Aether Claude carrier 不能被当作 Gemini thoughtSignature 回放。
    #[test]
    fn openai_responses_provider_state_rejects_claude_carrier_for_gemini_client() {
        let signed_carrier =
            encode_claude_reasoning_signature_carrier("sig_gemini_leak").expect("carrier");
        let redacted_carrier =
            encode_claude_redacted_thinking_carrier("opaque_gemini").expect("carrier");
        let item = |carrier: &str| {
            json!({
                "type": "response.output_item.done",
                "response_id": "resp_carrier_target",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": "rs_carrier_target",
                    "encrypted_content": carrier,
                    "summary": []
                }
            })
        };
        for carrier in [&signed_carrier, &redacted_carrier] {
            let report_context = json!({"client_api_format": "gemini:generate_content"});
            let mut state = OpenAIResponsesProviderState::default();
            assert!(
                state
                    .push_line(&report_context, data_line(item(carrier.as_str())))
                    .is_err(),
                "Claude-owned carrier must fail closed for Gemini clients"
            );
        }
        // 终态观察同样必须在记录任何内容之前拒绝 Claude-owned carrier。
        let report_context = json!({"client_api_format": "gemini:generate_content"});
        let signed_event = item(signed_carrier.as_str());
        let mut observation = OpenAIResponsesProviderState::terminal_observation();
        assert!(
            observation
                .push_event(&report_context, &signed_event)
                .is_err(),
            "terminal observation must reject Claude-owned carriers for Gemini clients"
        );
        for client_api_format in [
            "claude:messages",
            "openai:responses",
            "openai:responses:compact",
            "openai:chat",
        ] {
            let report_context = json!({"client_api_format": client_api_format});
            let mut state = OpenAIResponsesProviderState::default();
            let frames = state
                .push_line(&report_context, data_line(item(signed_carrier.as_str())))
                .expect("supported client format should accept the carrier");
            assert!(
                frames.iter().any(|frame| matches!(
                    &frame.event,
                    CanonicalStreamEvent::ReasoningSignature(signature)
                        if signature == "sig_gemini_leak"
                )),
                "{client_api_format}"
            );
        }
    }

    #[test]
    fn responses_stream_restores_pinned_namespace_identity_for_continuations() {
        let report_context = json!({
            "provider_api_format": "openai:chat",
            "client_api_format": "openai:responses",
            "api_key_id": "stream-identity-scope",
            "original_request_body": {
                "model": "gpt-source",
                "previous_response_id": "resp_stream_identity_missing",
                "input": [{"role": "user", "content": "look up"}]
            },
            "responses_tool_identity": {
                "tools": [{"type": "tool_search", "execution": "client"}],
                "input": [{
                    "type": "tool_search_output",
                    "tools": [{
                        "type": "namespace",
                        "name": "crm",
                        "description": "CRM tools",
                        "tools": [{
                            "type": "function",
                            "name": "lookup",
                            "parameters": {"type": "object"}
                        }]
                    }]
                }]
            }
        });
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        let bytes = emitter
            .emit(CanonicalStreamFrame {
                id: "resp_stream_identity".to_string(),
                model: "gpt-source".to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_lookup".to_string(),
                    name: "lookup".to_string(),
                },
            })
            .expect("pinned identity restores the namespace in stream");
        let sse = String::from_utf8(bytes).expect("sse should be utf8");
        assert!(sse.contains("\"namespace\":\"crm\""), "{sse}");
        assert!(sse.contains("\"name\":\"lookup\""), "{sse}");

        // Without the pinned sidecar and without cached history the stream must
        // fail closed instead of emitting the provider alias as a Responses name.
        let report_context = json!({
            "provider_api_format": "openai:chat",
            "client_api_format": "openai:responses",
            "api_key_id": "stream-identity-scope",
            "original_request_body": {
                "model": "gpt-source",
                "previous_response_id": "resp_stream_identity_missing",
                "input": [{"role": "user", "content": "look up"}]
            }
        });
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        assert!(emitter
            .emit(CanonicalStreamFrame {
                id: "resp_stream_identity".to_string(),
                model: "gpt-source".to_string(),
                event: CanonicalStreamEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_lookup".to_string(),
                    name: "lookup".to_string(),
                },
            })
            .is_err());
    }

    #[test]
    fn responses_stream_emits_custom_tool_input_delta_and_rejects_invalid_arguments() {
        let report_context = json!({
            "provider_api_format": "openai:chat",
            "original_request_body": {
                "tools": [{
                    "type": "namespace",
                    "name": "notes",
                    "description": "Notes tools",
                    "tools": [{
                        "type": "custom",
                        "name": "write",
                        "description": "Write note"
                    }]
                }]
            }
        });
        let mut emitter = OpenAIResponsesClientEmitter::with_report_context(&report_context);
        let mut bytes = Vec::new();
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_custom_delta".to_string(),
                    model: "gpt-5".to_string(),
                    event: CanonicalStreamEvent::ToolCallStart {
                        index: 0,
                        call_id: "call_write".to_string(),
                        name: "write".to_string(),
                    },
                })
                .expect("start"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_custom_delta".to_string(),
                    model: "gpt-5".to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: 0,
                        arguments: "{\"input\":\"a\\".to_string(),
                    },
                })
                .expect("delta 1"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_custom_delta".to_string(),
                    model: "gpt-5".to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: 0,
                        arguments: "nb \\\"c\\\"\"}".to_string(),
                    },
                })
                .expect("delta 2"),
        );
        bytes.extend(
            emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_custom_delta".to_string(),
                    model: "gpt-5".to_string(),
                    event: CanonicalStreamEvent::Finish {
                        finish_reason: Some("tool_calls".to_string()),
                        usage: None,
                    },
                })
                .expect("finish"),
        );
        let sse = String::from_utf8(bytes).expect("utf8");
        let delta_pos = sse
            .find("event: response.custom_tool_call_input.delta")
            .expect("custom_tool_call_input.delta emitted");
        let done_pos = sse
            .find("event: response.custom_tool_call_input.done")
            .expect("custom_tool_call_input.done emitted");
        assert!(delta_pos < done_pos, "{sse}");
        assert!(!sse.contains("response.function_call_arguments."), "{sse}");
        let events = sse_json_events(&sse);
        let delta_event = events
            .iter()
            .find(|event| event["type"] == "response.custom_tool_call_input.delta")
            .expect("delta event");
        assert_eq!(delta_event["delta"], "a\nb \"c\"");
        let done_event = events
            .iter()
            .find(|event| event["type"] == "response.custom_tool_call_input.done")
            .expect("done event");
        assert_eq!(done_event["input"], "a\nb \"c\"");
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .expect("completed event");
        assert_eq!(completed["response"]["output"][0]["namespace"], "notes");
        assert_eq!(completed["response"]["output"][0]["name"], "write");
        assert_eq!(completed["response"]["output"][0]["input"], "a\nb \"c\"");

        for bad_arguments in ["{}", "{\"input\":\"ok\",\"extra\":1}", "not json"] {
            let mut bad_emitter =
                OpenAIResponsesClientEmitter::with_report_context(&report_context);
            bad_emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_custom_bad".to_string(),
                    model: "gpt-5".to_string(),
                    event: CanonicalStreamEvent::ToolCallStart {
                        index: 0,
                        call_id: "call_write".to_string(),
                        name: "write".to_string(),
                    },
                })
                .expect("start");
            bad_emitter
                .emit(CanonicalStreamFrame {
                    id: "resp_custom_bad".to_string(),
                    model: "gpt-5".to_string(),
                    event: CanonicalStreamEvent::ToolCallArgumentsDelta {
                        index: 0,
                        arguments: bad_arguments.to_string(),
                    },
                })
                .expect("delta");
            assert!(
                bad_emitter
                    .emit(CanonicalStreamFrame {
                        id: "resp_custom_bad".to_string(),
                        model: "gpt-5".to_string(),
                        event: CanonicalStreamEvent::Finish {
                            finish_reason: Some("tool_calls".to_string()),
                            usage: None,
                        },
                    })
                    .is_err(),
                "invalid custom arguments {bad_arguments:?} must fail closed"
            );
        }
    }
}

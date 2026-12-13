use aether_ai_formats::FormatId;
use aether_contracts::{ExecutionStreamTerminalSummary, StandardizedUsage};
use serde_json::Value;

use crate::formats::claude::messages::stream::{ClaudeClientEmitter, ClaudeProviderState};
use crate::formats::gemini::generate_content::stream::{GeminiClientEmitter, GeminiProviderState};
use crate::formats::openai::chat::stream::{
    OpenAIChatClientEmitter, OpenAIChatProviderState, OpenAIResponsesClientEmitter,
    OpenAIResponsesProviderState,
};
use crate::formats::openai::image::stream::OpenAiImageStreamTerminalState;
use crate::formats::openai::responses::history::{
    record_converted_response_history, ResponseHistoryRecord,
};
use crate::formats::shared::error_body::{
    build_core_error_body_for_client_format, LocalCoreSyncErrorKind,
};
use crate::formats::shared::response::{provider_response_model, response_model_is_terminal};
use crate::formats::shared::sse::{encode_json_sse, SseRecord, SseRecordReader};
use crate::formats::shared::stream_core::common::{
    canonical_usage_from_claude_usage, canonical_usage_from_gemini_usage,
    canonical_usage_from_openai_usage, decode_json_data_line, openai_stream_terminal_error_body,
    openai_stream_terminal_error_message, required_stream_end, unsupported_stream_event_message,
    CanonicalStreamEvent, CanonicalStreamFrame, CanonicalUsage,
};
use crate::formats::shared::AiSurfaceFinalizeError;
use crate::formats::shared::{resolve_gemini_stream_wire_mode, GeminiStreamWireMode};

const PROVIDER_STREAM_FINISH_ERROR_MESSAGE: &str =
    "Upstream stream ended with finish reason: error";

#[derive(Default)]
pub struct StreamingStandardFormatMatrix {
    required_end: Option<&'static str>,
    provider: Option<ProviderStreamParser>,
    client: Option<ClientStreamEmitter>,
    propagated_actual_service_tier: Option<String>,
    /// 失败前观察到的 usage；终止错误必须把已知用量带进失败响应。
    known_usage: Option<CanonicalUsage>,
    pending_sse_event: Option<String>,
    terminated: bool,
    history_recorded: bool,
    pending_history_record: Option<ResponseHistoryRecord>,
}

impl StreamingStandardFormatMatrix {
    pub fn transform_line(
        &mut self,
        report_context: &Value,
        line: Vec<u8>,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.terminated {
            return Ok(Vec::new());
        }
        self.ensure_initialized(report_context);
        let line = self.apply_sse_event_type(line);
        if let Some((error_body, usage)) = build_client_error_body_for_line(report_context, &line) {
            if let Some(usage) = usage {
                merge_known_usage(&mut self.known_usage, usage);
            }
            self.terminated = true;
            return self.emit_error(error_body);
        }
        let pushed = {
            let Some(provider) = self.provider.as_mut() else {
                return Ok(Vec::new());
            };
            match provider.push_line(report_context, line) {
                Ok(frames) => Ok((
                    frames,
                    provider.actual_service_tier().map(ToOwned::to_owned),
                )),
                Err(error) => {
                    // 部分参数组装器等 provider 解析错误在可见输出后必须转成完整失败终态，
                    // 不能以裸 EOF 结束已提交的流。
                    Err(error)
                }
            }
        };
        let (frames, actual_service_tier) = match pushed {
            Ok(pushed) => pushed,
            Err(error) => {
                self.capture_provider_known_usage();
                self.terminated = true;
                return self.emit_provider_parse_error(report_context, error);
            }
        };
        self.capture_provider_known_usage();
        if actual_service_tier != self.propagated_actual_service_tier {
            self.propagated_actual_service_tier = actual_service_tier;
            if let Some(client) = self.client.as_mut() {
                let tier = self.propagated_actual_service_tier.clone();
                client.set_actual_service_tier(tier.as_deref());
            }
        }
        self.emit_frames(report_context, frames)
    }

    fn apply_sse_event_type(&mut self, line: Vec<u8>) -> Vec<u8> {
        apply_sse_event_type(&mut self.pending_sse_event, line)
    }

    pub fn finish(&mut self, report_context: &Value) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if self.terminated {
            return Ok(Vec::new());
        }
        self.ensure_initialized(report_context);
        let missing_end = self.required_end.filter(|_| {
            self.provider
                .as_ref()
                .is_some_and(|provider| !provider.observed_end())
        });
        let finished = {
            let Some(provider) = self.provider.as_mut() else {
                return Ok(Vec::new());
            };
            match provider.finish(report_context) {
                Ok(frames) => Ok((
                    frames,
                    provider.actual_service_tier().map(ToOwned::to_owned),
                )),
                Err(error) => {
                    // EOF 时仍处于未完成 partial 调用/未闭合字符串：统一收束为失败终态。
                    Err(error)
                }
            }
        };
        let (frames, actual_service_tier) = match finished {
            Ok(finished) => finished,
            Err(error) => {
                self.capture_provider_known_usage();
                self.terminated = true;
                return self.emit_provider_parse_error(report_context, error);
            }
        };
        self.capture_provider_known_usage();
        if actual_service_tier != self.propagated_actual_service_tier {
            self.propagated_actual_service_tier = actual_service_tier;
            if let Some(client) = self.client.as_mut() {
                let tier = self.propagated_actual_service_tier.clone();
                client.set_actual_service_tier(tier.as_deref());
            }
        }
        // Preserve more specific EOF errors (e.g. unfinished Gemini function arguments).
        if let Some(marker) = missing_end.filter(|_| !frames.iter().any(|frame| matches!(
            &frame.event, CanonicalStreamEvent::UnknownEvent(payload) if openai_stream_terminal_error_body(payload).is_some()
        ))) {
            self.terminated = true;
            let message = format!("Upstream stream ended before {marker}");
            let body = build_core_error_body_for_client_format(
                &client_api_format_for_context(report_context), &message,
                Some("stream_missing_terminal_event"), LocalCoreSyncErrorKind::ServerError,
            ).ok_or_else(|| AiSurfaceFinalizeError::new(message))?;
            return self.emit_error(body);
        }
        let mut out = self.emit_frames(report_context, frames)?;
        if self.terminated {
            return Ok(out);
        }
        if let Some(result) = self.client.as_mut().map(ClientStreamEmitter::finish) {
            match result {
                Ok(bytes) => out.extend(bytes),
                Err(error) => {
                    self.capture_provider_known_usage();
                    self.terminated = true;
                    out.extend(self.emit_provider_parse_error(report_context, error)?);
                    return Ok(out);
                }
            }
        }
        self.record_response_history(report_context);
        Ok(out)
    }

    fn ensure_initialized(&mut self, report_context: &Value) {
        if self.provider.is_some() && self.client.is_some() {
            return;
        }

        let provider_api_format = provider_api_format_for_context(report_context);
        let client_api_format = client_api_format_for_context(report_context);

        self.required_end = required_stream_end(&provider_api_format, report_context);
        self.provider = ProviderStreamParser::for_api_format(provider_api_format.as_str());
        self.client =
            ClientStreamEmitter::for_api_format(client_api_format.as_str(), report_context);
    }

    /// 顺序发射规范帧；完整终态错误对 Responses/Chat 保真，其余客户端转换为本地错误格式。
    fn emit_frames(
        &mut self,
        report_context: &Value,
        frames: Vec<CanonicalStreamFrame>,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let known_usage = self.known_usage.clone();
        if let Some(client) = self.client.as_mut() {
            client.set_known_usage(known_usage.as_ref());
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for frame in frames {
            if let CanonicalStreamEvent::Finish {
                finish_reason: Some(ref finish_reason),
                ..
            } = frame.event
            {
                if !canonical_stream_finish_reason_is_supported(finish_reason) {
                    self.terminated = true;
                    out.extend(client.emit_finish_reason_error(finish_reason)?);
                    break;
                }
            }
            if let CanonicalStreamEvent::UnknownEvent(payload) = &frame.event {
                self.terminated = true;
                if openai_stream_terminal_error_body(payload).is_some() {
                    out.extend(client.emit_terminal_error_frame(frame)?);
                } else {
                    out.extend(client.emit_unknown_event(payload)?);
                }
                break;
            }
            if let CanonicalStreamEvent::OpenAiResponsesOutputItem { raw_event, .. } = &frame.event
            {
                if !matches!(client, ClientStreamEmitter::OpenAIResponses(_)) {
                    self.terminated = true;
                    out.extend(client.emit_unknown_event(raw_event)?);
                    break;
                }
            }
            match client.emit(frame) {
                Ok(bytes) => out.extend(bytes),
                Err(error) => {
                    // 目标发射器的签名/参数校验也属于转换失败，不能截断已输出的流。
                    self.capture_provider_known_usage();
                    self.terminated = true;
                    out.extend(self.emit_provider_parse_error(report_context, error)?);
                    return Ok(out);
                }
            }
        }
        self.record_response_history(report_context);
        Ok(out)
    }

    fn record_response_history(&mut self, report_context: &Value) {
        if self.history_recorded {
            return;
        }
        let Some(response) = self.client.as_ref().and_then(|client| match client {
            ClientStreamEmitter::OpenAIResponses(emitter) => {
                emitter.completed_response_for_history()
            }
            _ => None,
        }) else {
            return;
        };
        self.pending_history_record = record_converted_response_history(report_context, response);
        self.history_recorded = true;
    }

    pub fn take_response_history_record(&mut self) -> Option<ResponseHistoryRecord> {
        self.pending_history_record.take()
    }

    fn emit_error(&mut self, error_body: Value) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let known_usage = self.known_usage.clone();
        if let Some(client) = self.client.as_mut() {
            client.set_known_usage(known_usage.as_ref());
        }
        let Some(client) = self.client.as_mut() else {
            return Ok(Vec::new());
        };
        client.emit_error(error_body)
    }

    /// Provider 解析或客户端发射失败都收束到同一个终态；保留已经输出的内容与用量。
    /// 客户端格式本身无法表达错误时继续向上返回。
    fn emit_provider_parse_error(
        &mut self,
        report_context: &Value,
        error: AiSurfaceFinalizeError,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let client_api_format = client_api_format_for_context(report_context);
        let Some(error_body) = build_core_error_body_for_client_format(
            &client_api_format,
            &format!("Provider stream conversion failed: {error}"),
            Some("stream_parse_error"),
            LocalCoreSyncErrorKind::ServerError,
        ) else {
            return Err(error);
        };
        let known_usage = self.known_usage.clone();
        if let Some(client) = self.client.as_mut() {
            client.set_known_usage(known_usage.as_ref());
        }
        let Some(client) = self.client.as_mut() else {
            return Err(error);
        };
        client.emit_error(error_body)
    }

    /// 从已由 provider 解析并累计的 usage 取一次，供失败终态使用；不重新解码 SSE。
    fn capture_provider_known_usage(&mut self) {
        let Some(usage) = self
            .provider
            .as_ref()
            .and_then(ProviderStreamParser::known_usage)
        else {
            return;
        };
        merge_known_usage(&mut self.known_usage, usage);
    }
}

/// 合并分片到达的 usage（Claude 的 input/output 分属不同事件）；已有非零值不被零值覆盖。
fn merge_known_usage(target: &mut Option<CanonicalUsage>, incoming: CanonicalUsage) {
    if target.is_none() {
        *target = Some(incoming);
        return;
    }
    let current = target
        .as_mut()
        .expect("known usage was just initialized when absent");
    if incoming.input_tokens > 0 {
        current.input_tokens = incoming.input_tokens;
        current.input_tokens_include_cache = incoming.input_tokens_include_cache;
    }
    if incoming.output_tokens > 0 {
        current.output_tokens = incoming.output_tokens;
    }
    if incoming.cache_read_tokens > 0 {
        current.cache_read_tokens = incoming.cache_read_tokens;
    }
    if incoming.cache_creation_tokens > 0 {
        current.cache_creation_tokens = incoming.cache_creation_tokens;
    }
    if incoming.cache_creation_ephemeral_5m_tokens > 0 {
        current.cache_creation_ephemeral_5m_tokens = incoming.cache_creation_ephemeral_5m_tokens;
    }
    if incoming.cache_creation_ephemeral_1h_tokens > 0 {
        current.cache_creation_ephemeral_1h_tokens = incoming.cache_creation_ephemeral_1h_tokens;
    }
    if incoming.reasoning_tokens > 0 {
        current.reasoning_tokens = incoming.reasoning_tokens;
    }
    if incoming.total_tokens > 0 {
        current.total_tokens = incoming.total_tokens;
    } else if current.total_tokens == 0 {
        current.total_tokens = current.input_tokens.saturating_add(current.output_tokens);
    }
}

fn apply_sse_event_type(pending_sse_event: &mut Option<String>, line: Vec<u8>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&line) else {
        return line;
    };
    let trimmed = text.trim_matches('\r').trim();
    if let Some(event) = trimmed.strip_prefix("event:").map(str::trim) {
        *pending_sse_event = (!event.is_empty()).then(|| event.to_string());
        return line;
    }
    if trimmed.is_empty() {
        *pending_sse_event = None;
        return line;
    }
    if !trimmed.starts_with("data:") {
        return line;
    }
    let Some(event) = pending_sse_event.take() else {
        return line;
    };
    let Some(mut payload) = decode_json_data_line(&line) else {
        return line;
    };
    let Some(payload) = payload.as_object_mut() else {
        return line;
    };
    if payload.contains_key("type") {
        return line;
    }
    payload.insert("type".to_string(), Value::String(event));
    let mut normalized = b"data: ".to_vec();
    normalized.extend(serde_json::to_vec(&payload).expect("JSON value serialization cannot fail"));
    normalized.push(b'\n');
    normalized
}

pub struct StreamingStandardTerminalObserver {
    provider: Option<TerminalStreamParser>,
    latest_summary: Option<ExecutionStreamTerminalSummary>,
    pending_sse_event: Option<String>,
    records: SseRecordReader,
    observation_error: Option<String>,
}

const OBSERVATION_RECORD_LIMIT: usize = 1024 * 1024;

impl Default for StreamingStandardTerminalObserver {
    fn default() -> Self {
        Self {
            provider: None,
            latest_summary: None,
            pending_sse_event: None,
            records: SseRecordReader::new(OBSERVATION_RECORD_LIMIT),
            observation_error: None,
        }
    }
}

impl StreamingStandardTerminalObserver {
    pub fn push_bytes(&mut self, report_context: &Value, mut bytes: &[u8]) {
        while let Some(record) = self.records.next_record(&mut bytes) {
            match record {
                Ok(record) => self.observe_record(report_context, record),
                Err(_) => {
                    self.observation_error.get_or_insert_with(|| {
                        format!("stream usage event exceeded {OBSERVATION_RECORD_LIMIT} bytes")
                    });
                }
            }
        }
    }

    fn observe_record(&mut self, report_context: &Value, record: SseRecord) {
        let Some(line) = record.into_data_line() else {
            return;
        };
        let result = self.push_line(report_context, line).and_then(|()| {
            if matches!(self.provider, Some(TerminalStreamParser::OpenAIImage(_))) {
                self.push_line(report_context, Vec::new())?;
            }
            Ok(())
        });
        if result.is_err() {
            self.observation_error
                .get_or_insert_with(|| "stream usage parsing failed".into());
        }
    }

    pub fn push_line(
        &mut self,
        report_context: &Value,
        line: Vec<u8>,
    ) -> Result<(), AiSurfaceFinalizeError> {
        self.ensure_initialized(report_context);
        let line = apply_sse_event_type(&mut self.pending_sse_event, line);
        let Some(provider) = self.provider.as_mut() else {
            return Ok(());
        };
        match provider {
            TerminalStreamParser::Standard(provider) => {
                if let Some(event) = decode_json_data_line(&line) {
                    return self.push_event(report_context, &event);
                }
                // [DONE] is a wire terminal for Chat, not a JSON event.
                if matches!(provider.as_ref(), ProviderStreamParser::OpenAIChat(_))
                    && line.trim_ascii().ends_with(b"[DONE]")
                {
                    let frames = provider.push_line(report_context, line)?;
                    self.observe_frames(frames);
                }
            }
            TerminalStreamParser::OpenAIImage(provider) => {
                if let Some(summary) = provider.push_line(report_context, line)? {
                    self.latest_summary = Some(summary);
                }
            }
        }
        Ok(())
    }

    /// 标准 SSE 与 Responses WebSocket 共用已解码事件；图像流仍按行解析。
    pub fn push_event(
        &mut self,
        report_context: &Value,
        event: &Value,
    ) -> Result<(), AiSurfaceFinalizeError> {
        self.ensure_initialized(report_context);
        let Some(provider) = self.provider.as_mut() else {
            return Ok(());
        };
        match provider {
            TerminalStreamParser::Standard(provider) => {
                // Observe before parsing/rewriting; frame.model may be a client alias or fallback.
                let format = Some(match provider.as_ref() {
                    ProviderStreamParser::OpenAIChat(_) => FormatId::OpenAiChat,
                    ProviderStreamParser::OpenAIResponses(_) => FormatId::OpenAiResponses,
                    ProviderStreamParser::Claude(_) => FormatId::ClaudeMessages,
                    ProviderStreamParser::Gemini(_) => FormatId::GeminiGenerateContent,
                });
                if let Some(model) = provider_response_model(event, format) {
                    let summary = self.latest_summary.get_or_insert_with(Default::default);
                    let previous = summary.provider_response_model.as_deref();
                    summary.provider_response_model_conflict |=
                        previous.is_some_and(|old| !old.eq_ignore_ascii_case(model));
                    let event_type = event.get("type").and_then(Value::as_str);
                    if previous.is_none()
                        || (previous != Some(model)
                            && response_model_is_terminal(format, event_type))
                    {
                        summary.provider_response_model = Some(model.to_owned());
                    }
                }
                let frames = provider.push_event(report_context, event)?;
                if let Some(tier) = provider.actual_service_tier() {
                    let summary = self.latest_summary.get_or_insert_with(Default::default);
                    if summary.provider_actual_service_tier.as_deref() != Some(tier) {
                        summary.provider_actual_service_tier = Some(tier.to_owned());
                    }
                }
                self.observe_frames(frames);
            }
            TerminalStreamParser::OpenAIImage(_) => {
                return Err(AiSurfaceFinalizeError::new(
                    "openai:image terminal observation has no structured event entry",
                ));
            }
        }
        Ok(())
    }

    pub fn finish(
        &mut self,
        report_context: &Value,
    ) -> Result<Option<ExecutionStreamTerminalSummary>, AiSurfaceFinalizeError> {
        self.finish_with_confirmed_end(report_context, false)
    }

    pub fn finish_with_confirmed_end(
        &mut self,
        report_context: &Value,
        confirmed_end: bool,
    ) -> Result<Option<ExecutionStreamTerminalSummary>, AiSurfaceFinalizeError> {
        if let Some(record) = self.records.finish() {
            self.observe_record(report_context, record);
        }
        let result = self.finish_protocol(report_context, confirmed_end);
        if let Some(error) = self.observation_error.as_ref() {
            let summary = self.latest_summary.get_or_insert_with(Default::default);
            summary
                .observation_error
                .get_or_insert_with(|| error.clone());
        }
        result?;
        Ok(self.latest_summary.clone())
    }

    fn finish_protocol(
        &mut self,
        report_context: &Value,
        confirmed_end: bool,
    ) -> Result<(), AiSurfaceFinalizeError> {
        self.ensure_initialized(report_context);
        let Some(provider) = self.provider.as_mut() else {
            return Ok(());
        };
        match provider {
            TerminalStreamParser::Standard(provider) => {
                let gap = self.observation_error.is_some();
                let observed_end_after_gap = gap && (confirmed_end || provider.observed_end());
                // EOF alone cannot establish success across a gap in observation.
                let required_end = required_stream_end(
                    &provider_api_format_for_context(report_context),
                    report_context,
                );
                if !provider.observed_end()
                    && !observed_end_after_gap
                    && (gap || required_end.is_some())
                {
                    let summary = self.latest_summary.get_or_insert_with(Default::default);
                    if summary.parser_error.is_none() {
                        summary.observed_finish = false;
                        summary.finish_reason = None;
                        summary.parser_error = Some(required_end.map_or_else(
                            || "Upstream stream ended without a confirmed terminal event".into(),
                            |marker| format!("Upstream stream ended before {marker}"),
                        ));
                    }
                    return Ok(());
                }
                let frames = provider.finish(report_context)?;
                self.observe_frames(frames);
                if observed_end_after_gap {
                    self.latest_summary
                        .get_or_insert_with(Default::default)
                        .observed_finish = true;
                }
            }
            TerminalStreamParser::OpenAIImage(provider) => {
                if let Some(summary) = provider.finish(report_context)? {
                    self.latest_summary = Some(summary);
                }
            }
        }
        Ok(())
    }

    pub fn disable_with_error(&mut self, parser_error: impl Into<String>) {
        let parser_error = parser_error.into();
        if let Some(summary) = self.latest_summary.as_mut() {
            if summary.parser_error.is_none() {
                summary.parser_error = Some(parser_error);
            }
        } else {
            self.latest_summary = Some(ExecutionStreamTerminalSummary {
                parser_error: Some(parser_error),
                ..ExecutionStreamTerminalSummary::default()
            });
        }
        self.provider = None;
    }

    pub fn latest_summary(&self) -> Option<&ExecutionStreamTerminalSummary> {
        self.latest_summary.as_ref()
    }

    fn ensure_initialized(&mut self, report_context: &Value) {
        if self.provider.is_some() || self.latest_summary.is_some() {
            return;
        }
        let provider_api_format = provider_api_format_for_context(report_context);
        self.provider = TerminalStreamParser::for_api_format(provider_api_format.as_str());
    }

    /// 按到达顺序汇总一批规范流帧，确保终态状态机与单帧观测保持一致。
    fn observe_frames(&mut self, frames: Vec<CanonicalStreamFrame>) {
        for frame in frames {
            self.observe_frame(frame);
        }
    }

    /// 将规范流帧合并进终态摘要，并从完整失败事件提取错误与 usage。
    fn observe_frame(&mut self, frame: CanonicalStreamFrame) {
        let CanonicalStreamFrame { id, model, event } = frame;
        let summary = self
            .latest_summary
            .get_or_insert_with(|| ExecutionStreamTerminalSummary {
                response_id: Some(id.clone()),
                model: Some(model.clone()),
                ..ExecutionStreamTerminalSummary::default()
            });
        if summary.response_id.is_none() {
            summary.response_id = Some(id);
        }
        if summary.model.is_none() {
            summary.model = Some(model);
        }
        match event {
            CanonicalStreamEvent::UnknownEvent(payload)
                if openai_stream_terminal_error_body(&payload).is_some() =>
            {
                summary.unknown_event_count = summary.unknown_event_count.saturating_add(1);
                summary.observed_finish = true;
                summary.finish_reason = Some("error".to_string());
                summary.parser_error = openai_stream_terminal_error_message(&payload);
                summary.standardized_usage = payload
                    .pointer("/response/usage")
                    .and_then(|usage| canonical_usage_from_openai_usage(Some(usage)))
                    .map(standardized_usage_from_canonical);
            }
            CanonicalStreamEvent::UnknownEvent(_) => {
                summary.unknown_event_count = summary.unknown_event_count.saturating_add(1);
            }
            CanonicalStreamEvent::Finish {
                finish_reason,
                usage,
            } => {
                if let Some(parser_error) = finish_reason
                    .as_deref()
                    .filter(|reason| !canonical_stream_finish_reason_is_supported(reason))
                    .map(|reason| {
                        if reason.trim() == "error" {
                            PROVIDER_STREAM_FINISH_ERROR_MESSAGE.to_string()
                        } else {
                            format!("unsupported provider stream finish reason: {reason}")
                        }
                    })
                {
                    summary.parser_error.get_or_insert(parser_error);
                }
                summary.finish_reason = finish_reason;
                summary.standardized_usage = usage.map(standardized_usage_from_canonical);
                summary.observed_finish = true;
            }
            _ => {}
        }
    }
}

enum TerminalStreamParser {
    // 终端观测器每个流只创建一次;两个变体各自装箱,避免任一内联状态
    // (Responses/Gemini 含多个映射与 usage,Image 亦较大)撑大枚举。
    Standard(Box<ProviderStreamParser>),
    OpenAIImage(Box<OpenAiImageStreamTerminalState>),
}

impl TerminalStreamParser {
    fn for_api_format(provider_api_format: &str) -> Option<Self> {
        if provider_api_format
            .trim()
            .eq_ignore_ascii_case("openai:image")
        {
            return Some(Self::OpenAIImage(Box::default()));
        }
        let provider = match ProviderStreamParser::for_api_format(provider_api_format)? {
            ProviderStreamParser::OpenAIChat(_) => {
                ProviderStreamParser::OpenAIChat(OpenAIChatProviderState::terminal_observation())
            }
            ProviderStreamParser::OpenAIResponses(_) => ProviderStreamParser::OpenAIResponses(
                OpenAIResponsesProviderState::terminal_observation(),
            ),
            ProviderStreamParser::Gemini(_) => {
                ProviderStreamParser::Gemini(GeminiProviderState::terminal_observation())
            }
            provider @ ProviderStreamParser::Claude(_) => provider,
        };
        Some(Self::Standard(Box::new(provider)))
    }
}

#[cfg(test)]
#[path = "terminal_observation_tests.rs"]
mod terminal_observation_tests;

enum ProviderStreamParser {
    OpenAIChat(OpenAIChatProviderState),
    OpenAIResponses(OpenAIResponsesProviderState),
    Claude(ClaudeProviderState),
    Gemini(GeminiProviderState),
}

impl ProviderStreamParser {
    /// Wire evidence before `finish` is allowed to synthesize an EOF frame.
    fn observed_end(&self) -> bool {
        match self {
            Self::OpenAIChat(state) => state.observed_end,
            Self::OpenAIResponses(state) => state.observed_end(),
            Self::Claude(state) => state.observed_end,
            Self::Gemini(state) => state.observed_end(),
        }
    }

    fn for_api_format(provider_api_format: &str) -> Option<Self> {
        Some(match FormatId::parse(provider_api_format)? {
            FormatId::OpenAiChat => Self::OpenAIChat(OpenAIChatProviderState::default()),
            FormatId::OpenAiResponses | FormatId::OpenAiResponsesCompact => {
                Self::OpenAIResponses(OpenAIResponsesProviderState::default())
            }
            FormatId::ClaudeMessages => Self::Claude(ClaudeProviderState::default()),
            FormatId::GeminiGenerateContent => Self::Gemini(GeminiProviderState::default()),
            FormatId::OpenAiEmbedding
            | FormatId::OpenAiRealtime
            | FormatId::OpenAiSearch
            | FormatId::OpenAiRerank
            | FormatId::GeminiEmbedding
            | FormatId::GeminiInteractions
            | FormatId::GeminiDecisions
            | FormatId::JinaEmbedding
            | FormatId::JinaRerank
            | FormatId::DoubaoEmbedding
            | FormatId::AliyunMultimodalEmbedding
            | FormatId::CodexLive => return None,
        })
    }

    fn push_line(
        &mut self,
        report_context: &Value,
        line: Vec<u8>,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        match self {
            ProviderStreamParser::OpenAIChat(state) => state.push_line(report_context, line),
            ProviderStreamParser::OpenAIResponses(state) => state.push_line(report_context, line),
            ProviderStreamParser::Claude(state) => state.push_line(report_context, line),
            ProviderStreamParser::Gemini(state) => state.push_line(report_context, line),
        }
    }

    fn push_event(
        &mut self,
        report_context: &Value,
        event: &Value,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        match self {
            ProviderStreamParser::OpenAIResponses(state) => state.push_event(report_context, event),
            ProviderStreamParser::OpenAIChat(state) => state.push_event(report_context, event),
            ProviderStreamParser::Claude(state) => state.push_event(report_context, event),
            ProviderStreamParser::Gemini(state) => state.push_event(report_context, event),
        }
    }

    fn finish(
        &mut self,
        report_context: &Value,
    ) -> Result<Vec<CanonicalStreamFrame>, AiSurfaceFinalizeError> {
        match self {
            ProviderStreamParser::OpenAIChat(state) => state.finish(report_context),
            ProviderStreamParser::OpenAIResponses(state) => state.finish(report_context),
            ProviderStreamParser::Claude(state) => state.finish(report_context),
            ProviderStreamParser::Gemini(state) => state.finish(report_context),
        }
    }

    fn actual_service_tier(&self) -> Option<&str> {
        match self {
            ProviderStreamParser::OpenAIChat(state) => state.actual_service_tier(),
            ProviderStreamParser::OpenAIResponses(state) => state.actual_service_tier(),
            ProviderStreamParser::Claude(_) | ProviderStreamParser::Gemini(_) => None,
        }
    }

    /// provider 解析状态已观察到的 usage；矩阵据此填充失败终态，避免再次解码。
    fn known_usage(&self) -> Option<CanonicalUsage> {
        match self {
            ProviderStreamParser::OpenAIChat(state) => state.known_usage(),
            ProviderStreamParser::OpenAIResponses(state) => state.known_usage(),
            ProviderStreamParser::Claude(state) => state.known_usage(),
            ProviderStreamParser::Gemini(state) => state.known_usage(),
        }
    }
}

enum ClientStreamEmitter {
    OpenAIChat(OpenAIChatClientEmitter),
    OpenAIResponses(Box<OpenAIResponsesClientEmitter>),
    Claude(ClaudeClientEmitter),
    Gemini(GeminiClientEmitter),
}

fn provider_api_format_for_context(report_context: &Value) -> String {
    string_context_field(report_context, "provider_stream_event_api_format")
        .or_else(|| string_context_field(report_context, "provider_stream_api_format"))
        .or_else(|| string_context_field(report_context, "provider_api_format"))
        .unwrap_or_default()
}

fn string_context_field(report_context: &Value, key: &str) -> Option<String> {
    let value = report_context.get(key)?.as_str()?.trim();
    (!value.is_empty()).then(|| value.to_ascii_lowercase())
}

fn client_api_format_for_context(report_context: &Value) -> String {
    report_context
        .get("client_api_format")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn standardized_usage_from_canonical(usage: CanonicalUsage) -> StandardizedUsage {
    let mut standardized = StandardizedUsage::new();
    standardized.input_tokens = usage.input_tokens as i64;
    standardized.output_tokens = usage.output_tokens as i64;
    standardized.cache_creation_tokens = usage.cache_creation_tokens as i64;
    standardized.cache_creation_ephemeral_5m_tokens =
        usage.cache_creation_ephemeral_5m_tokens as i64;
    standardized.cache_creation_ephemeral_1h_tokens =
        usage.cache_creation_ephemeral_1h_tokens as i64;
    standardized.cache_read_tokens = usage.cache_read_tokens as i64;
    standardized.reasoning_tokens = usage.reasoning_tokens as i64;
    standardized.dimensions.insert(
        "total_tokens".to_string(),
        serde_json::json!(usage.total_tokens),
    );
    standardized.normalize_cache_creation_breakdown()
}

impl ClientStreamEmitter {
    fn for_api_format(client_api_format: &str, report_context: &Value) -> Option<Self> {
        Some(match FormatId::parse(client_api_format)? {
            FormatId::OpenAiChat => Self::OpenAIChat(OpenAIChatClientEmitter::default()),
            FormatId::OpenAiResponses | FormatId::OpenAiResponsesCompact => {
                Self::OpenAIResponses(Box::new(OpenAIResponsesClientEmitter::with_report_context(
                    report_context,
                )))
            }
            FormatId::ClaudeMessages => {
                Self::Claude(ClaudeClientEmitter::default().with_agent_bridge_handle(
                    crate::formats::agent_bridge::agent_bridge_response_handle_from_report_context(
                        report_context,
                    ),
                ))
            }
            FormatId::GeminiGenerateContent => Self::Gemini(GeminiClientEmitter::with_wire_mode(
                resolve_gemini_stream_wire_mode(report_context)
                    .unwrap_or(GeminiStreamWireMode::Sse),
            )),
            FormatId::OpenAiEmbedding
            | FormatId::OpenAiRealtime
            | FormatId::OpenAiSearch
            | FormatId::OpenAiRerank
            | FormatId::GeminiEmbedding
            | FormatId::GeminiInteractions
            | FormatId::GeminiDecisions
            | FormatId::JinaEmbedding
            | FormatId::JinaRerank
            | FormatId::DoubaoEmbedding
            | FormatId::AliyunMultimodalEmbedding
            | FormatId::CodexLive => return None,
        })
    }

    fn emit(&mut self, frame: CanonicalStreamFrame) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        match self {
            ClientStreamEmitter::OpenAIChat(state) => state.emit(frame),
            ClientStreamEmitter::OpenAIResponses(state) => state.emit(frame),
            ClientStreamEmitter::Claude(state) => state.emit(frame),
            ClientStreamEmitter::Gemini(state) => state.emit(frame),
        }
    }

    fn set_actual_service_tier(&mut self, value: Option<&str>) {
        match self {
            ClientStreamEmitter::OpenAIChat(state) => state.set_actual_service_tier(value),
            ClientStreamEmitter::OpenAIResponses(state) => state.set_actual_service_tier(value),
            ClientStreamEmitter::Claude(_) | ClientStreamEmitter::Gemini(_) => {}
        }
    }

    /// 只有 Responses 失败终态需要累积 usage；其他客户端格式无此语义。
    fn set_known_usage(&mut self, usage: Option<&CanonicalUsage>) {
        if let ClientStreamEmitter::OpenAIResponses(state) = self {
            state.set_known_usage(usage);
        }
    }

    fn finish(&mut self) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        match self {
            ClientStreamEmitter::OpenAIChat(state) => state.finish(),
            ClientStreamEmitter::OpenAIResponses(state) => state.finish(),
            ClientStreamEmitter::Claude(state) => state.finish(),
            ClientStreamEmitter::Gemini(state) => state.finish(),
        }
    }

    fn emit_error(&mut self, error_body: Value) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        match self {
            ClientStreamEmitter::OpenAIResponses(state) => state.emit_error(error_body),
            ClientStreamEmitter::Claude(_) => {
                let event = error_body.get("type").and_then(Value::as_str);
                encode_json_sse(event, &error_body)
            }
            ClientStreamEmitter::OpenAIChat(_) => encode_json_sse(None, &error_body),
            ClientStreamEmitter::Gemini(state) => state.emit_error(error_body),
        }
    }

    fn emit_unknown_event(&mut self, payload: &Value) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let Some(error_body) = build_core_error_body_for_client_format(
            self.api_format(),
            &unsupported_stream_event_message(payload),
            Some("unsupported_stream_event"),
            LocalCoreSyncErrorKind::ServerError,
        ) else {
            return Ok(Vec::new());
        };
        self.emit_error(error_body)
    }

    /// 保留 Responses/Chat 可表达的完整失败帧；其他格式仅转换其结构化错误主体。
    fn emit_terminal_error_frame(
        &mut self,
        frame: CanonicalStreamFrame,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        if matches!(
            self,
            ClientStreamEmitter::OpenAIChat(_) | ClientStreamEmitter::OpenAIResponses(_)
        ) {
            return self.emit(frame);
        }
        let CanonicalStreamEvent::UnknownEvent(payload) = frame.event else {
            return self.emit(frame);
        };
        let Some(source_error_body) = openai_stream_terminal_error_body(&payload) else {
            return self.emit_unknown_event(&payload);
        };
        let Some(error) = source_error_body.get("error") else {
            return self.emit_unknown_event(&payload);
        };
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Upstream stream ended with an error");
        let code = error.get("code").and_then(Value::as_str);
        let Some(error_body) = build_core_error_body_for_client_format(
            self.api_format(),
            message,
            code,
            LocalCoreSyncErrorKind::ServerError,
        ) else {
            return Ok(Vec::new());
        };
        self.emit_error(error_body)
    }

    fn emit_finish_reason_error(
        &mut self,
        finish_reason: &str,
    ) -> Result<Vec<u8>, AiSurfaceFinalizeError> {
        let (message, code) = if finish_reason.trim() == "error" {
            (
                PROVIDER_STREAM_FINISH_ERROR_MESSAGE.to_string(),
                "stream_terminal_error",
            )
        } else {
            (
                format!(
                    "Unsupported provider stream finish reason cannot be converted losslessly: field $.finish_reason = {}",
                    serde_json::json!(finish_reason)
                ),
                "unsupported_finish_reason",
            )
        };
        let Some(error_body) = build_core_error_body_for_client_format(
            self.api_format(),
            &message,
            Some(code),
            LocalCoreSyncErrorKind::ServerError,
        ) else {
            return Ok(Vec::new());
        };
        self.emit_error(error_body)
    }

    fn api_format(&self) -> &'static str {
        match self {
            ClientStreamEmitter::OpenAIChat(_) => "openai:chat",
            ClientStreamEmitter::OpenAIResponses(_) => "openai:responses",
            ClientStreamEmitter::Claude(_) => "claude:messages",
            ClientStreamEmitter::Gemini(_) => "gemini:generate_content",
        }
    }
}

fn canonical_stream_finish_reason_is_supported(finish_reason: &str) -> bool {
    matches!(
        finish_reason.trim(),
        "stop" | "length" | "tool_calls" | "function_call" | "content_filter"
    )
}

fn build_client_error_body_for_line(
    report_context: &Value,
    line: &[u8],
) -> Option<(Value, Option<CanonicalUsage>)> {
    let value = decode_json_data_line(line)?;
    let provider_api_format = provider_api_format_for_context(report_context);
    let client_api_format = report_context
        .get("client_api_format")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (message, code, kind) = parse_provider_error(&provider_api_format, &value)?;
    let body = build_core_error_body_for_client_format(
        &client_api_format,
        &message,
        code.as_deref(),
        kind,
    )?;
    // 复用本条错误行已经解析出的 Value，不额外解码。
    let usage = provider_usage_from_value(&provider_api_format, &value);
    Some((body, usage))
}

/// 从已解析的 provider 载荷提取 usage；仅错误行路径使用。
fn provider_usage_from_value(provider_api_format: &str, value: &Value) -> Option<CanonicalUsage> {
    let format = FormatId::parse(provider_api_format)?;
    let usage = match format {
        FormatId::GeminiGenerateContent => value
            .get("usageMetadata")
            .or_else(|| value.get("response")?.get("usageMetadata")),
        FormatId::ClaudeMessages => value
            .get("message")
            .and_then(|message| message.get("usage"))
            .or_else(|| value.get("usage")),
        FormatId::OpenAiResponses | FormatId::OpenAiResponsesCompact => value
            .get("response")
            .and_then(|response| response.get("usage"))
            .or_else(|| value.get("usage")),
        _ => value.get("usage"),
    };
    match format {
        FormatId::GeminiGenerateContent => canonical_usage_from_gemini_usage(usage),
        FormatId::ClaudeMessages => canonical_usage_from_claude_usage(usage),
        _ => canonical_usage_from_openai_usage(usage),
    }
}

fn parse_provider_error(
    provider_api_format: &str,
    payload: &Value,
) -> Option<(String, Option<String>, LocalCoreSyncErrorKind)> {
    match FormatId::parse(provider_api_format)? {
        FormatId::OpenAiChat | FormatId::OpenAiResponses | FormatId::OpenAiResponsesCompact => {
            parse_openai_error(payload)
        }
        FormatId::ClaudeMessages => parse_claude_error(payload),
        FormatId::GeminiGenerateContent
        | FormatId::GeminiInteractions
        | FormatId::GeminiDecisions => parse_gemini_error(payload),
        FormatId::OpenAiEmbedding
        | FormatId::OpenAiRealtime
        | FormatId::OpenAiSearch
        | FormatId::OpenAiRerank
        | FormatId::GeminiEmbedding
        | FormatId::JinaEmbedding
        | FormatId::JinaRerank
        | FormatId::DoubaoEmbedding
        | FormatId::AliyunMultimodalEmbedding
        | FormatId::CodexLive => None,
    }
}

fn parse_openai_error(payload: &Value) -> Option<(String, Option<String>, LocalCoreSyncErrorKind)> {
    let error_body = openai_stream_terminal_error_body(payload)?;
    let error = error_body.get("error")?.as_object()?;
    let message = error.get("message").and_then(Value::as_str)?.to_string();
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let kind = match error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "invalid_request_error" => LocalCoreSyncErrorKind::InvalidRequest,
        "authentication_error" => LocalCoreSyncErrorKind::Authentication,
        "permission_error" => LocalCoreSyncErrorKind::PermissionDenied,
        "not_found_error" => LocalCoreSyncErrorKind::NotFound,
        "rate_limit_error" => LocalCoreSyncErrorKind::RateLimit,
        "context_length_exceeded" => LocalCoreSyncErrorKind::ContextLengthExceeded,
        "overloaded_error" => LocalCoreSyncErrorKind::Overloaded,
        _ => LocalCoreSyncErrorKind::ServerError,
    };
    Some((message, code, kind))
}

fn parse_claude_error(payload: &Value) -> Option<(String, Option<String>, LocalCoreSyncErrorKind)> {
    let error = payload.get("error")?.as_object()?;
    let message = error.get("message").and_then(Value::as_str)?.to_string();
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let kind = match error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "invalid_request_error" => LocalCoreSyncErrorKind::InvalidRequest,
        "authentication_error" => LocalCoreSyncErrorKind::Authentication,
        "permission_error" => LocalCoreSyncErrorKind::PermissionDenied,
        "not_found_error" => LocalCoreSyncErrorKind::NotFound,
        "rate_limit_error" => LocalCoreSyncErrorKind::RateLimit,
        "overloaded_error" => LocalCoreSyncErrorKind::Overloaded,
        _ => LocalCoreSyncErrorKind::ServerError,
    };
    Some((message, code, kind))
}

fn parse_gemini_error(payload: &Value) -> Option<(String, Option<String>, LocalCoreSyncErrorKind)> {
    let error = payload.get("error")?.as_object()?;
    let message = error.get("message").and_then(Value::as_str)?.to_string();
    let code = error.get("code").map(|value| match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    });
    let kind = match error
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "INVALID_ARGUMENT" => LocalCoreSyncErrorKind::InvalidRequest,
        "UNAUTHENTICATED" => LocalCoreSyncErrorKind::Authentication,
        "PERMISSION_DENIED" => LocalCoreSyncErrorKind::PermissionDenied,
        "NOT_FOUND" => LocalCoreSyncErrorKind::NotFound,
        "RESOURCE_EXHAUSTED" => LocalCoreSyncErrorKind::RateLimit,
        "UNAVAILABLE" => LocalCoreSyncErrorKind::Overloaded,
        _ => LocalCoreSyncErrorKind::ServerError,
    };
    let code = code.filter(|value| !value.is_empty());
    Some((message, code, kind))
}

#[cfg(test)]
mod tests {
    use super::{StreamingStandardFormatMatrix, StreamingStandardTerminalObserver};
    use crate::formats::{
        context::FormatContext, openai::namespace::NamespaceToolAliases, registry::convert_request,
    };
    use serde_json::{json, Value};

    fn report_context(provider_api_format: &str, client_api_format: &str) -> Value {
        json!({
            "provider_api_format": provider_api_format,
            "client_api_format": client_api_format,
            "mapped_model": "test-model",
        })
    }

    fn data_line(value: Value) -> Vec<u8> {
        format!("data: {}\n", value).into_bytes()
    }

    #[test]
    fn upstream_eof_requires_a_wire_terminal_only_on_identified_routes() {
        let chat = json!({"choices":[{"index":0,"delta":{"content":"partial"}}]});
        let gemini = json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]});
        for (source, url, chunk, missing) in [
            (
                "openai:chat",
                "https://api.openai.com/v1/chat/completions",
                chat.clone(),
                true,
            ),
            (
                "openai:chat",
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
                chat.clone(),
                true,
            ),
            (
                "openai:chat",
                "https://proxy.example/v1/chat/completions",
                chat,
                false,
            ),
            (
                "gemini:generate_content",
                "https://us-central1-aiplatform.googleapis.com/v1",
                gemini.clone(),
                true,
            ),
            (
                "gemini:generate_content",
                "https://generativelanguage.googleapis.com/v1beta",
                json!({"candidates":[{"finishReason":" ","content":{"parts":[{"text":"partial"}]}}]}),
                true,
            ),
            (
                "gemini:generate_content",
                "https://proxy.example/v1",
                gemini,
                false,
            ),
            (
                "claude:messages",
                "https://api.anthropic.com/v1/messages",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
                true,
            ),
            (
                "openai:responses",
                "https://proxy.example/v1/responses",
                json!({"type":"response.output_text.delta","delta":"partial"}),
                true,
            ),
        ] {
            let mut ctx = report_context(source, "claude:messages");
            ctx["upstream_url"] = json!(url);
            let mut matrix = StreamingStandardFormatMatrix::default();
            let mut observer = StreamingStandardTerminalObserver::default();
            matrix
                .transform_line(&ctx, data_line(chunk.clone()))
                .unwrap();
            observer.push_line(&ctx, data_line(chunk)).unwrap();
            let tail = String::from_utf8(matrix.finish(&ctx).unwrap()).unwrap();
            assert_eq!(
                tail.contains("event: error"),
                missing,
                "{source} {url}: {tail}"
            );
            assert_eq!(
                tail.contains("event: message_stop"),
                !missing,
                "{source} {url}: {tail}"
            );
            let summary = observer.finish(&ctx).unwrap().unwrap();
            assert_eq!(summary.parser_error.is_some(), missing, "{source} {url}");
            assert_eq!(summary.observed_finish, !missing, "{source} {url}");
        }
    }

    #[test]
    fn chat_done_marker_allows_the_existing_successful_flush() {
        let mut ctx = report_context("openai:chat", "claude:messages");
        ctx["upstream_url"] = json!("https://api.openai.com/v1/chat/completions");
        let mut matrix = StreamingStandardFormatMatrix::default();
        matrix
            .transform_line(
                &ctx,
                data_line(json!({"choices":[{"delta":{"content":"whole"}}]})),
            )
            .unwrap();
        let before_done = matrix
            .transform_line(
                &ctx,
                data_line(json!({"usage":{"completion_tokens":6,"prompt_tokens":2}})),
            )
            .unwrap();
        assert!(!String::from_utf8(before_done)
            .unwrap()
            .contains("message_stop"));
        let mut end = matrix
            .transform_line(&ctx, b"data: [DONE]\r\n".to_vec())
            .unwrap();
        end.extend(matrix.finish(&ctx).unwrap());
        let tail = String::from_utf8(end).unwrap();
        assert!(tail.contains("event: message_stop"), "{tail}");
        assert!(tail.contains("\"output_tokens\":6"), "{tail}");
    }

    #[test]
    fn early_chat_usage_does_not_replace_a_later_length_reason() {
        let mut ctx = report_context("openai:chat", "claude:messages");
        ctx["upstream_url"] = json!("https://api.openai.com/v1/chat/completions");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut wire = Vec::new();
        for chunk in [
            json!({"choices":[{"delta":{"content":"partial"}}]}),
            json!({"usage":{"completion_tokens":6,"prompt_tokens":2}}),
            json!({"choices":[{"delta":{},"finish_reason":"length"}]}),
            json!({"choices":[]}),
        ] {
            wire.extend(matrix.transform_line(&ctx, data_line(chunk)).unwrap());
        }
        wire.extend(
            matrix
                .transform_line(&ctx, b"data: [DONE]\n".to_vec())
                .unwrap(),
        );
        wire.extend(matrix.finish(&ctx).unwrap());
        let events = json_data_events(&wire);
        let finish = events
            .iter()
            .find(|e| e["type"] == "message_delta")
            .unwrap();
        assert_eq!(finish["delta"]["stop_reason"], "max_tokens");
        assert_eq!(finish["usage"]["output_tokens"], 6);
    }

    /// 提取测试输出中的 JSON `data:` 事件，并忽略协议终止标记。
    fn json_data_events(bytes: &[u8]) -> Vec<Value> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|payload| *payload != "[DONE]")
            .filter_map(|payload| serde_json::from_str(payload).ok())
            .collect()
    }

    /// 构造只有 `event:` 行的测试输入，用于验证跨行状态不会提前提交。
    fn event_only_line(event: &str) -> Vec<u8> {
        format!("event: {event}\n").into_bytes()
    }

    /// Gemini runs `googleSearch` inside Google, so a grounded streaming answer
    /// carries its evidence as `groundingMetadata` on the final chunk and never
    /// as a tool call. Each client family has to receive it in its own citation
    /// shape, or the answer streams out unverifiable.
    #[test]
    fn streams_gemini_grounding_to_every_client_as_native_citations() {
        let text = "今天是 2026 年";
        let first = json!({
            "responseId": "resp_grounded",
            "modelVersion": "gemini-3.8-flash",
            "candidates": [{
                "index": 0,
                "content": {"role": "model", "parts": [{"text": text}]}
            }]
        });
        let last = json!({
            "responseId": "resp_grounded",
            "modelVersion": "gemini-3.8-flash",
            "candidates": [{
                "index": 0,
                "finishReason": "STOP",
                "content": {"role": "model", "parts": [{"text": text}]},
                "groundingMetadata": {
                    "webSearchQueries": ["current UTC date"],
                    "groundingChunks": [{
                        "web": {"uri": "https://time.gov/", "title": "time.gov"}
                    }],
                    "groundingSupports": [{
                        "segment": {"startIndex": 0, "endIndex": 15},
                        "groundingChunkIndices": [0]
                    }]
                }
            }]
        });

        for (client_api_format, marker) in [
            ("openai:chat", "\"annotations\":[{\"type\":\"url_citation\""),
            (
                "openai:responses",
                "event: response.output_text.annotation.added\n",
            ),
            ("claude:messages", "\"type\":\"citations_delta\""),
        ] {
            let context = report_context("gemini:generate_content", client_api_format);
            let mut matrix = StreamingStandardFormatMatrix::default();
            let mut output = matrix
                .transform_line(&context, data_line(first.clone()))
                .expect("text chunk");
            output.extend(
                matrix
                    .transform_line(&context, data_line(last.clone()))
                    .expect("grounded chunk"),
            );
            output.extend(matrix.finish(&context).expect("finish"));
            let sse = String::from_utf8(output).expect("valid SSE");

            assert!(
                sse.contains(marker),
                "{client_api_format} missing citations: {sse}"
            );
            assert!(
                sse.contains("https://time.gov/"),
                "{client_api_format} missing source url: {sse}"
            );
            assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        }
    }

    /// 最后一帧可以只带引用；合并多个文本 part 后仍只输出一次正确的字符区间。
    #[test]
    fn streams_gemini_grounding_from_metadata_only_terminal_with_part_offsets() {
        let context = report_context("gemini:generate_content", "openai:responses");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();
        for candidate in [
            json!({"content": {"parts": [{"text": "前言"}, {"text": "今天是 2026 年"}]}}),
            json!({
                "finishReason": "STOP",
                "grounding_metadata": {
                    "grounding_chunks": [{"web": {"uri": "https://time.gov/", "title": "time.gov"}}],
                    "grounding_supports": [{
                        "segment": {"part_index": 1, "start_index": 0, "end_index": 15},
                        "grounding_chunk_indices": [0]
                    }]
                }
            }),
        ] {
            output.extend(matrix.transform_line(&context, data_line(json!({
                "responseId": "resp_parts", "modelVersion": "gemini-test", "candidates": [candidate]
            }))).unwrap());
        }
        output.extend(matrix.finish(&context).unwrap());
        let annotations = json_data_events(&output)
            .into_iter()
            .filter(|event| event["type"] == "response.output_text.annotation.added")
            .collect::<Vec<_>>();
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0]["annotation"]["start_index"], 2);
        assert_eq!(annotations[0]["annotation"]["end_index"], 11);
    }

    /// The citation frame is emitted once the answer is whole, so a provider
    /// that closes the stream without a `finishReason` must still deliver it.
    #[test]
    fn streams_gemini_grounding_even_when_the_provider_never_sends_a_finish_reason() {
        let context = report_context("gemini:generate_content", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "responseId": "resp_grounded",
                    "modelVersion": "gemini-3.8-flash",
                    "candidates": [{
                        "index": 0,
                        "content": {"role": "model", "parts": [{"text": "grounded"}]},
                        "groundingMetadata": {
                            "groundingChunks": [{"web": {"uri": "https://time.gov/"}}]
                        }
                    }]
                })),
            )
            .expect("grounded chunk");
        output.extend(matrix.finish(&context).expect("finish"));
        let sse = String::from_utf8(output).expect("valid SSE");

        assert!(
            sse.contains("url_citation") && sse.contains("https://time.gov/"),
            "{sse}"
        );
    }

    /// 验证 Gemini 畸形函数调用进入失败摘要，并从完整失败帧保留 usage。
    #[test]
    fn streams_gemini_web_search_function_call_to_responses_function_call_for_function_tool() {
        let mut context = report_context("gemini:generate_content", "openai:responses");
        context["original_request_body"] = json!({
            "model": "gemini-3.8-flash",
            "tools": [{
                "type": "function",
                "name": "web_search",
                "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
            }]
        });
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "response": {
                        "responseId": "resp_ws_function",
                        "modelVersion": "gemini-3.8-flash",
                        "candidates": [{
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [{
                                    "thoughtSignature": "signature",
                                    "functionCall": {
                                        "name": "web_search",
                                        "args": {"query": "conpty newline"},
                                        "id": "call_109312"
                                    }
                                }]
                            },
                            "finishReason": "STOP"
                        }]
                    }
                })),
            )
            .expect("Gemini function call should transform");
        output.extend(matrix.finish(&context).expect("stream should finish"));

        let events = json_data_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .expect("response should complete");
        let items = completed["response"]["output"]
            .as_array()
            .expect("completed response should carry output");
        assert!(
            items.iter().all(|item| item["type"] != "web_search_call"),
            "{items:?}"
        );
        let call = items
            .iter()
            .find(|item| item["type"] == "function_call")
            .expect("function tool call should stay a function_call");
        assert_eq!(call["name"], "web_search");
        assert_eq!(call["call_id"], "call_109312");
    }

    #[test]
    fn terminal_observer_marks_malformed_gemini_function_call_as_failure() {
        let context = report_context("gemini:generate_content", "openai:responses");
        let mut observer = StreamingStandardTerminalObserver::default();
        observer
            .push_line(
                &context,
                data_line(json!({
                    "response": {
                        "responseId": "resp_malformed_tool_call",
                        "modelVersion": "gemini-3.7-flash-tiered",
                        "candidates": [{
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [{"thoughtSignature": "signature", "text": ""}]
                            },
                            "finishReason": "MALFORMED_FUNCTION_CALL",
                            "finishMessage": "Malformed function call: Function call is empty - no input to parse."
                        }],
                        "usageMetadata": {
                            "promptTokenCount": 206744,
                            "cachedContentTokenCount": 203947,
                            "thoughtsTokenCount": 1130,
                            "totalTokenCount": 207874
                        }
                    },
                    "responseId": "resp_malformed_tool_call"
                })),
            )
            .expect("Gemini terminal frame should parse");

        let summary = observer
            .finish(&context)
            .expect("terminal observation should finish")
            .expect("Gemini terminal frame should produce a summary");

        assert!(summary.observed_finish);
        assert_eq!(summary.finish_reason.as_deref(), Some("error"));
        assert_eq!(
            summary.parser_error.as_deref(),
            Some("Malformed function call: Function call is empty - no input to parse.")
        );
        let usage = summary
            .standardized_usage
            .expect("failed Gemini terminal should preserve usage");
        assert_eq!(usage.input_tokens, 206744);
        assert_eq!(usage.output_tokens, 1130);
        assert_eq!(usage.cache_read_tokens, 203947);
    }

    /// 验证 Gemini 首个非空 thought 立即转换为 Responses reasoning delta。
    #[test]
    fn streams_gemini_thought_text_to_openai_responses_immediately() {
        let context = report_context("gemini:generate_content", "openai:responses");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "response": {
                        "responseId": "resp_reasoning_123",
                        "modelVersion": "gemini-3.7-flash-tiered",
                        "candidates": [{
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [{"thought": true, "text": "checking"}]
                            }
                        }]
                    }
                })),
            )
            .expect("first Gemini thought chunk should transform");
        let sse = String::from_utf8(output).expect("reasoning SSE should be utf8");

        assert!(
            sse.contains("event: response.reasoning_text.delta\n"),
            "{sse}"
        );
        assert!(
            !sse.contains("event: response.reasoning_summary_text.delta\n"),
            "{sse}"
        );
        assert!(sse.contains("\"delta\":\"checking\""), "{sse}");
    }

    /// 验证已提交 Gemini 流的畸形工具终止原因输出完整 Responses 失败事件。
    #[test]
    fn transforms_malformed_gemini_function_call_to_responses_failed() {
        let context = report_context("gemini:generate_content", "openai:responses");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "response": {
                        "responseId": "resp_malformed_tool_call",
                        "modelVersion": "gemini-3.7-flash-tiered",
                        "candidates": [{
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [{
                                    "text": "",
                                    "thoughtSignature": "opaque-thought-signature"
                                }]
                            },
                            "finishReason": "MALFORMED_FUNCTION_CALL",
                            "finishMessage": "Malformed function call: Function call is empty - no input to parse."
                        }],
                        "usageMetadata": {
                            "promptTokenCount": 206744,
                            "cachedContentTokenCount": 203947,
                            "thoughtsTokenCount": 1130,
                            "totalTokenCount": 207874
                        }
                    }
                })),
            )
            .expect("malformed Gemini terminal should transform to a stream error");
        let sse = String::from_utf8(output).expect("failed response SSE should be utf8");

        assert!(sse.contains("event: response.failed\n"), "{sse}");
        assert!(sse.contains("\"type\":\"response.failed\""), "{sse}");
        assert!(
            sse.contains("\"code\":\"MALFORMED_FUNCTION_CALL\""),
            "{sse}"
        );
        assert!(
            sse.contains(
                "\"message\":\"Malformed function call: Function call is empty - no input to parse.\""
            ),
            "{sse}"
        );
        assert!(sse.contains("\"input_tokens\":206744"), "{sse}");
        assert!(sse.contains("\"output_tokens\":1130"), "{sse}");
        assert!(sse.contains("\"cached_tokens\":203947"), "{sse}");
        assert!(!sse.contains("unsupported_finish_reason"), "{sse}");
        assert!(matrix
            .finish(&context)
            .expect("failed matrix should stay terminated")
            .is_empty());
    }

    #[test]
    fn client_carrier_rejection_after_visible_output_becomes_failed_response() {
        let context = report_context("claude:messages", "openai:responses");
        let mut matrix = StreamingStandardFormatMatrix::default();
        matrix
            .transform_line(&context, data_line(json!({
                "type": "message_start",
                "message": {"id":"msg_carrier_failure","model":"claude-review","usage":{"input_tokens":7,"output_tokens":0}}
            })))
            .expect("start");
        let visible = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "thinking_delta", "thinking": "visible"}
                })),
            )
            .expect("visible reasoning should stream");
        assert!(json_data_events(&visible).iter().any(|event| {
            event["type"] == "response.reasoning_text.delta" && event["delta"] == "visible"
        }));
        let failed = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "signature_delta", "signature": "aether-claude-reasoning-carrier-v1:signature:eA"}
                })),
            )
            .expect("carrier rejection should be encoded as failed response");
        let events = json_data_events(&failed);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "response.failed")
                .count(),
            1
        );
        let response = &events
            .iter()
            .find(|event| event["type"] == "response.failed")
            .expect("failure")["response"];
        assert_eq!(response["id"], "msg_carrier_failure");
        assert_eq!(response["model"], "claude-review");
        assert_eq!(response["status"], "failed");
        assert_eq!(response["usage"]["input_tokens"], 7);
        assert_eq!(response["output"][0]["content"][0]["text"], "visible");
        assert_eq!(response["output"][0]["status"], "incomplete");
        assert!(!events
            .iter()
            .any(|event| event["type"] == "response.completed"));
        assert!(matrix.finish(&context).expect("terminated").is_empty());
    }

    #[test]
    fn event_only_stream_types_convert_across_standard_formats() {
        let responses_payload = json!({
            "response": {
                "id": "resp_event_only_123",
                "model": "gpt-5.4",
                "status": "in_progress",
                "output": [],
            },
        });

        let mut claude_matrix = StreamingStandardFormatMatrix::default();
        let claude_context = report_context("openai:responses", "claude:messages");
        assert!(claude_matrix
            .transform_line(&claude_context, event_only_line("response.created"))
            .expect("event should parse")
            .is_empty());
        let claude_output = claude_matrix
            .transform_line(&claude_context, data_line(responses_payload))
            .expect("response.created should convert to Claude");
        assert!(String::from_utf8_lossy(&claude_output).contains("event: message_start"));

        let mut gemini_matrix = StreamingStandardFormatMatrix::default();
        let gemini_context = report_context("openai:responses", "gemini:generate_content");
        gemini_matrix
            .transform_line(
                &gemini_context,
                event_only_line("response.output_text.delta"),
            )
            .expect("event should parse");
        let gemini_output = gemini_matrix
            .transform_line(
                &gemini_context,
                data_line(json!({
                    "response_id": "resp_event_only_123",
                    "delta": "hello",
                })),
            )
            .expect("text delta should convert to Gemini");
        assert!(String::from_utf8_lossy(&gemini_output).contains("\"text\":\"hello\""));

        let mut chat_matrix = StreamingStandardFormatMatrix::default();
        let chat_context = report_context("claude:messages", "openai:chat");
        chat_matrix
            .transform_line(&chat_context, event_only_line("message_start"))
            .expect("event should parse");
        let chat_output = chat_matrix
            .transform_line(
                &chat_context,
                data_line(json!({
                    "message": {
                        "id": "msg_event_only_123",
                        "model": "claude-sonnet-4-5",
                    },
                })),
            )
            .expect("message_start should convert to Chat");
        assert!(
            String::from_utf8_lossy(&chat_output).contains("\"delta\":{\"role\":\"assistant\"}")
        );
    }

    #[test]
    fn streamed_chat_tool_call_records_responses_continuation_history() {
        let report_context = json!({
            "provider_api_format": "openai:chat",
            "client_api_format": "openai:responses",
            "mapped_model": "deepseek-v4-flash",
            "needs_conversion": true,
            "original_request_body": {
                "model": "deepseek-v4-flash",
                "input": [{"role": "user", "content": "perform a deep scan"}]
            }
        });
        let mut matrix = StreamingStandardFormatMatrix::default();
        matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_history_stream_test_1",
                    "model": "deepseek-v4-flash",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_history_stream_test_1",
                                "type": "function",
                                "function": {
                                    "name": "create_discovery_manifest",
                                    "arguments": "{\"root\":"
                                }
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                })),
            )
            .expect("tool start should convert");
        matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_history_stream_test_1",
                    "model": "deepseek-v4-flash",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "function": {"arguments": "\"src\"}"}
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                })),
            )
            .expect("tool arguments should convert");
        let terminal = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_history_stream_test_1",
                    "model": "deepseek-v4-flash",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {
                        "prompt_tokens": 10,
                        "completion_tokens": 4,
                        "total_tokens": 14
                    }
                })),
            )
            .expect("tool finish should convert");
        let terminal_sse = String::from_utf8(terminal).expect("SSE should be utf8");
        assert!(terminal_sse.contains("event: response.function_call_arguments.done"));
        assert!(terminal_sse.contains("event: response.output_item.done"));
        assert!(terminal_sse.contains("event: response.completed"));
        let persisted = matrix
            .take_response_history_record()
            .expect("completed stream should expose one persistence record");
        assert!(persisted
            .storage_key
            .starts_with("ai:responses:history:v1:"));
        assert!(persisted.payload.contains("resp_history_stream_test_1"));
        assert!(matrix.take_response_history_record().is_none());

        let continuation = convert_request(
            "openai:responses",
            "openai:chat",
            &json!({
                "model": "deepseek-v4-flash",
                "previous_response_id": "resp_history_stream_test_1",
                "input": [{
                    "type": "function_call_output",
                    "call_id": "call_history_stream_test_1",
                    "output": "manifest-created"
                }]
            }),
            &FormatContext::default(),
        )
        .expect("streamed response history should restore the next Chat request");
        assert_eq!(continuation["messages"][1]["role"], "assistant");
        assert_eq!(
            continuation["messages"][1]["tool_calls"][0]["id"],
            "call_history_stream_test_1"
        );
        assert_eq!(continuation["messages"][2]["role"], "tool");
        assert_eq!(
            continuation["messages"][2]["tool_call_id"],
            "call_history_stream_test_1"
        );
    }

    #[test]
    fn streamed_chat_namespace_tool_call_restores_responses_identity() {
        let report_context = json!({
            "provider_api_format": "openai:chat",
            "client_api_format": "openai:responses",
            "mapped_model": "qwen",
            "needs_conversion": true,
            "original_request_body": {
                "model": "qwen",
                "input": [{"role": "user", "content": "write the report"}],
                "tools": [
                    {
                        "type": "function",
                        "name": "vulnerability_report",
                        "parameters": {"type": "object", "properties": {}}
                    },
                    {
                        "type": "namespace",
                        "name": "mcp__vulnerability_report",
                        "description": "reporting tools",
                        "tools": [{
                            "type": "function",
                            "name": "vulnerability_report",
                            "description": "write the confirmed report",
                            "parameters": {
                                "type": "object",
                                "properties": {"report_path": {"type": "string"}},
                                "required": ["report_path"]
                            },
                            "strict": true
                        }]
                    }
                ]
            }
        });
        let aliases = NamespaceToolAliases::from_report_context(&report_context);
        let chat_name = aliases
            .chat_name("mcp__vulnerability_report", "vulnerability_report")
            .expect("namespace child should have a Chat alias")
            .to_string();
        assert_ne!(chat_name, "vulnerability_report");

        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();
        output.extend(
            matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_namespace_stream_1",
                        "model": "qwen",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_namespace_stream_1",
                                    "type": "function",
                                    "function": {
                                        "name": chat_name,
                                        "arguments": "{\"report_path\":"
                                    }
                                }]
                            },
                            "finish_reason": Value::Null
                        }]
                    })),
                )
                .expect("tool start should convert"),
        );
        output.extend(
            matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_namespace_stream_1",
                        "model": "qwen",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "function": {"arguments": "\"reports/sql-001.md\"}"}
                                }]
                            },
                            "finish_reason": Value::Null
                        }]
                    })),
                )
                .expect("tool arguments should convert"),
        );
        output.extend(
            matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_namespace_stream_1",
                        "model": "qwen",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {
                            "prompt_tokens": 10,
                            "completion_tokens": 4,
                            "total_tokens": 14
                        }
                    })),
                )
                .expect("tool finish should convert"),
        );

        let events = json_data_events(&output);
        let added = events
            .iter()
            .find(|event| event["type"] == "response.output_item.added")
            .expect("function-call item should start");
        assert_eq!(added["item"]["name"], "vulnerability_report");
        assert_eq!(added["item"]["namespace"], "mcp__vulnerability_report");
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .expect("function-call item should complete");
        assert_eq!(done["item"]["name"], "vulnerability_report");
        assert_eq!(done["item"]["namespace"], "mcp__vulnerability_report");
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .expect("response should complete");
        let function_call = completed["response"]["output"]
            .as_array()
            .expect("response output")
            .iter()
            .find(|item| item["type"] == "function_call")
            .expect("completed function call");
        assert_eq!(function_call["name"], "vulnerability_report");
        assert_eq!(function_call["namespace"], "mcp__vulnerability_report");

        let persisted = matrix
            .take_response_history_record()
            .expect("completed stream should expose response history");
        assert!(persisted.payload.contains("mcp__vulnerability_report"));
    }

    #[test]
    fn transforms_provider_errors_to_openai_chat_error_bodies() {
        let cases = [
            (
                "openai:chat",
                data_line(json!({
                    "error": {
                        "message": "bad request",
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                    }
                })),
                "\"message\":\"bad request\"",
                "\"type\":\"invalid_request_error\"",
                "\"code\":\"invalid_request\"",
            ),
            (
                "claude:messages",
                data_line(json!({
                    "type": "error",
                    "error": {
                        "message": "slow down",
                        "type": "rate_limit_error",
                        "code": "rate_limit",
                    }
                })),
                "\"message\":\"slow down\"",
                "\"type\":\"rate_limit_error\"",
                "\"code\":\"rate_limit\"",
            ),
            (
                "gemini:generate_content",
                data_line(json!({
                    "error": {
                        "code": 429,
                        "message": "quota exceeded",
                        "status": "RESOURCE_EXHAUSTED",
                    }
                })),
                "\"message\":\"quota exceeded\"",
                "\"type\":\"rate_limit_error\"",
                "\"code\":\"429\"",
            ),
        ];

        for (provider_api_format, line, message, err_type, code) in cases {
            let report_context = report_context(provider_api_format, "openai:chat");
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(&report_context, line)
                .expect("error should convert");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.starts_with("data: {\"error\":"));
            assert!(!sse.contains("event: "));
            assert!(sse.contains(message));
            assert!(sse.contains(err_type));
            assert!(sse.contains(code));
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn transforms_openai_responses_text_snapshot_deltas_to_openai_chat_without_duplicates() {
        let report_context = report_context("openai:responses", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();

        for line in [
            data_line(json!({
                "type": "response.output_text.delta",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "delta": {
                    "text": "Hello",
                }
            })),
            data_line(json!({
                "type": "response.output_text.delta",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "delta": {
                    "text": "Hello world",
                }
            })),
            data_line(json!({
                "type": "response.output_text.done",
                "response_id": "resp_snapshot_delta",
                "output_index": 0,
                "content_index": 0,
                "text": "Hello world",
            })),
            data_line(json!({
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
            })),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, line)
                    .expect("responses stream line should convert"),
            );
        }

        let sse = String::from_utf8(output).expect("sse should be utf8");
        let content = sse
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
            .filter_map(|value| {
                value
                    .pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect::<String>();

        assert_eq!(content, "Hello world");
        assert!(!sse.contains("HelloHello"));
    }

    /// 验证以 Chat 为上游的 Responses 工具调用元数据会转成客户端可识别的 tool_calls。
    #[test]
    fn transforms_chat_backed_function_call_metadata_to_chat_tool_calls() {
        let report_context = report_context("openai:responses", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();

        for line in [
            data_line(json!({
                "type": "response.output_item.added",
                "response_id": "resp_chat_metadata_123",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "fc_chat_metadata_123",
                    "call_id": "call_chat_metadata_123",
                    "status": "completed",
                    "arguments": "{\"query\":\"aether\"}",
                    "name": "lookup",
                    "metadata": {"source": "chat"},
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": "turn_123"
                    }
                }
            })),
            data_line(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_chat_metadata_123",
                    "object": "response",
                    "model": "gpt-5",
                    "status": "completed",
                    "output": [],
                },
            })),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, line)
                    .expect("chat-backed function call should convert"),
            );
        }

        let sse = String::from_utf8(output).expect("sse should be utf8");
        assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        assert!(!sse.contains("Unsupported provider stream event"), "{sse}");
        assert!(sse.contains("\"id\":\"call_chat_metadata_123\""), "{sse}");
        assert!(sse.contains("\"name\":\"lookup\""), "{sse}");
        assert!(sse.contains("\\\"query\\\":\\\"aether\\\""), "{sse}");
        assert!(!sse.contains("internal_chat_message_metadata_passthrough"));
        assert!(!sse.contains("\"metadata\""));
    }

    /// 验证 Responses `keepalive` 与 `ping` 在转换为 Chat 时均作为无语义事件忽略。
    #[test]
    fn ignores_openai_responses_keepalive_events_for_chat_clients() {
        let report_context = report_context("openai:responses", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();

        let keepalive = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "type": "keepalive",
                    "sequence_number": 1,
                })),
            )
            .expect("keepalive should be ignored");
        assert!(keepalive.is_empty());

        let ping = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "type": "ping",
                    "cost": "0",
                })),
            )
            .expect("provider ping should be ignored");
        assert!(ping.is_empty());

        for line in [
            data_line(json!({
                "type": "response.output_text.delta",
                "response_id": "resp_keepalive_123",
                "output_index": 0,
                "content_index": 0,
                "delta": "pong",
            })),
            data_line(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_keepalive_123",
                    "object": "response",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [],
                },
            })),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, line)
                    .expect("keepalive and text should convert"),
            );
        }

        let sse = String::from_utf8(output).expect("sse should be utf8");
        assert!(!sse.contains("Unsupported provider stream event"), "{sse}");
        assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        assert!(sse.contains("pong"), "{sse}");
        assert!(sse.contains("chat.completion.chunk"), "{sse}");
    }

    #[test]
    fn ignores_openai_responses_keepalive_events_for_responses_clients() {
        let mut report_context = report_context("openai:chat", "openai:responses");
        report_context["provider_stream_event_api_format"] = json!("openai:responses");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();

        let keepalive = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "type": "keepalive",
                    "sequence_number": 1,
                })),
            )
            .expect("keepalive should be ignored");
        assert!(keepalive.is_empty());

        for line in [
            data_line(json!({
                "type": "response.output_text.delta",
                "response_id": "resp_keepalive_456",
                "output_index": 0,
                "content_index": 0,
                "delta": "pong",
            })),
            data_line(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_keepalive_456",
                    "object": "response",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [],
                },
            })),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, line)
                    .expect("keepalive and text should convert"),
            );
        }

        let sse = String::from_utf8(output).expect("sse should be utf8");
        assert!(!sse.contains("Unsupported provider stream event"), "{sse}");
        assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        assert!(sse.contains("pong"), "{sse}");
        assert!(sse.contains("event: response.output_text.delta"), "{sse}");
    }

    #[test]
    fn transforms_provider_errors_to_claude_error_events() {
        let cases = [
            (
                "openai:chat",
                data_line(json!({
                    "error": {
                        "message": "bad request",
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                    }
                })),
                "\"message\":\"bad request\"",
                "\"type\":\"invalid_request_error\"",
                "\"code\":\"invalid_request\"",
            ),
            (
                "claude:messages",
                data_line(json!({
                    "type": "error",
                    "error": {
                        "message": "slow down",
                        "type": "rate_limit_error",
                        "code": "rate_limit",
                    }
                })),
                "\"message\":\"slow down\"",
                "\"type\":\"rate_limit_error\"",
                "\"code\":\"rate_limit\"",
            ),
            (
                "gemini:generate_content",
                data_line(json!({
                    "error": {
                        "code": 429,
                        "message": "quota exceeded",
                        "status": "RESOURCE_EXHAUSTED",
                    }
                })),
                "\"message\":\"quota exceeded\"",
                "\"type\":\"rate_limit_error\"",
                "\"code\":\"429\"",
            ),
        ];

        for (provider_api_format, line, message, err_type, code) in cases {
            let report_context = report_context(provider_api_format, "claude:messages");
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(&report_context, line)
                .expect("error should convert");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.starts_with("event: error\n"));
            assert!(sse.contains("data: {"));
            assert!(sse.contains("\"type\":\"error\""));
            assert!(sse.contains("\"error\":{"));
            assert!(sse.contains(message));
            assert!(sse.contains(err_type));
            assert!(sse.contains(code));
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn transforms_provider_errors_to_gemini_error_bodies() {
        let cases = [
            (
                "openai:chat",
                data_line(json!({
                    "error": {
                        "message": "bad request",
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                    }
                })),
                "\"message\":\"bad request\"",
                "\"code\":400",
                "\"status\":\"INVALID_ARGUMENT\"",
            ),
            (
                "claude:messages",
                data_line(json!({
                    "type": "error",
                    "error": {
                        "message": "slow down",
                        "type": "rate_limit_error",
                        "code": "rate_limit",
                    }
                })),
                "\"message\":\"slow down\"",
                "\"code\":429",
                "\"status\":\"RESOURCE_EXHAUSTED\"",
            ),
            (
                "gemini:generate_content",
                data_line(json!({
                    "error": {
                        "code": 429,
                        "message": "quota exceeded",
                        "status": "RESOURCE_EXHAUSTED",
                    }
                })),
                "\"message\":\"quota exceeded\"",
                "\"code\":429",
                "\"status\":\"RESOURCE_EXHAUSTED\"",
            ),
        ];

        for (provider_api_format, line, message, code, status) in cases {
            let report_context = report_context(provider_api_format, "gemini:generate_content");
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(&report_context, line)
                .expect("error should convert");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.starts_with("data: {\"error\":"));
            assert!(!sse.contains("event: "));
            assert!(sse.contains(message));
            assert!(sse.contains(code));
            assert!(sse.contains(status));
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn transforms_provider_errors_to_openai_responses_failed_events() {
        let cases = [
            (
                "openai:chat",
                data_line(json!({
                    "error": {
                        "message": "bad request",
                        "type": "invalid_request_error",
                        "code": "invalid_request",
                    }
                })),
                "\"message\":\"bad request\"",
                "\"type\":\"invalid_request_error\"",
                "\"code\":\"invalid_request\"",
            ),
            (
                "claude:messages",
                data_line(json!({
                    "type": "error",
                    "error": {
                        "message": "slow down",
                        "type": "rate_limit_error",
                        "code": "rate_limit",
                    }
                })),
                "\"message\":\"slow down\"",
                "\"type\":\"rate_limit_error\"",
                "\"code\":\"rate_limit\"",
            ),
            (
                "gemini:generate_content",
                data_line(json!({
                    "error": {
                        "code": 429,
                        "message": "quota exceeded",
                        "status": "RESOURCE_EXHAUSTED",
                    }
                })),
                "\"message\":\"quota exceeded\"",
                "\"type\":\"rate_limit_error\"",
                "\"code\":\"429\"",
            ),
        ];

        for (provider_api_format, line, message, err_type, code) in cases {
            let report_context = report_context(provider_api_format, "openai:responses");
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(&report_context, line)
                .expect("error should convert");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.starts_with("event: response.failed\n"));
            assert!(sse.contains("\"sequence_number\":1"));
            assert!(sse.contains(message));
            assert!(sse.contains(err_type));
            assert!(sse.contains(code));
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn transforms_unknown_provider_stream_events_to_visible_client_errors() {
        let cases = [
            (
                "openai:chat",
                "data: {\"error\":",
                "\"code\":\"unsupported_stream_event\"",
            ),
            (
                "openai:responses",
                "event: response.failed\n",
                "\"code\":\"unsupported_stream_event\"",
            ),
            (
                "claude:messages",
                "event: error\n",
                "\"code\":\"unsupported_stream_event\"",
            ),
            (
                "gemini:generate_content",
                "data: {\"error\":",
                "\"status\":\"INTERNAL\"",
            ),
        ];

        for (client_api_format, prefix, marker) in cases {
            let mut report_context = report_context("openai:responses", client_api_format);
            report_context["provider_stream_event_api_format"] = json!("openai:responses");
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.future.delta",
                        "response": {
                            "id": "resp_unknown_123",
                            "model": "gpt-5.4",
                        },
                        "payload": {
                            "kept": true,
                        },
                    })),
                )
                .expect("unknown provider event should fail closed visibly");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.contains(prefix), "{client_api_format}: {sse}");
            assert!(
                sse.contains("Unsupported provider stream event cannot be converted losslessly"),
                "{client_api_format}: {sse}"
            );
            assert!(
                sse.contains("field $.type = \\\"response.future.delta\\\""),
                "{sse}"
            );
            assert!(sse.contains(marker), "{client_api_format}: {sse}");
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
            assert!(matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "type": "response.output_text.delta",
                        "response_id": "resp_unknown_123",
                        "output_index": 0,
                        "content_index": 0,
                        "delta": "after",
                    })),
                )
                .expect("terminated matrix should ignore later lines")
                .is_empty());
        }
    }

    #[test]
    fn responses_compaction_output_is_lossless_within_family_and_rejected_cross_format() {
        let compaction_event = json!({
            "type": "response.output_item.done",
            "item": {
                "type": "compaction",
                "encrypted_content": "ENCRYPTED_CONTEXT_COMPACTION_SUMMARY"
            }
        });

        let mut responses_matrix = StreamingStandardFormatMatrix::default();
        let responses_context = report_context("openai:responses", "openai:responses");
        let mut responses_output = responses_matrix
            .transform_line(&responses_context, data_line(compaction_event.clone()))
            .expect("same-family compaction output should convert");
        responses_output.extend(
            responses_matrix
                .transform_line(
                    &responses_context,
                    data_line(json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp-compact",
                            "model": "gpt-5.6-sol",
                            "usage": {
                                "input_tokens": 0,
                                "output_tokens": 0,
                                "total_tokens": 0
                            }
                        }
                    })),
                )
                .expect("terminal response should convert"),
        );
        let responses_sse = String::from_utf8(responses_output).expect("valid Responses SSE");
        assert!(responses_sse.contains("event: response.output_item.done\n"));
        assert!(responses_sse.contains("\"type\":\"compaction\""));
        assert!(!responses_sse.contains("\"output_index\""));
        assert!(responses_sse.contains("event: response.completed\n"));

        for client_api_format in ["openai:chat", "claude:messages", "gemini:generate_content"] {
            let mut matrix = StreamingStandardFormatMatrix::default();
            let context = report_context("openai:responses", client_api_format);
            let output = matrix
                .transform_line(&context, data_line(compaction_event.clone()))
                .expect("cross-format rejection should be encoded for the client");
            let sse = String::from_utf8(output).expect("valid error SSE");
            assert!(
                sse.contains("Unsupported provider stream event cannot be converted losslessly")
                    && sse.contains("compaction"),
                "{client_api_format}: {sse}"
            );
            if client_api_format == "gemini:generate_content" {
                assert!(sse.contains("\"status\":\"INTERNAL\""), "{sse}");
            } else {
                assert!(sse.contains("unsupported_stream_event"), "{sse}");
            }
        }
    }

    #[test]
    fn transforms_openai_responses_known_sidecar_events_without_unsupported_errors() {
        let report_context = report_context("openai:responses", "claude:messages");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();

        for line in [
            data_line(json!({
                "type": "response.created",
                "response": {
                    "id": "resp_sidecar_123",
                    "model": "gpt-5.4",
                    "status": "in_progress",
                    "output": [],
                },
            })),
            data_line(json!({
                "type": "response.output_item.added",
                "response_id": "resp_sidecar_123",
                "output_index": 0,
                "item": {
                    "type": "web_search_call",
                    "id": "ws_123",
                    "status": "in_progress",
                    "action": {"type": "search", "query": "aether format conversion"},
                },
            })),
            data_line(json!({
                "type": "response.web_search_call.searching",
                "item_id": "ws_123",
                "output_index": 0,
            })),
            data_line(json!({
                "type": "response.metadata",
                "response_id": "resp_sidecar_123",
                "sequence_number": 4,
                "metadata": {
                    "candidate_id": "provider-a",
                },
            })),
            data_line(json!({
                "type": "response.output_text.annotation.added",
                "response_id": "resp_sidecar_123",
                "output_index": 1,
                "content_index": 0,
                "annotation_index": 0,
                "annotation": {"type": "url_citation", "url": "https://example.invalid"},
            })),
            data_line(json!({
                "type": "response.output_text.delta",
                "response_id": "resp_sidecar_123",
                "output_index": 1,
                "content_index": 0,
                "delta": "sidecar ok",
            })),
            data_line(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_sidecar_123",
                    "object": "response",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [],
                    "usage": {
                        "input_tokens": 1,
                        "output_tokens": 2,
                        "total_tokens": 3,
                    },
                },
            })),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, line)
                    .expect("known responses sidecar event should convert or be ignored"),
            );
        }

        let sse = String::from_utf8(output).expect("sse should be utf8");
        assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        assert!(!sse.contains("Unsupported provider stream event"), "{sse}");
        assert!(sse.contains("sidecar ok"), "{sse}");
        assert!(sse.contains("event: message_stop"), "{sse}");
    }

    #[test]
    fn transforms_openai_responses_incomplete_max_tokens_as_normal_finish() {
        let report_context = report_context("openai:responses", "claude:messages");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "type": "response.incomplete",
                    "response": {
                        "id": "resp_incomplete_123",
                        "object": "response",
                        "model": "gpt-5.4",
                        "status": "incomplete",
                        "incomplete_details": {
                            "reason": "max_output_tokens",
                        },
                        "output": [{
                            "type": "message",
                            "id": "msg_incomplete_123",
                            "role": "assistant",
                            "status": "incomplete",
                            "content": [{
                                "type": "output_text",
                                "text": "partial answer",
                            }],
                        }],
                        "usage": {
                            "input_tokens": 10,
                            "output_tokens": 20,
                            "total_tokens": 30,
                        },
                    },
                })),
            )
            .expect("incomplete max token response should convert as length finish");

        let sse = String::from_utf8(output).expect("sse should be utf8");
        assert!(!sse.contains("Response incomplete"), "{sse}");
        assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        assert!(sse.contains("partial answer"), "{sse}");
        assert!(sse.contains("\"stop_reason\":\"max_tokens\""), "{sse}");
        assert!(matrix
            .finish(&report_context)
            .expect("finish should be terminated")
            .is_empty());
    }

    #[test]
    fn transforms_openai_responses_local_shell_call_to_claude_tool_use() {
        let report_context = report_context("openai:responses", "claude:messages");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();

        for line in [
            data_line(json!({
                "type": "response.output_item.done",
                "response_id": "resp_shell_123",
                "output_index": 0,
                "item": {
                    "type": "local_shell_call",
                    "id": "lsc_123",
                    "call_id": "call_shell_123",
                    "status": "completed",
                    "action": {
                        "type": "exec",
                        "command": ["pwd"],
                        "env": {},
                    },
                },
            })),
            data_line(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_shell_123",
                    "object": "response",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [],
                },
            })),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, line)
                    .expect("local shell call should convert to a generic tool use"),
            );
        }

        let sse = String::from_utf8(output).expect("sse should be utf8");
        assert!(!sse.contains("unsupported_stream_event"), "{sse}");
        assert!(sse.contains("\"type\":\"tool_use\""), "{sse}");
        assert!(sse.contains("\"name\":\"local_shell\""), "{sse}");
        assert!(sse.contains("\\\"command\\\":[\\\"pwd\\\"]"), "{sse}");
        assert!(sse.contains("\"stop_reason\":\"tool_use\""), "{sse}");
    }

    #[test]
    fn terminal_observer_treats_claude_error_finish_reason_as_upstream_failure() {
        for upstream_message in [None, Some("Provider temporarily overloaded")] {
            let context = report_context("claude:messages", "claude:messages");
            let mut observer = StreamingStandardTerminalObserver::default();
            observer
                .push_line(
                    &context,
                    data_line(json!({
                        "type": "message_start",
                        "message": {
                            "id": "msg_error_finish",
                            "model": "claude-sonnet-4-5",
                            "usage": {
                                "input_tokens": 22,
                                "cache_read_input_tokens": 7,
                                "cache_creation_input_tokens": 3,
                                "cache_creation": { "ephemeral_5m_input_tokens": 3 }
                            }
                        }
                    })),
                )
                .expect("message start should be observed");
            if let Some(message) = upstream_message {
                observer
                    .push_line(
                        &context,
                        data_line(json!({
                            "type": "error",
                            "error": { "type": "overloaded_error", "message": message }
                        })),
                    )
                    .expect("upstream error should be observed");
            }
            observer
                .push_line(
                    &context,
                    data_line(json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "error" },
                        "usage": { "output_tokens": 5 }
                    })),
                )
                .expect("error finish reason should be observed");
            let summary = observer
                .finish(&context)
                .expect("terminal observation should finish")
                .expect("failed stream should have a summary");

            assert!(summary.observed_finish);
            assert_eq!(summary.finish_reason.as_deref(), Some("error"));
            assert_eq!(
                summary.parser_error.as_deref(),
                Some(upstream_message.unwrap_or("Upstream stream ended with finish reason: error"))
            );
            let usage = summary
                .standardized_usage
                .expect("usage should be retained");
            assert_eq!(usage.input_tokens, 22);
            assert_eq!(usage.output_tokens, 5);
            assert_eq!(usage.cache_read_tokens, 7);
            assert_eq!(usage.cache_creation_tokens, 3);
            assert_eq!(usage.cache_creation_ephemeral_5m_tokens, 3);
        }
    }

    #[test]
    fn transforms_claude_error_finish_reason_to_terminal_errors() {
        let cases = [
            (
                "openai:chat",
                "data: {\"error\":",
                "\"code\":\"stream_terminal_error\"",
            ),
            (
                "openai:responses",
                "event: response.failed\n",
                "\"code\":\"stream_terminal_error\"",
            ),
            (
                "claude:messages",
                "event: error\n",
                "\"code\":\"stream_terminal_error\"",
            ),
            (
                "gemini:generate_content",
                "data: {\"error\":",
                "\"status\":\"INTERNAL\"",
            ),
        ];
        for (client_api_format, prefix, marker) in cases {
            let context = report_context("claude:messages", client_api_format);
            let mut matrix = StreamingStandardFormatMatrix::default();
            let mut output = matrix
                .transform_line(
                    &context,
                    data_line(json!({
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": { "type": "text_delta", "text": "Partial answer" }
                    })),
                )
                .expect("partial response should be emitted");
            output.extend(
                matrix
                    .transform_line(
                        &context,
                        data_line(json!({
                            "type": "message_delta",
                            "delta": { "stop_reason": "error" },
                            "usage": { "output_tokens": 5 }
                        })),
                    )
                    .expect("error finish reason should emit a terminal error"),
            );
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.contains("Partial answer"), "{client_api_format}: {sse}");
            assert!(sse.contains(prefix), "{client_api_format}: {sse}");
            assert!(sse.contains(marker), "{client_api_format}: {sse}");
            assert!(
                sse.contains("Upstream stream ended with finish reason: error"),
                "{client_api_format}: {sse}"
            );
            assert!(
                !sse.contains("unsupported_finish_reason"),
                "{client_api_format}: {sse}"
            );
            assert!(
                !sse.contains("response.completed"),
                "{client_api_format}: {sse}"
            );
            assert!(
                !sse.contains("\"stop_reason\":\"end_turn\""),
                "{client_api_format}: {sse}"
            );
            assert!(
                !sse.contains("\"finish_reason\":\"stop\""),
                "{client_api_format}: {sse}"
            );
            assert!(matrix
                .transform_line(
                    &context,
                    data_line(json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "end_turn" }
                    }))
                )
                .expect("events after the error should be ignored")
                .is_empty());
            assert!(matrix
                .finish(&context)
                .expect("failed matrix should stay terminated")
                .is_empty());
        }
    }

    #[test]
    fn transforms_unknown_stream_finish_reasons_to_visible_client_errors() {
        let cases = [
            (
                "openai:chat",
                "data: {\"error\":",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "openai:responses",
                "event: response.failed\n",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "claude:messages",
                "event: error\n",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "gemini:generate_content",
                "data: {\"error\":",
                "\"status\":\"INTERNAL\"",
            ),
        ];

        for (client_api_format, prefix, marker) in cases {
            let report_context = report_context("openai:chat", client_api_format);
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "id": "chatcmpl_unknown_finish",
                        "object": "chat.completion.chunk",
                        "model": "gpt-5.4",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "future_reason"
                        }],
                        "usage": {
                            "prompt_tokens": 1,
                            "completion_tokens": 2,
                            "total_tokens": 3
                        }
                    })),
                )
                .expect("unknown finish reason should fail closed visibly");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.contains(prefix), "{client_api_format}: {sse}");
            assert!(
                sse.contains("Unsupported provider stream finish reason"),
                "{client_api_format}: {sse}"
            );
            assert!(
                sse.contains("field $.finish_reason = \\\"future_reason\\\""),
                "{client_api_format}: {sse}"
            );
            assert!(sse.contains("future_reason"), "{client_api_format}: {sse}");
            assert!(sse.contains(marker), "{client_api_format}: {sse}");
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn transforms_unmappable_gemini_stream_finish_reasons_to_visible_client_errors() {
        let cases = [
            (
                "openai:chat",
                "data: {\"error\":",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "openai:responses",
                "event: response.failed\n",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "claude:messages",
                "event: error\n",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "gemini:generate_content",
                "data: {\"error\":",
                "\"status\":\"INTERNAL\"",
            ),
        ];

        for (client_api_format, prefix, marker) in cases {
            let report_context = report_context("gemini:generate_content", client_api_format);
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "responseId": "gemini_unmappable_finish",
                        "modelVersion": "gemini-2.5-pro",
                        "candidates": [{
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [{"text": "partial"}]
                            },
                            "finishReason": "OTHER"
                        }],
                        "usageMetadata": {
                            "promptTokenCount": 1,
                            "candidatesTokenCount": 2,
                            "totalTokenCount": 3
                        }
                    })),
                )
                .expect("unmappable Gemini finish reason should fail closed visibly");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.contains(prefix), "{client_api_format}: {sse}");
            assert!(
                sse.contains("Unsupported provider stream finish reason"),
                "{client_api_format}: {sse}"
            );
            assert!(
                sse.contains("field $.finish_reason = \\\"OTHER\\\""),
                "{client_api_format}: {sse}"
            );
            assert!(sse.contains("OTHER"), "{client_api_format}: {sse}");
            assert!(sse.contains(marker), "{client_api_format}: {sse}");
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn transforms_unknown_claude_stream_stop_reasons_to_visible_client_errors() {
        let cases = [
            (
                "openai:chat",
                "data: {\"error\":",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "openai:responses",
                "event: response.failed\n",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "claude:messages",
                "event: error\n",
                "\"code\":\"unsupported_finish_reason\"",
            ),
            (
                "gemini:generate_content",
                "data: {\"error\":",
                "\"status\":\"INTERNAL\"",
            ),
        ];

        for (client_api_format, prefix, marker) in cases {
            let report_context = report_context("claude:messages", client_api_format);
            let mut matrix = StreamingStandardFormatMatrix::default();
            let output = matrix
                .transform_line(
                    &report_context,
                    data_line(json!({
                        "type": "message_delta",
                        "delta": {
                            "stop_reason": "future_reason"
                        },
                        "usage": {
                            "input_tokens": 1,
                            "output_tokens": 2
                        }
                    })),
                )
                .expect("unknown Claude stop reason should fail closed visibly");
            let sse = String::from_utf8(output).expect("sse should be utf8");

            assert!(sse.contains(prefix), "{client_api_format}: {sse}");
            assert!(
                sse.contains("Unsupported provider stream finish reason"),
                "{client_api_format}: {sse}"
            );
            assert!(sse.contains("future_reason"), "{client_api_format}: {sse}");
            assert!(sse.contains(marker), "{client_api_format}: {sse}");
            assert!(matrix
                .finish(&report_context)
                .expect("finish should succeed")
                .is_empty());
        }
    }

    #[test]
    fn openai_responses_client_emits_incomplete_for_length_finish_reason() {
        let report_context = report_context("openai:chat", "openai:responses");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "id": "chatcmpl_length_finish",
                    "object": "chat.completion.chunk",
                    "model": "gpt-5.4",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "length"
                    }],
                    "usage": {
                        "prompt_tokens": 1,
                        "completion_tokens": 2,
                        "total_tokens": 3
                    }
                })),
            )
            .expect("length finish reason should map to response.incomplete");
        let sse = String::from_utf8(output).expect("sse should be utf8");

        assert!(sse.contains("event: response.incomplete\n"));
        assert!(sse.contains("\"status\":\"incomplete\""));
        assert!(sse.contains("\"incomplete_details\":{\"reason\":\"max_output_tokens\"}"));
        assert!(!sse.contains("event: response.completed\n"));
    }

    #[test]
    fn rewrites_gemini_inline_image_streams_to_claude_image_blocks() {
        let report_context = report_context("gemini:generate_content", "claude:messages");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "responseId": "resp_media_123",
                    "modelVersion": "gemini-2.5-pro",
                    "candidates": [{
                        "index": 0,
                        "content": {
                            "parts": [
                                { "inlineData": { "mimeType": "image/png", "data": "iVBORw0KGgo=" } }
                            ]
                        }
                    }]
                })),
            )
            .expect("image chunk should rewrite");
        let sse = String::from_utf8(output).expect("sse should be utf8");

        assert!(sse.contains("event: message_start"));
        assert!(sse.contains("\"type\":\"image\""));
        assert!(sse.contains("\"media_type\":\"image/png\""));
        assert!(sse.contains("\"data\":\"iVBORw0KGgo=\""));
    }

    #[test]
    fn rewrites_claude_image_blocks_to_gemini_inline_image_streams() {
        let report_context = report_context("claude:messages", "gemini:generate_content");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "iVBORw0KGgo="
                        }
                    }
                })),
            )
            .expect("image chunk should rewrite");
        let sse = String::from_utf8(output).expect("sse should be utf8");

        assert!(
            sse.contains("\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"iVBORw0KGgo=\"}")
        );
    }

    #[test]
    fn claude_tool_arguments_are_valid_json_in_chat_stream() {
        let context = report_context("claude:messages", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut arguments = [String::new(), String::new(), String::new()];
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"ping","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"lookup","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"1}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"c","name":"lookup","input":{"x":2}}}),
            json!({"type":"content_block_stop","index":2}),
        ] {
            let bytes = matrix.transform_line(&context, data_line(event)).unwrap();
            for chunk in json_data_events(&bytes) {
                if let Some(calls) = chunk["choices"][0]["delta"]["tool_calls"].as_array() {
                    for call in calls {
                        let index = call["index"].as_u64().unwrap() as usize;
                        arguments[index].push_str(call["function"]["arguments"].as_str().unwrap());
                    }
                }
            }
        }
        assert_eq!(arguments, ["{}", r#"{"x":1}"#, r#"{"x":2}"#]);
    }

    #[test]
    fn terminal_observer_preserves_claude_cache_usage() {
        let report_context = report_context("claude:messages", "openai:chat");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_cache_123",
                        "model": "claude-sonnet-4-5"
                    }
                })),
            )
            .expect("message_start should parse");
        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "message_delta",
                    "delta": {
                        "stop_reason": "end_turn"
                    },
                    "usage": {
                        "input_tokens": 6,
                        "output_tokens": 20,
                        "cache_creation_input_tokens": 42262,
                        "cache_read_input_tokens": 0
                    }
                })),
            )
            .expect("message_delta should parse");

        let summary = observer
            .latest_summary()
            .cloned()
            .expect("summary should exist");
        let usage = summary
            .standardized_usage
            .expect("standardized usage should exist");

        assert_eq!(usage.input_tokens, 6);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_creation_tokens, 42_262);
        assert_eq!(usage.cache_read_tokens, 0);
    }

    #[test]
    fn terminal_observer_uses_explicit_provider_stream_event_api_format() {
        let mut report_context = report_context("openai:chat", "openai:responses");
        report_context["provider_stream_event_api_format"] = json!("openai:responses");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_codex_123",
                        "object": "response",
                        "model": "gpt-5.5",
                        "status": "completed",
                        "error": null,
                        "incomplete_details": null,
                        "output": [],
                        "usage": {
                            "input_tokens": 26,
                            "input_tokens_details": {
                                "cached_tokens": 0,
                            },
                            "output_tokens": 137,
                            "output_tokens_details": {
                                "reasoning_tokens": 10,
                            },
                            "total_tokens": 163,
                        },
                    },
                    "sequence_number": 139,
                })),
            )
            .expect("response.completed should parse");

        let summary = observer
            .latest_summary()
            .cloned()
            .expect("summary should exist");
        assert!(summary.observed_finish);
        assert_eq!(summary.parser_error, None);
        let usage = summary
            .standardized_usage
            .expect("standardized usage should exist");

        assert_eq!(usage.input_tokens, 26);
        assert_eq!(usage.output_tokens, 137);
        assert_eq!(usage.reasoning_tokens, 10);
        assert_eq!(usage.cache_read_tokens, 0);
    }

    #[test]
    fn terminal_observer_uses_event_type_when_data_omits_type() {
        let report_context = report_context("openai:responses", "openai:chat");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(&report_context, event_only_line("response.completed"))
            .expect("event should parse");
        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "response": {
                        "id": "resp_terminal_event_only_123",
                        "model": "gpt-5.4",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 2,
                            "output_tokens": 3,
                            "total_tokens": 5,
                        },
                    },
                })),
            )
            .expect("response.completed should parse");

        let summary = observer.latest_summary().expect("summary should exist");
        assert!(summary.observed_finish);
        assert_eq!(
            summary.response_id.as_deref(),
            Some("resp_terminal_event_only_123")
        );
        assert_eq!(
            summary
                .standardized_usage
                .as_ref()
                .map(|usage| usage.input_tokens),
            Some(2)
        );
    }

    #[test]
    fn terminal_observer_does_not_infer_provider_stream_event_api_format() {
        let report_context = report_context("openai:chat", "openai:responses");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "usage": {
                            "input_tokens": 26,
                            "output_tokens": 137,
                            "total_tokens": 163,
                        },
                    },
                })),
            )
            .expect("line should be ignored by explicitly selected chat parser");

        assert!(
            observer.latest_summary().is_none(),
            "provider stream parser selection must come from report context, not event sniffing"
        );
    }

    #[test]
    fn terminal_observer_counts_unknown_provider_stream_events() {
        let mut report_context = report_context("openai:chat", "openai:responses");
        report_context["provider_stream_event_api_format"] = json!("openai:responses");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.future.delta",
                    "response": {
                        "id": "resp_unknown_123",
                        "model": "gpt-5.4",
                    },
                    "payload": {
                        "kept": true,
                    },
                })),
            )
            .expect("unknown stream event should be observed");

        let summary = observer
            .latest_summary()
            .cloned()
            .expect("summary should exist");
        assert_eq!(summary.response_id.as_deref(), Some("resp_unknown_123"));
        assert_eq!(summary.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(summary.unknown_event_count, 1);
        assert!(!summary.observed_finish);
    }

    #[test]
    fn terminal_observer_marks_openai_responses_failed_event_as_terminal_error() {
        let mut report_context = report_context("openai:chat", "openai:responses");
        report_context["provider_stream_event_api_format"] = json!("openai:responses");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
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
            .expect("failed event should be observed");

        let summary = observer
            .latest_summary()
            .cloned()
            .expect("summary should exist");
        assert!(summary.observed_finish);
        assert_eq!(summary.finish_reason.as_deref(), Some("error"));
        assert_eq!(summary.parser_error.as_deref(), Some("policy failure"));
        assert_eq!(summary.unknown_event_count, 1);
    }

    #[test]
    fn terminal_observer_marks_openai_responses_incomplete_as_length_finish() {
        let mut report_context = report_context("openai:chat", "openai:responses");
        report_context["provider_stream_event_api_format"] = json!("openai:responses");
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.incomplete",
                    "response": {
                        "id": "resp_incomplete_123",
                        "model": "gpt-5.4",
                        "status": "incomplete",
                        "incomplete_details": {
                            "reason": "max_output_tokens",
                        },
                        "output": [],
                        "usage": {
                            "input_tokens": 10,
                            "output_tokens": 20,
                            "total_tokens": 30,
                        },
                    },
                })),
            )
            .expect("incomplete event should be observed as terminal finish");

        let summary = observer
            .latest_summary()
            .cloned()
            .expect("summary should exist");
        assert!(summary.observed_finish);
        assert_eq!(summary.finish_reason.as_deref(), Some("length"));
        assert_eq!(summary.parser_error, None);
        assert_eq!(summary.unknown_event_count, 0);
    }

    #[test]
    fn terminal_observer_preserves_actual_service_tier_without_response_capture() {
        let chat_context = report_context("openai:chat", "openai:chat");
        let mut chat_observer = StreamingStandardTerminalObserver::default();
        chat_observer
            .push_line(
                &chat_context,
                data_line(json!({
                    "id": "chatcmpl_tier_1",
                    "object": "chat.completion.chunk",
                    "model": "gpt-5.6",
                    "service_tier": "Default",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12},
                })),
            )
            .expect("Chat terminal tier should be observed");
        assert_eq!(
            chat_observer
                .latest_summary()
                .and_then(|summary| summary.provider_actual_service_tier.as_deref()),
            Some("default")
        );
        assert_eq!(
            chat_observer
                .latest_summary()
                .and_then(|summary| summary.provider_response_model.as_deref()),
            Some("gpt-5.6")
        );
        let chat_summary = chat_observer
            .latest_summary()
            .expect("Chat summary should exist");
        assert!(chat_summary.observed_finish);
        assert_eq!(
            chat_summary
                .standardized_usage
                .as_ref()
                .map(|usage| (usage.input_tokens, usage.output_tokens)),
            Some((10, 2))
        );

        let responses_context = report_context("openai:responses", "openai:responses");
        let mut responses_observer = StreamingStandardTerminalObserver::default();
        responses_observer
            .push_line(
                &responses_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_tier_1",
                        "model": "gpt-5.6",
                        "status": "completed",
                        "service_tier": "Flex",
                        "output": [],
                        "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12},
                    },
                    "sequence_number": 1,
                })),
            )
            .expect("Responses terminal tier should be observed");
        assert_eq!(
            responses_observer
                .latest_summary()
                .and_then(|summary| summary.provider_actual_service_tier.as_deref()),
            Some("flex")
        );
        let responses_summary = responses_observer
            .latest_summary()
            .expect("Responses summary should exist");
        assert!(responses_summary.observed_finish);
        assert_eq!(
            responses_summary.provider_response_model.as_deref(),
            Some("gpt-5.6")
        );
        assert_eq!(
            responses_summary
                .standardized_usage
                .as_ref()
                .map(|usage| (usage.input_tokens, usage.output_tokens)),
            Some((10, 2))
        );

        let claude_context = report_context("claude:messages", "claude:messages");
        let mut claude_observer = StreamingStandardTerminalObserver::default();
        claude_observer
            .push_line(
                &claude_context,
                data_line(json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_model_1",
                        "model": "claude-sonnet-4-6-20250514",
                        "usage": {"input_tokens": 5}
                    }
                })),
            )
            .expect("Claude message_start should be observed");
        assert_eq!(
            claude_observer
                .latest_summary()
                .and_then(|summary| summary.provider_response_model.as_deref()),
            Some("claude-sonnet-4-6-20250514")
        );

        let gemini_context = report_context("gemini:generate_content", "gemini:generate_content");
        let mut gemini_observer = StreamingStandardTerminalObserver::default();
        gemini_observer
            .push_line(
                &gemini_context,
                data_line(json!({
                    "response": {
                        "modelVersion": "gemini-2.5-pro-001",
                        "candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]
                    }
                })),
            )
            .expect("Gemini modelVersion should be observed");
        assert_eq!(
            gemini_observer
                .latest_summary()
                .and_then(|summary| summary.provider_response_model.as_deref()),
            Some("gemini-2.5-pro-001")
        );

        // When upstream omits model, provider_response_model stays None instead of echoing mapped_model.
        let mut omitted_model_observer = StreamingStandardTerminalObserver::default();
        omitted_model_observer
            .push_line(
                &chat_context,
                data_line(json!({
                    "id": "chatcmpl_no_model",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "stop"}]
                })),
            )
            .expect("Chat chunk without model should be observed");
        assert_eq!(
            omitted_model_observer
                .latest_summary()
                .and_then(|summary| summary.provider_response_model.as_deref()),
            None
        );
    }

    #[test]
    fn openai_chat_client_chunks_carry_provider_actual_service_tier() {
        let context = report_context("openai:chat", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "id": "chatcmpl_tier_stream",
                    "object": "chat.completion.chunk",
                    "model": "gpt-5.6",
                    "service_tier": "Default",
                    "choices": [{
                        "index": 0,
                        "delta": {"role": "assistant", "content": "done"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
                })),
            )
            .expect("Chat stream should transform");
        let events = json_data_events(&output);

        assert!(!events.is_empty());
        assert!(events
            .iter()
            .all(|event| event.get("service_tier") == Some(&json!("default"))));
    }

    #[test]
    fn responses_actual_service_tier_reaches_transformed_chat_chunks() {
        let context = report_context("openai:responses", "openai:chat");
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_tier_stream",
                        "object": "response",
                        "model": "gpt-5.6",
                        "status": "completed",
                        "service_tier": "Flex",
                        "output": [{
                            "type": "message",
                            "id": "msg_tier_stream",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{
                                "type": "output_text",
                                "text": "done",
                                "annotations": []
                            }]
                        }],
                        "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}
                    }
                })),
            )
            .expect("Responses stream should transform");
        let events = json_data_events(&output);

        assert!(!events.is_empty());
        assert!(events
            .iter()
            .all(|event| event.get("service_tier") == Some(&json!("flex"))));
    }

    #[test]
    fn terminal_observer_tracks_openai_image_stream_usage() {
        let mut report_context = report_context("openai:image", "openai:chat");
        report_context["image_request"] = json!({
            "size": "1024x1024",
            "quality": "medium",
            "output_format": "png",
        });
        let mut observer = StreamingStandardTerminalObserver::default();

        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "id": "ig_123",
                        "type": "image_generation_call",
                        "result": "aGVsbG8=",
                    },
                })),
            )
            .expect("image output item should parse");
        observer
            .push_line(&report_context, b"\n".to_vec())
            .expect("image output event should flush");
        observer
            .push_line(
                &report_context,
                data_line(json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_image_123",
                        "model": "gpt-image-2",
                        "output": [],
                        "tool_usage": {
                            "image_gen": {
                                "input_tokens": 40,
                                "output_tokens": 60,
                                "total_tokens": 100,
                            },
                        },
                    },
                })),
            )
            .expect("image completed should parse");
        observer
            .push_line(&report_context, b"\n".to_vec())
            .expect("image completed event should flush");

        let summary = observer
            .finish(&report_context)
            .expect("image summary should finish")
            .expect("summary should exist");
        let usage = summary
            .standardized_usage
            .expect("standardized usage should exist");

        assert_eq!(summary.response_id.as_deref(), Some("resp_image_123"));
        assert_eq!(summary.model.as_deref(), Some("gpt-image-2"));
        assert_eq!(summary.finish_reason.as_deref(), Some("stop"));
        assert!(summary.observed_finish);
        assert_eq!(usage.input_tokens, 40);
        assert_eq!(usage.output_tokens, 60);
        assert_eq!(usage.request_count, 1);
        assert_eq!(usage.dimensions.get("image_count"), Some(&json!(1)));
        assert_eq!(usage.dimensions.get("total_tokens"), Some(&json!(100)));
        assert_eq!(
            usage.dimensions.get("image_size"),
            Some(&json!("1024x1024"))
        );
        assert_eq!(
            usage.dimensions.get("image_output_format"),
            Some(&json!("png"))
        );
        assert_eq!(
            usage.dimensions.get("image_quality"),
            Some(&json!("medium"))
        );
    }

    fn agent_bridge_report_context() -> Value {
        json!({
            "provider_api_format": "openai:responses",
            "client_api_format": "claude:messages",
            "mapped_model": "gpt-5.3-codex",
            "agent_bridge": {
                "enabled": true,
                "response_handle": "aether-abr1.00000000-0000-4000-8000-000000000001"
            }
        })
    }

    #[test]
    fn agent_bridge_stream_uses_authoritative_function_arguments_once() {
        let report_context = agent_bridge_report_context();
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp_1","model":"gpt-5.3-codex"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","call_id":"call_1","delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","call_id":"call_1","delta":"\"a.rs\"}"}),
            json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"a.rs\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"a.rs\"}"}}),
            json!({"type":"response.completed","response":{"id":"resp_1","model":"gpt-5.3-codex","status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"a.rs\"}"}]}}),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, data_line(event))
                    .unwrap(),
            );
        }
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("aether-abr1.00000000-0000-4000-8000-000000000001"));
        assert_eq!(output.matches("\"type\":\"input_json_delta\"").count(), 1);
        assert_eq!(output.matches("\\\"path\\\":\\\"a.rs\\\"").count(), 1);
        assert!(output.find("redacted_thinking").unwrap() < output.find("tool_use").unwrap());
    }

    #[test]
    fn agent_bridge_stream_preserves_parallel_tool_order() {
        let report_context = agent_bridge_report_context();
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp_parallel","model":"gpt-5.3-codex"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_0","call_id":"call_0","name":"Read","arguments":""}}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":""}}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"b.rs\"}"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_0","call_id":"call_0","name":"Read","arguments":"{\"path\":\"a.rs\"}"}}),
            json!({"type":"response.completed","response":{"id":"resp_parallel","model":"gpt-5.3-codex","status":"completed","output":[
                {"type":"function_call","id":"fc_0","call_id":"call_0","name":"Read","arguments":"{\"path\":\"a.rs\"}"},
                {"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"path\":\"b.rs\"}"}
            ]}}),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, data_line(event))
                    .unwrap(),
            );
        }
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.find("\"id\":\"call_0\"").unwrap() < output.find("\"id\":\"call_1\"").unwrap()
        );
        assert_eq!(output.matches("\"type\":\"input_json_delta\"").count(), 2);
        assert_eq!(output.matches("\\\"path\\\":\\\"a.rs\\\"").count(), 1);
        assert_eq!(output.matches("\\\"path\\\":\\\"b.rs\\\"").count(), 1);
    }

    #[test]
    fn agent_bridge_stream_places_reasoning_signature_before_visible_text() {
        let report_context = agent_bridge_report_context();
        let mut matrix = StreamingStandardFormatMatrix::default();
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.reasoning_summary_text.delta","response_id":"resp_1","delta":"inspect first"}),
            json!({"type":"response.aether_reasoning_fallback","signature":"aether-ars1.sealed"}),
            json!({"type":"response.output_text.delta","response_id":"resp_1","output_index":1,"content_index":0,"delta":"done"}),
            json!({"type":"response.completed","response":{"id":"resp_1","model":"gpt-5.3-codex","status":"completed","output":[]}}),
        ] {
            output.extend(
                matrix
                    .transform_line(&report_context, data_line(event))
                    .unwrap(),
            );
        }
        let output = String::from_utf8(output).unwrap();
        assert!(output.find("signature_delta").unwrap() < output.find("text_delta").unwrap());
        assert!(output.contains("aether-ars1.sealed"));
    }

    #[test]
    fn agent_bridge_stream_rejects_empty_or_invalid_function_arguments() {
        let report_context = agent_bridge_report_context();
        let mut matrix = StreamingStandardFormatMatrix::default();
        let output = matrix
            .transform_line(
                &report_context,
                data_line(json!({
                    "type":"response.output_item.done",
                    "output_index":0,
                    "item":{"type":"function_call","call_id":"call_1","name":"Read","arguments":""}
                })),
            )
            .expect("parse failure must terminate in-band, not as EOF");
        let sse = String::from_utf8(output).unwrap();
        // 行为约束:必须出现错误终态,且不得伪造成功工具完成。
        assert!(sse.contains("event: error\n"), "{sse}");
        assert!(!sse.contains("event: response.completed\n"), "{sse}");
        assert!(
            !sse.contains("response.function_call_arguments.done"),
            "{sse}"
        );
        // 后续帧必须保持惰性,不能再次输出终态。
        assert!(matrix
            .finish(&report_context)
            .expect("finished matrix should stay inert")
            .is_empty());
    }
}

#[cfg(test)]
mod structured_entry_tests {
    use super::StreamingStandardTerminalObserver;
    use aether_contracts::ExecutionStreamTerminalSummary;
    use serde_json::{json, Value};

    fn report_context() -> Value {
        json!({
            "provider_api_format": "openai:responses",
            "client_api_format": "openai:responses",
            "mapped_model": "gpt-5-codex",
        })
    }

    /// 用 SSE 入口观测一组事件。这是 C5 之前 WebSocket 走的路径：把结构化事件
    /// 拼成 `data: {json}` 再交给解析器。
    fn summary_via_push_line(events: &[Value]) -> ExecutionStreamTerminalSummary {
        let context = report_context();
        let mut observer = StreamingStandardTerminalObserver::default();
        for event in events {
            observer
                .push_line(&context, format!("data: {event}\n\n").into_bytes())
                .expect("the SSE entry must accept these events");
        }
        observer
            .finish(&context)
            .expect("the observer must finish")
            .unwrap_or_default()
    }

    /// 用结构化入口观测同一组事件。这是 C5 之后的路径。
    fn summary_via_push_event(events: &[Value]) -> ExecutionStreamTerminalSummary {
        let context = report_context();
        let mut observer = StreamingStandardTerminalObserver::default();
        for event in events {
            observer
                .push_event(&context, event)
                .expect("the structured entry must accept these events");
        }
        observer
            .finish(&context)
            .expect("the observer must finish")
            .unwrap_or_default()
    }

    #[test]
    fn response_model_prefers_terminal_declaration_and_records_conflict() {
        let mut events = vec![
            created(),
            json!({"type":"response.in_progress", "response":{"model":"intermediate"}}),
        ];
        let first = summary_via_push_line(&events);
        assert_eq!(
            first.provider_response_model.as_deref(),
            Some("gpt-5-codex")
        );
        assert!(first.provider_response_model_conflict);
        events.push(json!({"type":"response.completed", "response":{
            "model":"final", "status":"completed", "output":[]
        }}));
        let summary = summary_via_push_event(&events);
        assert_eq!(summary, summary_via_push_line(&events));
        assert_eq!(summary.provider_response_model.as_deref(), Some("final"));
        assert!(summary.provider_response_model_conflict);
        assert!(summary.observed_finish);
    }

    fn assert_entries_agree(label: &str, events: &[Value]) {
        let via_line = summary_via_push_line(events);
        let via_event = summary_via_push_event(events);
        assert_eq!(
            via_line, via_event,
            "the SSE entry and the structured entry must produce identical summaries for {label}"
        );
    }

    fn created() -> Value {
        json!({"type": "response.created", "response": {"id": "resp_diff", "model": "gpt-5-codex"}})
    }

    fn text_delta(piece: &str) -> Value {
        json!({
            "type": "response.output_text.delta",
            "item_id": "msg_diff",
            "output_index": 0,
            "content_index": 0,
            "delta": piece,
        })
    }

    /// 批量事件：WS 一帧可以带多个协议事件，逐个喂入的结果必须和逐行喂入一致。
    #[test]
    fn a_batched_delta_sequence_agrees_across_both_entries() {
        let events = vec![
            created(),
            text_delta("he"),
            text_delta("ll"),
            text_delta("o"),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_diff",
                    "model": "gpt-5-codex",
                    "status": "completed",
                    "usage": {"input_tokens": 11, "output_tokens": 3, "total_tokens": 14},
                },
            }),
        ];
        assert_entries_agree("a batched delta sequence", &events);
        let summary = summary_via_push_event(&events);
        assert!(summary.observed_finish);
        assert_eq!(summary.response_id.as_deref(), Some("resp_diff"));
        let usage = summary
            .standardized_usage
            .as_ref()
            .expect("completed carries usage");
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 3);
    }

    /// 合法 `response.incomplete`：C1 定过的语义（终态、可计费），两条入口必须
    /// 得到同一个摘要，尤其是 finish_reason 与 parser_error 的取值。
    #[test]
    fn a_legitimate_incomplete_agrees_across_both_entries() {
        let events = vec![
            created(),
            text_delta("partial"),
            json!({
                "type": "response.incomplete",
                "response": {
                    "id": "resp_diff",
                    "model": "gpt-5-codex",
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "usage": {"input_tokens": 7, "output_tokens": 5, "total_tokens": 12},
                },
            }),
        ];
        assert_entries_agree("a legitimate incomplete", &events);
        let summary = summary_via_push_event(&events);
        assert!(summary.observed_finish);
        assert!(
            summary.parser_error.is_none(),
            "a legitimate incomplete is not a parser error: {:?}",
            summary.parser_error
        );
    }

    #[test]
    fn a_terminal_error_agrees_across_both_entries() {
        let events = vec![
            created(),
            json!({
                "type": "error",
                "error": {"type": "server_error", "message": "upstream exploded"},
            }),
        ];
        assert_entries_agree("a terminal error", &events);
        let summary = summary_via_push_event(&events);
        assert!(summary.observed_finish);
        assert_eq!(summary.finish_reason.as_deref(), Some("error"));
        assert!(summary.parser_error.is_some());
    }

    #[test]
    fn a_response_failed_event_agrees_across_both_entries() {
        assert_entries_agree(
            "a response.failed event",
            &[
                created(),
                json!({
                    "type": "response.failed",
                    "response": {
                        "id": "resp_diff",
                        "model": "gpt-5-codex",
                        "status": "failed",
                        "error": {"type": "server_error", "message": "generation failed"},
                    },
                }),
            ],
        );
    }

    /// 未知事件只增计数、不改终态判定，两条入口的计数必须一致。
    #[test]
    fn unknown_events_agree_across_both_entries() {
        let events = vec![
            created(),
            json!({"type": "response.some_future_event", "payload": {"anything": true}}),
            json!({"type": "response.another_future_event"}),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_diff",
                    "model": "gpt-5-codex",
                    "status": "completed",
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
                },
            }),
        ];
        assert_entries_agree("unknown events", &events);
        let summary = summary_via_push_event(&events);
        assert!(summary.observed_finish);
        assert!(
            summary.unknown_event_count > 0,
            "unknown events are counted"
        );
    }

    /// 供应商声明的 service tier 通过两条入口都要落到摘要上。
    #[test]
    fn a_service_tier_agrees_across_both_entries() {
        assert_entries_agree(
            "a declared service tier",
            &[
                json!({
                    "type": "response.created",
                    "response": {
                        "id": "resp_diff",
                        "model": "gpt-5-codex",
                        "service_tier": "priority",
                    },
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_diff",
                        "model": "gpt-5-codex",
                        "status": "completed",
                        "service_tier": "priority",
                        "usage": {"input_tokens": 2, "output_tokens": 2, "total_tokens": 4},
                    },
                }),
            ],
        );
    }

    /// HTTP 和 WebSocket 均不能从部分 Responses 内容推断成功结束。
    #[test]
    fn a_missing_terminal_agrees_across_both_entries() {
        let events = vec![created(), text_delta("truncated")];
        assert_entries_agree("a missing terminal", &events);
        let summary = summary_via_push_event(&events);
        assert!(!summary.observed_finish);
        assert!(summary
            .parser_error
            .as_deref()
            .unwrap()
            .contains("Responses terminal event"));
    }

    #[test]
    fn skipped_usage_record_preserves_provider_failures_and_confirmed_end() {
        let context = report_context();
        let truncated_record = format!("data: {}\n\n", "x".repeat(super::OBSERVATION_RECORD_LIMIT));
        let observe = |tail: &[u8], confirmed_end| {
            let mut observer = StreamingStandardTerminalObserver::default();
            observer.push_bytes(&context, truncated_record.as_bytes());
            observer.push_bytes(&context, tail);
            let summary = observer
                .finish_with_confirmed_end(&context, confirmed_end)
                .unwrap()
                .unwrap();
            assert!(summary
                .observation_error
                .as_deref()
                .unwrap()
                .contains("exceeded"));
            summary
        };
        let missing = observe(b"", false);
        assert!(!missing.observed_finish);
        assert!(missing
            .parser_error
            .as_deref()
            .unwrap()
            .contains("Responses terminal event"));
        assert!(observe(b"", true).parser_error.is_none());

        let failure = observe(
            b"event: response.failed\r\ndata: {\"response\":\r\ndata: {\"status\":\"failed\",\"error\":{\"message\":\"generation failed\"}}}",
            true,
        );
        assert!(failure.observed_finish);
        assert!(failure
            .parser_error
            .as_deref()
            .unwrap()
            .contains("generation failed"));
    }

    #[test]
    fn terminal_marker_after_skipped_chat_body_confirms_completion_without_usage() {
        let context = json!({"provider_api_format": "openai:chat"});
        let mut observer = StreamingStandardTerminalObserver::default();
        let wire = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            "x".repeat(super::OBSERVATION_RECORD_LIMIT)
        );
        observer.push_bytes(&context, wire.as_bytes());
        let summary = observer.finish(&context).unwrap().unwrap();
        assert!(summary.observed_finish);
        assert!(summary.parser_error.is_none());
        assert!(summary.standardized_usage.is_none());
        assert!(summary.observation_error.is_some());
    }

    /// `openai:image` 没有结构化入口：必须显式报错，让调用方标记 parser_error，
    /// 而不是静默丢掉事件、把摘要留成「未观察到终态」。
    #[test]
    fn the_image_format_rejects_the_structured_entry() {
        let context = json!({
            "provider_api_format": "openai:image",
            "client_api_format": "openai:image",
            "mapped_model": "gpt-image-1",
        });
        let mut observer = StreamingStandardTerminalObserver::default();
        let error = observer
            .push_event(&context, &json!({"type": "image_generation.completed"}))
            .expect_err("openai:image has no structured entry");
        assert!(
            error.to_string().contains("structured event entry"),
            "the error must name the missing entry: {error}"
        );

        observer.disable_with_error(error.to_string());
        let summary = observer
            .latest_summary()
            .expect("disable_with_error records a summary");
        assert!(summary.parser_error.is_some());
    }
}

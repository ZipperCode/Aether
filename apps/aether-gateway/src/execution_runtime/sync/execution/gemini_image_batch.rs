use aether_ai_formats::formats::shared::image_bridge::is_gemini_inline_image_part;
use serde_json::{json, Map, Value};

use super::{classify_invalid_gemini_provider_success, InvalidGeminiProviderSuccess};

pub(super) struct GeminiImageBatch {
    requested: usize,
    pub(super) candidates: Vec<Value>,
    pub(super) usage: Map<String, Value>,
    bytes: usize,
}

impl GeminiImageBatch {
    pub(super) fn new(requested: usize) -> Self {
        Self {
            requested,
            candidates: Vec::with_capacity(requested),
            usage: Map::new(),
            bytes: 0,
        }
    }

    /// Each successful upstream call owns exactly one output slot. Keep the provider's
    /// candidate (including its revised prompt) and aggregate measured usage once per call.
    pub(super) fn accept(
        &mut self,
        response: &mut Value,
        wire_bytes: usize,
    ) -> Result<bool, InvalidGeminiProviderSuccess> {
        if let Some(invalid) = classify_invalid_gemini_provider_success(response) {
            return Err(invalid);
        }
        let candidate = response
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .and_then(|candidates| {
                candidates.iter_mut().find_map(|candidate| {
                    let parts = candidate.pointer_mut("/content/parts")?.as_array_mut()?;
                    let image = parts.iter().position(is_gemini_inline_image_part)?;
                    parts.truncate(image + 1);
                    Some(candidate.take())
                })
            })
            .ok_or(InvalidGeminiProviderSuccess::MissingVisibleOutput)?;
        self.bytes = self.bytes.saturating_add(wire_bytes);
        if self.bytes > crate::headers::max_internal_buffered_body_bytes() {
            return Err(InvalidGeminiProviderSuccess::MissingVisibleOutput);
        }
        self.candidates.push(candidate);
        if let Some(usage) = response.get("usageMetadata").and_then(Value::as_object) {
            for (name, value) in usage {
                if let Some(count) = value.as_u64() {
                    let total = self
                        .usage
                        .get(name)
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .saturating_add(count);
                    self.usage.insert(name.clone(), json!(total));
                }
            }
        }
        if self.candidates.len() < self.requested {
            return Ok(false);
        }
        response["candidates"] = Value::Array(std::mem::take(&mut self.candidates));
        if !self.usage.is_empty() {
            response["usageMetadata"] = Value::Object(std::mem::take(&mut self.usage));
        }
        Ok(true)
    }
}

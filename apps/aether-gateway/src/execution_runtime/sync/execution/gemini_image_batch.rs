use std::collections::BTreeMap;
use std::io;

use aether_ai_serving::AiAttemptRetryScope;
use aether_contracts::ExecutionPlan;
use async_stream::stream;
use axum::body::{to_bytes, Body, Bytes};
use axum::http::Response;
use tokio::sync::{mpsc, oneshot};

use crate::ai_serving::api::OPENAI_IMAGE_SYNC_FINALIZE_REPORT_KIND;
use crate::ai_serving::{gemini_batch_image_event, is_gemini_inline_image_part};
use crate::api::response::{attach_control_metadata_headers, build_client_response_from_parts};
use crate::control::GatewayControlDecision;
use crate::{AppState, GatewayError};

use serde_json::{json, Map, Value};

use super::{classify_invalid_gemini_provider_success, InvalidGeminiProviderSuccess};

pub(super) struct GeminiImageBatch {
    pub(super) requested: usize,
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
        delivery: Option<&ImageDelivery>,
    ) -> Result<Option<Bytes>, InvalidGeminiProviderSuccess> {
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
        let event = delivery
            .map(|delivery| {
                gemini_batch_image_event(
                    &candidate,
                    response.get("usageMetadata"),
                    self.candidates.len(),
                    delivery.edit,
                )
                .map(Bytes::from)
                .ok_or(InvalidGeminiProviderSuccess::MissingVisibleOutput)
            })
            .transpose()?;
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
        Ok(event)
    }

    pub(super) fn finish(&mut self, response: &mut Value) {
        response["candidates"] = Value::Array(std::mem::take(&mut self.candidates));
        if self.requested > 1 && !self.usage.is_empty() {
            response["usageMetadata"] = Value::Object(std::mem::take(&mut self.usage));
        }
    }
}

pub(super) struct ImageDelivery {
    edit: bool,
    tx: mpsc::Sender<(Bytes, oneshot::Sender<()>)>,
    last: Option<Bytes>,
}

impl ImageDelivery {
    pub(super) async fn publish(&mut self, event: Bytes, last: bool) -> Result<(), GatewayError> {
        if last {
            // Release the last image only after the batch has settled successfully.
            self.last = Some(event);
        } else {
            let (resume, wait) = oneshot::channel();
            self.tx
                .send((event, resume))
                .await
                .map_err(|_| GatewayError::Internal("image response closed".into()))?;
            wait.await
                .map_err(|_| GatewayError::Internal("image response closed".into()))?;
        }
        Ok(())
    }
}

pub(in crate::execution_runtime) async fn execute_gemini_image_batch_stream(
    state: &AppState,
    plan: ExecutionPlan,
    trace_id: &str,
    decision: &GatewayControlDecision,
    context: Option<Value>,
    retry_scope: Option<&mut AiAttemptRetryScope>,
    retry_fallback: Option<&mut Option<Response<Body>>>,
) -> Result<Option<Response<Body>>, GatewayError> {
    let edit = context
        .as_ref()
        .and_then(|v| v.pointer("/image_request/operation"))
        .and_then(Value::as_str)
        == Some("edit");
    let request_id = plan.request_id.clone();
    let candidate_id = plan.candidate_id.clone();
    let (tx, mut rx) = mpsc::channel(1);
    let owned = (state.clone(), trace_id.to_owned(), decision.clone());
    let mut execution = Box::pin(async move {
        let (state, trace_id, decision) = owned;
        let mut delivery = ImageDelivery {
            tx,
            edit,
            last: None,
        };
        let mut scope = AiAttemptRetryScope::Candidate;
        let mut fallback = None;
        let path = context
            .as_ref()
            .and_then(|v| v["request_path"].as_str())
            .unwrap_or(if edit {
                "/v1/images/edits"
            } else {
                "/v1/images/generations"
            })
            .to_owned();
        let result = super::execute_execution_runtime_sync_impl(
            &state,
            &path,
            plan,
            &trace_id,
            &decision,
            super::OPENAI_IMAGE_SYNC_PLAN_KIND,
            Some(OPENAI_IMAGE_SYNC_FINALIZE_REPORT_KIND.into()),
            context,
            false,
            None,
            Some(&mut delivery),
            Some(&mut scope),
            Some(&mut fallback),
        )
        .await;
        (result, delivery.last, scope, fallback)
    });

    let stream_response = |body| {
        let headers = BTreeMap::from([("content-type".into(), "text/event-stream".into())]);
        let response =
            build_client_response_from_parts(200, &headers, body, trace_id, Some(decision))?;
        attach_control_metadata_headers(response, Some(&request_id), candidate_id.as_deref())
            .map(Some)
    };
    // Before the first accepted image the scheduler still owns HTTP status and retry scope.
    let first = tokio::select! {
        (result, last, scope, fallback) = &mut execution => {
            // A single slot only publishes the held completion, never an intermediate event.
            if let (Ok(Some(response)), Some(bytes)) = (&result, last) {
                if response.status().is_success() {
                    return stream_response(Body::from(bytes));
                }
            }
            if let Some(out) = retry_scope { *out = scope; }
            if let Some(out) = retry_fallback { *out = fallback; }
            return result;
        }
        Some(first) = rx.recv() => first,
    };
    let body = stream! {
        let mut next = first;
        let (result, last, _, _) = loop {
            let (bytes, resume) = next;
            yield Ok::<_, io::Error>(bytes);
            // No detached producer: dropping the HTTP body drops the in-flight request and guard.
            let _ = resume.send(());
            tokio::select! {
                finished = &mut execution => break finished,
                Some(slot) = rx.recv() => next = slot,
            }
        };
        let error = match result {
            Ok(Some(response)) if response.status().is_success() && last.is_some() => {
                yield Ok(last.unwrap());
                return;
            }
            Ok(Some(response)) => {
                let code = response.status().as_u16();
                let bytes = to_bytes(response.into_body(), crate::headers::max_internal_buffered_body_bytes()).await.unwrap_or_default();
                serde_json::from_slice::<Value>(&bytes).ok().and_then(|mut body| body.get_mut("error").map(Value::take))
                    .unwrap_or_else(|| json!({"code":code,"message":String::from_utf8_lossy(&bytes)}))
            }
            Err(err) => json!({"message":err.into_message()}),
            Ok(None) => json!({"message":"Image generation did not finish"}),
        };
        let name = if edit { "image_edit.failed" } else { "image_generation.failed" };
        yield Ok(Bytes::from(format!("event: {name}\ndata: {}\n\n", json!({"type":name,"error":error}))));
    };
    stream_response(Body::from_stream(body))
}

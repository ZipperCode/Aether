use super::{
    any, build_router_with_state, build_state_with_execution_runtime_override, json, start_server,
    to_bytes, Arc, Body, Json, Mutex, Request, Router, StatusCode, TRACE_ID_HEADER,
};
use aether_crypto::{encrypt_python_fernet_plaintext, DEVELOPMENT_ENCRYPTION_KEY};
use aether_data::repository::auth::{
    InMemoryAuthApiKeySnapshotRepository, StoredAuthApiKeySnapshot,
};
use aether_data::repository::candidate_selection::InMemoryMinimalCandidateSelectionReadRepository;
use aether_data::repository::candidates::InMemoryRequestCandidateRepository;
use aether_data::repository::provider_catalog::InMemoryProviderCatalogReadRepository;
use aether_data_contracts::repository::candidate_selection::{
    StoredMinimalCandidateSelectionRow, StoredProviderModelMapping,
};
use aether_data_contracts::repository::provider_catalog::{
    StoredProviderCatalogEndpoint, StoredProviderCatalogKey, StoredProviderCatalogProvider,
};
use base64::Engine as _;
use sha2::{Digest, Sha256};

const IMAGE_SYNC_TEST_STACK_BYTES: usize = 16 * 1024 * 1024;

fn run_image_sync_test<F, Fut>(test_name: &'static str, make_future: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let handle = std::thread::Builder::new()
        .name(test_name.to_string())
        .stack_size(IMAGE_SYNC_TEST_STACK_BYTES)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime should build");
            runtime.block_on(make_future());
        })
        .expect("image sync test thread should spawn");

    if let Err(payload) = handle.join() {
        std::panic::resume_unwind(payload);
    }
}

/// 全部候选在正文构造阶段跳过时，不得提交成功心跳，且保留失败记账和采集策略。
#[test]
fn gateway_image_sync_heartbeat_records_failed_usage_when_all_candidates_are_skipped() {
    run_image_sync_test(
        "gateway_image_sync_heartbeat_records_failed_usage_when_all_candidates_are_skipped",
        || async {
            for path in ["/v1/images/edits", "/v1/images/generations"] {
                for record_level in ["basic", "full"] {
                    assert_image_sync_heartbeat_runtime_miss(path, record_level, true).await;
                }
            }
        },
    );
}

/// 无候选场景仍交给相同的请求级失败记账入口。
#[test]
fn gateway_image_sync_heartbeat_records_failed_usage_without_candidates() {
    run_image_sync_test(
        "gateway_image_sync_heartbeat_records_failed_usage_without_candidates",
        || async {
            for path in ["/v1/images/edits", "/v1/images/generations"] {
                assert_image_sync_heartbeat_runtime_miss(path, "full", false).await;
            }
        },
    );
}

async fn assert_image_sync_heartbeat_runtime_miss(
    path: &str,
    record_level: &str,
    with_candidate: bool,
) {
    use aether_data::repository::routing_profiles::InMemoryRoutingGroupRepository;
    use aether_data::repository::usage::InMemoryUsageReadRepository;
    use aether_data_contracts::repository::candidates::{
        RequestCandidateReadRepository, RequestCandidateStatus,
    };
    use aether_data_contracts::repository::routing_profiles::StoredRoutingGroup;
    use aether_data_contracts::repository::usage::{UsageBodyCaptureState, UsageReadRepository};

    use crate::tests::usage::{
        hash_api_key, sample_local_openai_auth_snapshot, sample_local_openai_candidate_row,
        sample_local_openai_endpoint, sample_local_openai_key, sample_local_openai_provider,
    };

    let upstream_hits = Arc::new(Mutex::new(0usize));
    let upstream_hits_for_handler = Arc::clone(&upstream_hits);
    let upstream = Router::new().fallback(any(move || {
        let upstream_hits = Arc::clone(&upstream_hits_for_handler);
        async move {
            *upstream_hits.lock().expect("mutex should lock") += 1;
            StatusCode::IM_A_TEAPOT
        }
    }));
    let (upstream_url, upstream_handle) = start_server(upstream).await;

    // 复用用量夹具的关联 ID，仅将协议与模型切换为原生 Codex Images。
    let client_api_key = "sk-client-image-heartbeat-runtime-miss";
    let trace_id = "trace-image-heartbeat-runtime-miss";
    let mut auth = sample_local_openai_auth_snapshot("image-client-key", "image-user");
    auth.user_allowed_providers = Some(vec!["codex".to_string()]);
    auth.api_key_allowed_providers = auth.user_allowed_providers.clone();
    auth.user_allowed_api_formats = Some(vec!["openai:image".to_string()]);
    auth.api_key_allowed_api_formats = auth.user_allowed_api_formats.clone();
    auth.user_allowed_models = Some(vec!["gpt-image-2.5-flare".to_string()]);
    auth.api_key_allowed_models = auth.user_allowed_models.clone();
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        auth,
    )]));
    let mut candidate = sample_local_openai_candidate_row();
    candidate.provider_name = "codex".to_string();
    candidate.provider_type = "codex".to_string();
    candidate.endpoint_api_format = "openai:image".to_string();
    candidate.endpoint_kind = Some("image".to_string());
    candidate.key_auth_type = "oauth".to_string();
    candidate.key_api_formats = Some(vec!["openai:image".to_string()]);
    candidate.key_global_priority_by_format = Some(json!({"openai:image": 1}));
    candidate.global_model_name = "gpt-image-2.5-flare".to_string();
    candidate.model_provider_model_name = candidate.global_model_name.clone();
    candidate.model_provider_model_mappings = None;
    let candidate_repository = Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(
        if with_candidate {
            vec![candidate]
        } else {
            vec![]
        },
    ));
    let mut provider = sample_local_openai_provider();
    provider.name = "codex".to_string();
    provider.provider_type = "codex".to_string();
    let mut endpoint = sample_local_openai_endpoint();
    endpoint.api_format = "openai:image".to_string();
    endpoint.endpoint_kind = Some("image".to_string());
    endpoint.base_url = format!("{upstream_url}/backend-api/codex");
    let mut key = sample_local_openai_key();
    key.auth_type = "oauth".to_string();
    key.api_formats = Some(json!(["openai:image"]));
    key.global_priority_by_format = Some(json!({"openai:image": 1}));
    // 固定未过期凭据，失败必须来自正文构造而非 OAuth 刷新或认证通道过滤。
    key.expires_at_unix_secs = Some(4_102_444_800);
    key.encrypted_auth_config = Some(
        encrypt_python_fernet_plaintext(
            DEVELOPMENT_ENCRYPTION_KEY,
            r#"{"provider_type":"codex","expires_at":4102444800}"#,
        )
        .expect("auth config should encrypt"),
    );
    let provider_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![endpoint],
        vec![key],
    ));
    let routing_repository = Arc::new(InMemoryRoutingGroupRepository::seed(
        [StoredRoutingGroup {
            id: "image-heartbeat".to_string(),
            name: "image-heartbeat".to_string(),
            description: None,
            enabled: true,
            is_system_default: true,
            sort_order: 0,
            config_json: json!({"default_policy": {"enable_cf_heartbeat": true}}),
            version: 1,
            created_at: 1,
            updated_at: 1,
            published_at: Some(1),
        }],
        [],
        [],
    ));
    let usage_repository = Arc::new(InMemoryUsageReadRepository::default());
    let request_candidates = Arc::new(InMemoryRequestCandidateRepository::default());
    let state = build_state_with_execution_runtime_override("")
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_request_candidates_and_usage_for_tests(
                auth_repository,
                candidate_repository,
                provider_repository,
                Arc::clone(&request_candidates),
                Arc::clone(&usage_repository),
                DEVELOPMENT_ENCRYPTION_KEY,
            )
            .with_routing_group_repository_for_tests(routing_repository)
            .with_system_config_values_for_tests([(
                "request_record_level".to_string(),
                json!(record_level),
            )]),
        )
        .with_usage_runtime_for_tests(super::UsageRuntimeConfig {
            enabled: true,
            ..super::UsageRuntimeConfig::default()
        });
    let (gateway_url, gateway_handle) = start_server(build_router_with_state(state.clone())).await;
    // 透明背景与 JPEG 冲突，公共字段分别合法，候选投影时才排除。
    let mut request_body = json!({
        "model": "gpt-image-2.5-flare",
        "prompt": "a blue square",
        "n": 1,
        "size": "1536x1024",
        "background": "transparent",
        "output_format": "jpeg"
    });
    if path.ends_with("/edits") {
        request_body["images"] = json!([{"image_url": "data:image/png;base64,aGVsbG8="}]);
    }
    let response = reqwest::Client::new()
        .post(format!("{gateway_url}{path}"))
        .bearer_auth(client_api_key)
        .header(TRACE_ID_HEADER, trace_id)
        .json(&request_body)
        .send()
        .await
        .expect("image request should complete");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[TRACE_ID_HEADER], trace_id);
    let response_body: serde_json::Value = response.json().await.expect("error should decode");
    assert_eq!(response_body["error"]["type"], "http_error");
    assert!(response_body.get("data").is_none());
    assert!(response_body["error"].get("upstream_status").is_none());
    assert_eq!(*upstream_hits.lock().expect("mutex should lock"), 0);

    let stored = usage_repository
        .find_by_request_id(trace_id)
        .await
        .expect("usage should read")
        .expect("no-plan failure must record terminal usage");
    assert_eq!(stored.request_id, trace_id);
    assert_eq!(stored.status, "failed");
    assert_eq!(stored.billing_status, "void");
    assert_eq!(stored.status_code, Some(503));
    assert_eq!(stored.user_id.as_deref(), Some("image-user"));
    assert_eq!(stored.model, "gpt-image-2.5-flare");
    assert_eq!(stored.api_format.as_deref(), Some("openai:image"));
    assert_eq!(stored.total_tokens, 0);
    assert_eq!(
        stored.routing_execution_path(),
        Some("local_execution_runtime_miss")
    );
    assert_eq!(
        usage_repository
            .count_usage_audits(&Default::default())
            .await
            .expect("usage should count"),
        1
    );
    assert_eq!(
        state
            .usage_runtime
            .metrics_snapshot()
            .terminal_submission_rejected_total,
        0
    );

    let candidates = request_candidates
        .list_by_request_id(trace_id)
        .await
        .expect("candidates should read");
    assert_eq!(candidates.len(), usize::from(with_candidate));
    if with_candidate {
        let candidate = &candidates[0];
        assert_eq!(candidate.status, RequestCandidateStatus::Skipped);
        assert_eq!(
            candidate.skip_reason.as_deref(),
            Some("provider_request_body_missing")
        );
        assert!(candidate.started_at_unix_ms.is_none());
        assert!(candidate.status_code.is_none());
        assert_eq!(stored.provider_name, "codex");
        assert_eq!(stored.routing_candidate_id(), Some(candidate.id.as_str()));
        assert_eq!(
            stored.routing_candidate_skip_reason(),
            candidate.skip_reason.as_deref()
        );
        let diagnostic = &candidate
            .extra_data
            .as_ref()
            .expect("skip metadata should persist")["failure_diagnostic"];
        assert_eq!(diagnostic["path"], "$");
        assert_eq!(diagnostic["stage"], "request");
        assert_eq!(diagnostic["kind"], "request_body_build");
        assert_eq!(diagnostic["source"], "codex_openai_images_request_contract");
        assert!(stored.routing_failure_diagnostic().is_none());
    }
    assert!(stored.provider_request_body.is_none());
    assert!(stored.provider_request_body_ref.is_none());
    if record_level == "full" {
        assert_eq!(
            stored.request_body_state,
            Some(UsageBodyCaptureState::Inline)
        );
        assert_eq!(stored.request_body, Some(request_body));
        assert_eq!(
            stored.provider_request_body_state,
            Some(UsageBodyCaptureState::None)
        );
    } else {
        assert_eq!(
            stored.request_body_state,
            Some(UsageBodyCaptureState::Disabled)
        );
        assert!(stored.request_body.is_none());
        assert!(stored.request_body_ref.is_none());
        assert_eq!(
            stored.provider_request_body_state,
            Some(UsageBodyCaptureState::Disabled)
        );
    }

    gateway_handle.abort();
    upstream_handle.abort();
}

#[test]
fn gateway_converts_openai_image_sync_to_gemini_image_provider() {
    run_image_sync_test(
        "gateway_converts_openai_image_sync_to_gemini_image_provider",
        || async {
            for antigravity in [false, true] {
                for force_upstream_sse in [false, true] {
                    gateway_converts_openai_image_sync_to_gemini_image_provider_impl(
                        antigravity,
                        force_upstream_sse,
                    )
                    .await;
                }
            }
        },
    );
}

async fn gateway_converts_openai_image_sync_to_gemini_image_provider_impl(
    antigravity: bool,
    force_upstream_sse: bool,
) {
    const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    const BLUE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC";

    #[derive(Debug, Clone)]
    struct SeenExecutionRuntimeSyncRequest {
        trace_id: String,
        url: String,
        auth_header_value: String,
        has_model_field: bool,
        prompt: String,
        response_modalities: Vec<String>,
        image_config: serde_json::Value,
    }

    fn hash_api_key(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn sample_auth_snapshot(api_key_id: &str, user_id: &str) -> StoredAuthApiKeySnapshot {
        StoredAuthApiKeySnapshot::new(
            user_id.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "user".to_string(),
            "local".to_string(),
            true,
            false,
            Some(serde_json::json!(["openai", "google"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
            api_key_id.to_string(),
            Some("default".to_string()),
            true,
            false,
            false,
            Some(60),
            Some(5),
            Some(4_102_444_800_i64),
            Some(serde_json::json!(["openai", "google"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
        )
        .expect("auth snapshot should build")
    }

    fn sample_candidate_row() -> StoredMinimalCandidateSelectionRow {
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-gemini-image-bridge-1".to_string(),
            provider_name: "google".to_string(),
            provider_type: "google".to_string(),
            provider_priority: 10,
            provider_is_active: true,
            endpoint_id: "endpoint-gemini-image-bridge-1".to_string(),
            endpoint_api_format: "gemini:generate_content".to_string(),
            endpoint_api_family: Some("gemini".to_string()),
            endpoint_kind: Some("chat".to_string()),
            endpoint_is_active: true,
            key_id: "key-gemini-image-bridge-1".to_string(),
            key_name: "prod".to_string(),
            key_auth_type: "api_key".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["gemini:generate_content".to_string()]),
            key_allowed_models: None,
            key_capabilities: None,
            key_internal_priority: 5,
            key_global_priority_by_format: Some(serde_json::json!({
                "gemini:generate_content": 1
            })),
            routing_facts: Default::default(),
            model_id: "model-gemini-image-bridge-1".to_string(),
            global_model_id: "global-model-gemini-image-bridge-1".to_string(),
            global_model_name: "gpt-image-2".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gemini-2.5-flash-image-upstream".to_string(),
            model_provider_model_mappings: Some(vec![StoredProviderModelMapping {
                name: "gemini-2.5-flash-image-upstream".to_string(),
                priority: 1,
                api_formats: Some(vec!["gemini:generate_content".to_string()]),
                endpoint_ids: None,
                operations: None,
            }]),
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_provider_catalog_provider() -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-gemini-image-bridge-1".to_string(),
            "google".to_string(),
            Some("https://generativelanguage.googleapis.com".to_string()),
            "google".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(
            true,
            false,
            false,
            None,
            Some(2),
            None,
            Some(20.0),
            None,
            None,
        )
    }

    fn sample_provider_catalog_endpoint() -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-gemini-image-bridge-1".to_string(),
            "provider-gemini-image-bridge-1".to_string(),
            "gemini:generate_content".to_string(),
            Some("gemini".to_string()),
            Some("chat".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://generativelanguage.googleapis.com".to_string(),
            None,
            Some(serde_json::json!([
                {"action":"drop","path":"model"}
            ])),
            Some(2),
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_provider_catalog_key() -> StoredProviderCatalogKey {
        StoredProviderCatalogKey::new(
            "key-gemini-image-bridge-1".to_string(),
            "provider-gemini-image-bridge-1".to_string(),
            "prod".to_string(),
            "api_key".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["gemini:generate_content"])),
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "sk-upstream-gemini-image")
                .expect("api key should encrypt"),
            None,
            None,
            Some(serde_json::json!({"gemini:generate_content": 1})),
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    let seen_execution_runtime =
        Arc::new(Mutex::new(Vec::<SeenExecutionRuntimeSyncRequest>::new()));
    let seen_execution_runtime_clone = Arc::clone(&seen_execution_runtime);
    let first_image_received = Arc::new(tokio::sync::Notify::new());
    let release_second_failure = Arc::clone(&first_image_received);
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(move |request: Request| {
            let seen_execution_runtime_inner = Arc::clone(&seen_execution_runtime_clone);
            let release_second_failure = Arc::clone(&release_second_failure);
            async move {
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                let payload: serde_json::Value = serde_json::from_slice(&raw_body)
                    .expect("execution runtime payload should parse");
                if payload["url"].as_str().is_some_and(|url| url.ends_with("/v1internal:loadCodeAssist")) {
                    return Json(json!({"request_id": payload["request_id"], "status_code": 200, "headers": {"content-type":"application/json"}, "body": {"json_body": {"cloudaicompanionProject":"image-project"}}}));
                }
                let trace_id = parts.headers[TRACE_ID_HEADER].to_str().unwrap();
                let body_json = payload
                    .get("body")
                    .and_then(|value| value.get("json_body"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let body_json = if antigravity {
                    assert_eq!(body_json["model"], "gemini-2.5-flash-image-upstream");
                    assert_eq!(body_json["project"], "image-project");
                    assert_eq!(body_json["requestType"], "agent");
                    assert_eq!(body_json["userAgent"], "antigravity");
                    if parts.headers.get(TRACE_ID_HEADER).and_then(|value| value.to_str().ok()) == Some("trace-image-edit") {
                        assert!(body_json["request"]["contents"][0]["parts"].as_array().unwrap().iter().any(|part|
                            part.pointer("/inlineData/data").and_then(serde_json::Value::as_str) == Some("aGVsbG8=")));
                    }
                    assert!(payload["headers"]["user-agent"].as_str().unwrap().starts_with("antigravity/hub/2.32.1 "));
                    body_json["request"].clone()
                } else { body_json };
                let seen = SeenExecutionRuntimeSyncRequest {
                    trace_id: trace_id.to_owned(),
                    url: payload
                        .get("url")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    auth_header_value: payload
                        .get("headers")
                        .and_then(|value| value.get(if antigravity { "authorization" } else { "x-goog-api-key" }))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    has_model_field: body_json.get("model").is_some(),
                    prompt: body_json
                        .get("contents")
                        .and_then(|value| value.get(0))
                        .and_then(|value| value.get("parts"))
                        .and_then(|value| value.get(0))
                        .and_then(|value| value.get("text"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    response_modalities: body_json
                        .get("generationConfig")
                        .and_then(|value| value.get("responseModalities"))
                        .and_then(|value| value.as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    image_config: body_json["generationConfig"]["imageConfig"].clone(),
                };
                let returns_sse = seen.url.contains(":streamGenerateContent");
                let slot = {
                    let mut requests = seen_execution_runtime_inner.lock().unwrap();
                    let slot = requests.iter().filter(|r| r.trace_id == trace_id).count();
                    requests.push(seen);
                    slot
                };
                if slot == 1 && matches!(trace_id, "trace-image-partial" | "trace-image-sse-partial") {
                    if trace_id == "trace-image-sse-partial" {
                        // A buffered batch cannot deliver the first completion while slot 2 is pending.
                        tokio::time::timeout(std::time::Duration::from_secs(3), release_second_failure.notified())
                            .await.expect("first image must reach the client before the second send finishes");
                    }
                    return Json(json!({
                        "request_id": payload["request_id"], "status_code": 400,
                        "headers": {"content-type":"application/json"},
                        "body": {"json_body": {"error": {"code":400, "status":"INVALID_ARGUMENT", "message":"second image rejected by provider"}}}
                    }));
                }
                let mut result = json!({
                    "request_id": payload["request_id"],
                    "status_code": 200,
                    "headers": {
                        "content-type": "application/json"
                    },
                    "body": {
                        "json_body": {
                            "modelVersion": "gemini-2.5-flash-image-upstream",
                            "usageMetadata": {
                                "promptTokenCount": 11,
                                "candidatesTokenCount": 22,
                                "totalTokenCount": 33
                            },
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [
                                        {"text": "revised kite prompt"},
                                        {"thought": true, "text": "private sketch"},
                                        {"thought": true, "inlineData": {"mimeType": "image/png", "data": BLUE_PNG}},
                                        {"inlineData": {"mimeType": "audio/wav", "data": "YQ=="}},
                                        {"thoughtSignature": "signed", "inlineData": {"mimeType": "image/png", "data": if slot == 0 { RED_PNG } else { BLUE_PNG }}}
                                    ]
                                },
                                "finishReason": "STOP"
                            }]
                        }
                    },
                    "telemetry": {
                        "elapsed_ms": 37
                    }
                });
                if antigravity {
                    let response = result["body"]["json_body"].take();
                    result["body"]["json_body"] = json!({"response": response, "traceId":"upstream-image"});
                }
                // Preserve the original Antigravity mixed JSON/SSE success, even on generateContent.
                if returns_sse || (antigravity && trace_id == "trace-openai-image-to-gemini-123" && slot == 1) {
                    let event = result["body"]["json_body"].take();
                    result["body"] = json!({"body_bytes_b64":base64::engine::general_purpose::STANDARD.encode(format!("data: {event}\n\n"))});
                    result["headers"]["content-type"] = json!("text/event-stream");
                }
                Json(result)
            }
        }),
    );

    let client_api_key = "sk-client-openai-image-to-gemini";
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        sample_auth_snapshot(
            "key-openai-image-client-bridge-1",
            "user-openai-image-bridge-1",
        ),
    )]));
    let mut row = sample_candidate_row();
    let mut provider = sample_provider_catalog_provider();
    let mut endpoint = sample_provider_catalog_endpoint();
    let mut key = sample_provider_catalog_key();
    if force_upstream_sse {
        endpoint.config = Some(json!({"upstream_stream_policy": "force_stream"}));
    }
    if antigravity {
        row.provider_type = "antigravity".into();
        row.key_auth_type = "oauth".into();
        provider.provider_type = "antigravity".into();
        endpoint.base_url = "https://daily-cloudcode-pa.googleapis.com".into();
        endpoint.body_rules = None;
        key.auth_type = "oauth".into();
        key.encrypted_auth_config = Some(encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY,
            &json!({"provider_type":"antigravity","project_id":"image-project","access_token_import_temporary":true,"headers":{"Authorization":"Bearer sk-upstream-gemini-image"},"client_profile":"hub"}).to_string()).unwrap());
    }
    let candidate_selection_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(vec![
            row,
        ]));
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![endpoint],
        vec![key],
    ));
    let candidates = Arc::new(InMemoryRequestCandidateRepository::default());

    use aether_data::repository::usage::InMemoryUsageReadRepository;
    use aether_data_contracts::repository::usage::UsageReadRepository;
    let usage_repository = Arc::new(InMemoryUsageReadRepository::default());
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;
    let gateway_state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_request_candidates_and_usage_for_tests(
                auth_repository,
                candidate_selection_repository,
                provider_catalog_repository,
                Arc::clone(&candidates),
                Arc::clone(&usage_repository),
                DEVELOPMENT_ENCRYPTION_KEY,
            ),
        ).with_usage_runtime_for_tests(super::UsageRuntimeConfig { enabled: true, ..Default::default() });
    let gateway = build_router_with_state(gateway_state);
    let (gateway_url, gateway_handle) = start_server(gateway).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(
            http::header::AUTHORIZATION,
            format!("Bearer {client_api_key}"),
        )
        .header(TRACE_ID_HEADER, "trace-openai-image-to-gemini-123")
        .json(&json!({"model":"gpt-image-2","prompt":"Draw a red kite","size":"1536x1024","n":2,"response_format":"b64_json"}))
        .send()
        .await
        .expect("request should succeed");

    let response_status = response.status();
    assert_eq!(
        response.headers()[http::header::CONTENT_TYPE],
        "application/json"
    );
    let response_body = response.text().await.expect("body should read");
    if response_status != StatusCode::OK {
        use aether_data_contracts::repository::candidates::RequestCandidateReadRepository;
        let records = candidates
            .list_by_request_id("trace-openai-image-to-gemini-123")
            .await
            .unwrap();
        panic!("image antigravity={antigravity} status={response_status} body={response_body} candidates={records:?}");
    }
    let response_json: serde_json::Value =
        serde_json::from_str(&response_body).expect("body should parse");
    assert_eq!(response_json["data"][0]["b64_json"], RED_PNG);
    assert_eq!(response_json["data"][1]["b64_json"], BLUE_PNG);
    assert_eq!(
        response_json["data"][0]["revised_prompt"],
        "revised kite prompt"
    );
    assert_eq!(response_json["model"], "gemini-2.5-flash-image-upstream");
    assert_eq!(response_json["data"].as_array().unwrap().len(), 2);
    assert_eq!(response_json["usage"]["input_tokens"], 22);
    assert_eq!(response_json["usage"]["output_tokens"], 44);
    let terminal_usage = |trace_id: &'static str, status: &'static str| {
        let usage_repository = Arc::clone(&usage_repository);
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if let Some(stored) =
                        usage_repository.find_by_request_id(trace_id).await.unwrap()
                    {
                        if stored.status == status {
                            break stored;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("terminal image usage")
        }
    };
    let stored = terminal_usage("trace-openai-image-to-gemini-123", "completed").await;
    assert_eq!(stored.total_tokens, 66);
    assert_eq!(
        stored.request_metadata.as_ref().unwrap()["dimensions"]["image_count"],
        2
    );

    let seen_execution_runtime_request = {
        let requests = seen_execution_runtime.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let expected_url = match (antigravity, force_upstream_sse) {
            (true, false) => "https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent",
            (true, true) => "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse",
            (false, false) => "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-image-upstream:generateContent",
            (false, true) => "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-image-upstream:streamGenerateContent?alt=sse",
        };
        for request in requests.iter() {
            assert_eq!(request.url, expected_url);
        }
        requests[1].clone()
    };
    assert_eq!(
        seen_execution_runtime_request.trace_id,
        "trace-openai-image-to-gemini-123"
    );
    assert_eq!(
        seen_execution_runtime_request.auth_header_value,
        if antigravity {
            "Bearer sk-upstream-gemini-image"
        } else {
            "sk-upstream-gemini-image"
        }
    );
    assert!(!seen_execution_runtime_request.has_model_field);
    assert_eq!(seen_execution_runtime_request.prompt, "Draw a red kite");
    assert_eq!(
        seen_execution_runtime_request.response_modalities,
        vec!["TEXT".to_string(), "IMAGE".to_string()]
    );
    assert_eq!(
        seen_execution_runtime_request.image_config,
        json!({"imageSize":"2K","aspectRatio":"3:2"})
    );
    if force_upstream_sse {
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/images/generations"))
            .bearer_auth(client_api_key)
            .header(TRACE_ID_HEADER, "trace-image-single-sse")
            .json(&json!({"model":"gpt-image-2", "prompt":"Draw a red kite"}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let output: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(output["data"].as_array().unwrap().len(), 1);
        assert_eq!(output["data"][0]["b64_json"], RED_PNG);
        assert_eq!(output["data"][0]["revised_prompt"], "revised kite prompt");
        assert_eq!(output["usage"]["total_tokens"], 33);
    }
    if antigravity && !force_upstream_sse {
        let multipart = concat!("--audio-image-boundary\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n",
            "--audio-image-boundary\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nDraw a red kite\r\n",
            "--audio-image-boundary\r\nContent-Disposition: form-data; name=\"image\"; filename=\"input.png\"\r\nContent-Type: image/png\r\n\r\nhello\r\n",
            "--audio-image-boundary--\r\n");
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/images/edits"))
            .bearer_auth(client_api_key)
            .header(TRACE_ID_HEADER, "trace-image-edit")
            .header(
                "content-type",
                "multipart/form-data; boundary=audio-image-boundary",
            )
            .body(multipart)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["data"][0]["b64_json"],
            RED_PNG
        );
        let response = reqwest::Client::new()
            .post(format!("{gateway_url}/v1/images/generations"))
            .bearer_auth(client_api_key)
            .header(TRACE_ID_HEADER, "trace-image-partial")
            .json(&json!({"model":"gpt-image-2","prompt":"Draw a red kite","n":3}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("second image rejected by provider"), "{body}");
        assert_eq!(seen_execution_runtime.lock().unwrap().len(), 5);
        let stored = terminal_usage("trace-image-partial", "failed").await;
        assert_eq!(stored.total_tokens, 33);
        assert_eq!(
            stored.request_metadata.as_ref().unwrap()["dimensions"]["image_count"],
            1
        );
    }

    if !force_upstream_sse {
        for (trace_id, n) in [
            ("trace-image-sse-single", 1),
            ("trace-image-sse-success", 2),
            ("trace-image-sse-partial", 3),
        ] {
            let failing = n == 3;
            let mut response = reqwest::Client::new()
                .post(format!("{gateway_url}/v1/images/generations"))
                .bearer_auth(client_api_key)
                .header(TRACE_ID_HEADER, trace_id)
                .json(&json!({"model":"gpt-image-2", "prompt":"Draw a red kite", "stream":true, "n":n, "response_format":"b64_json"}))
                .send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[http::header::CONTENT_TYPE],
                "text/event-stream"
            );
            let mut bytes = Vec::new();
            let mut released = false;
            while let Some(chunk) = response.chunk().await.unwrap() {
                bytes.extend_from_slice(&chunk);
                if failing
                    && !released
                    && bytes
                        .windows(RED_PNG.len())
                        .any(|w| w == RED_PNG.as_bytes())
                {
                    first_image_received.notify_one();
                    released = true;
                }
            }
            let body = String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
            let mut events = Vec::new();
            for block in body.split("\n\n") {
                let Some(data) = block.lines().find_map(|l| l.strip_prefix("data:")) else {
                    continue;
                };
                if data.trim() == "[DONE]" {
                    assert!(!failing, "failed batch signaled success: {body}");
                    continue;
                }
                let event: serde_json::Value = serde_json::from_str(data.trim()).unwrap();
                let name = block
                    .lines()
                    .find_map(|l| l.strip_prefix("event:"))
                    .unwrap()
                    .trim();
                assert_eq!(event["type"], name);
                events.push(event);
            }
            assert_eq!(events.len(), n.min(2), "{body}");
            for (slot, event) in events.iter().enumerate() {
                if failing && slot == 1 {
                    assert_eq!(event["type"], "image_generation.failed");
                    assert!(
                        event["error"]["message"]
                            .as_str()
                            .unwrap()
                            .contains("second image rejected by provider"),
                        "{event}"
                    );
                } else {
                    assert_eq!(event["type"], "image_generation.completed");
                    assert_eq!(event["partial_image_index"], slot);
                    assert_eq!(
                        event["b64_json"],
                        if slot == 0 { RED_PNG } else { BLUE_PNG }
                    );
                    assert_eq!(event["usage"]["total_tokens"], 33);
                }
            }
            let stored =
                terminal_usage(trace_id, if failing { "failed" } else { "completed" }).await;
            let completed = if failing { 1 } else { n };
            assert_eq!(stored.total_tokens, if completed == 1 { 33 } else { 66 });
            assert_eq!(
                stored.request_metadata.as_ref().unwrap()["dimensions"]["image_count"],
                completed
            );
            assert_eq!(
                seen_execution_runtime
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.trace_id == trace_id)
                    .count(),
                n.min(2)
            );
        }
    }

    gateway_handle.abort();
    execution_runtime_handle.abort();
}

#[test]
fn gateway_converts_gemini_image_sync_to_openai_image_provider() {
    run_image_sync_test(
        "gateway_converts_gemini_image_sync_to_openai_image_provider",
        gateway_converts_gemini_image_sync_to_openai_image_provider_impl,
    );
}

async fn gateway_converts_gemini_image_sync_to_openai_image_provider_impl() {
    #[derive(Debug, Clone)]
    struct SeenExecutionRuntimeSyncRequest {
        trace_id: String,
        url: String,
        authorization: String,
        model: String,
        prompt: String,
        images: serde_json::Value,
        has_legacy_image_field: bool,
        request_stream: bool,
        body_stream: Option<bool>,
    }

    fn hash_api_key(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn sample_auth_snapshot(api_key_id: &str, user_id: &str) -> StoredAuthApiKeySnapshot {
        StoredAuthApiKeySnapshot::new(
            user_id.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "user".to_string(),
            "local".to_string(),
            true,
            false,
            Some(serde_json::json!(["gemini", "openai"])),
            Some(serde_json::json!(["gemini:generate_content"])),
            Some(serde_json::json!(["gemini-image"])),
            api_key_id.to_string(),
            Some("default".to_string()),
            true,
            false,
            false,
            Some(60),
            Some(5),
            Some(4_102_444_800_i64),
            Some(serde_json::json!(["gemini", "openai"])),
            Some(serde_json::json!(["gemini:generate_content"])),
            Some(serde_json::json!(["gemini-image"])),
        )
        .expect("auth snapshot should build")
    }

    fn sample_candidate_row() -> StoredMinimalCandidateSelectionRow {
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-openai-image-bridge-1".to_string(),
            provider_name: "openai".to_string(),
            provider_type: "openai".to_string(),
            provider_priority: 10,
            provider_is_active: true,
            endpoint_id: "endpoint-openai-image-bridge-1".to_string(),
            endpoint_api_format: "openai:image".to_string(),
            endpoint_api_family: Some("openai".to_string()),
            endpoint_kind: Some("image".to_string()),
            endpoint_is_active: true,
            key_id: "key-openai-image-bridge-1".to_string(),
            key_name: "prod".to_string(),
            key_auth_type: "api_key".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["openai:image".to_string()]),
            key_allowed_models: None,
            key_capabilities: None,
            key_internal_priority: 5,
            key_global_priority_by_format: Some(serde_json::json!({"openai:image": 1})),
            routing_facts: Default::default(),
            model_id: "model-openai-image-bridge-1".to_string(),
            global_model_id: "global-model-openai-image-bridge-1".to_string(),
            global_model_name: "gemini-image".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gpt-image-2-upstream".to_string(),
            model_provider_model_mappings: Some(vec![StoredProviderModelMapping {
                name: "gpt-image-2-upstream".to_string(),
                priority: 1,
                api_formats: Some(vec!["openai:image".to_string()]),
                endpoint_ids: None,
                operations: None,
            }]),
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_provider_catalog_provider() -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-openai-image-bridge-1".to_string(),
            "openai".to_string(),
            Some("https://api.openai.com/v1".to_string()),
            "openai".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(
            true,
            false,
            false,
            None,
            Some(2),
            None,
            Some(20.0),
            None,
            None,
        )
    }

    fn sample_provider_catalog_endpoint() -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-openai-image-bridge-1".to_string(),
            "provider-openai-image-bridge-1".to_string(),
            "openai:image".to_string(),
            Some("openai".to_string()),
            Some("image".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://api.openai.com/v1".to_string(),
            None,
            None,
            Some(2),
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_provider_catalog_key() -> StoredProviderCatalogKey {
        StoredProviderCatalogKey::new(
            "key-openai-image-bridge-1".to_string(),
            "provider-openai-image-bridge-1".to_string(),
            "prod".to_string(),
            "api_key".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["openai:image"])),
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "sk-upstream-openai-image")
                .expect("api key should encrypt"),
            None,
            None,
            Some(serde_json::json!({"openai:image": 1})),
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    let seen_execution_runtime = Arc::new(Mutex::new(None::<SeenExecutionRuntimeSyncRequest>));
    let seen_execution_runtime_clone = Arc::clone(&seen_execution_runtime);
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(move |request: Request| {
            let seen_execution_runtime_inner = Arc::clone(&seen_execution_runtime_clone);
            async move {
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                let payload: serde_json::Value = serde_json::from_slice(&raw_body)
                    .expect("execution runtime payload should parse");
                let body_json = payload
                    .get("body")
                    .and_then(|value| value.get("json_body"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                *seen_execution_runtime_inner
                    .lock()
                    .expect("mutex should lock") = Some(SeenExecutionRuntimeSyncRequest {
                    trace_id: parts
                        .headers
                        .get(TRACE_ID_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string(),
                    url: payload
                        .get("url")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    authorization: payload
                        .get("headers")
                        .and_then(|value| value.get("authorization"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    model: body_json
                        .get("model")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    prompt: body_json
                        .get("prompt")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    images: body_json.get("images").cloned().unwrap_or_default(),
                    has_legacy_image_field: body_json.get("image").is_some(),
                    request_stream: payload
                        .get("stream")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(true),
                    body_stream: body_json.get("stream").and_then(serde_json::Value::as_bool),
                });
                Json(json!({
                    "request_id": "trace-gemini-image-to-openai-123",
                    "status_code": 200,
                    "headers": {
                        "content-type": "application/json"
                    },
                    "body": {
                        "json_body": {
                            "created": 1776839946,
                            "model": "gpt-image-2-upstream",
                            "usage": {
                                "input_tokens": 3,
                                "output_tokens": 4,
                                "total_tokens": 7
                            },
                            "data": [{
                                "revised_prompt": "converted gemini prompt",
                                "b64_json": "aGVsbG8="
                            }]
                        }
                    },
                    "telemetry": {
                        "elapsed_ms": 43
                    }
                }))
            }
        }),
    );

    let client_api_key = "client-gemini-image-to-openai";
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        sample_auth_snapshot(
            "key-gemini-image-client-bridge-1",
            "user-gemini-image-bridge-1",
        ),
    )]));
    let candidate_selection_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(vec![
            sample_candidate_row(),
        ]));
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider_catalog_provider()],
        vec![sample_provider_catalog_endpoint()],
        vec![sample_provider_catalog_key()],
    ));

    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;
    let gateway_state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                auth_repository,
                candidate_selection_repository,
                provider_catalog_repository,
                Arc::new(InMemoryRequestCandidateRepository::default()),
                DEVELOPMENT_ENCRYPTION_KEY,
            ),
        );
    let gateway = build_router_with_state(gateway_state);
    let (gateway_url, gateway_handle) = start_server(gateway).await;

    let response = reqwest::Client::new()
        .post(format!(
            "{gateway_url}/v1beta/models/gemini-image:generateContent?key={client_api_key}"
        ))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(TRACE_ID_HEADER, "trace-gemini-image-to-openai-123")
        .body(
            "{\"generationConfig\":{\"responseModalities\":[\"TEXT\",\"IMAGE\"]},\"contents\":[{\"role\":\"user\",\"parts\":[{\"text\":\"Change the background\"},{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"aGVsbG8=\"}}]}]}",
        )
        .send()
        .await
        .expect("request should succeed");

    let response_status = response.status();
    let response_body = response.text().await.expect("body should read");
    assert_eq!(response_status, StatusCode::OK, "{response_body}");
    let response_json: serde_json::Value =
        serde_json::from_str(&response_body).expect("body should parse");
    assert_eq!(response_json["modelVersion"], "gpt-image-2-upstream");
    assert_eq!(
        response_json["candidates"][0]["content"]["parts"][0]["text"],
        "converted gemini prompt"
    );
    assert_eq!(
        response_json["candidates"][0]["content"]["parts"][1]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(
        response_json["candidates"][0]["content"]["parts"][1]["inlineData"]["data"],
        "aGVsbG8="
    );
    assert_eq!(response_json["usageMetadata"]["promptTokenCount"], 3);
    assert_eq!(response_json["usageMetadata"]["candidatesTokenCount"], 4);

    let seen_execution_runtime_request = seen_execution_runtime
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("execution runtime sync should be captured");
    assert_eq!(
        seen_execution_runtime_request.trace_id,
        "trace-gemini-image-to-openai-123"
    );
    assert_eq!(
        seen_execution_runtime_request.url,
        "https://api.openai.com/v1/images/edits"
    );
    assert_eq!(
        seen_execution_runtime_request.authorization,
        "Bearer sk-upstream-openai-image"
    );
    assert_eq!(seen_execution_runtime_request.model, "gpt-image-2-upstream");
    assert_eq!(
        seen_execution_runtime_request.prompt,
        "Change the background"
    );
    assert_eq!(
        seen_execution_runtime_request.images,
        json!([{"image_url": "data:image/png;base64,aGVsbG8="}])
    );
    assert!(!seen_execution_runtime_request.has_legacy_image_field);
    assert!(!seen_execution_runtime_request.request_stream);
    assert_eq!(seen_execution_runtime_request.body_stream, None);

    gateway_handle.abort();
    execution_runtime_handle.abort();
}

#[test]
fn gateway_executes_codex_image_sync_via_local_decision_gate_after_oauth_refresh() {
    run_image_sync_test(
        "gateway_executes_codex_image_sync_via_local_decision_gate_after_oauth_refresh",
        gateway_executes_codex_image_sync_via_local_decision_gate_after_oauth_refresh_impl,
    );
}

async fn gateway_executes_codex_image_sync_via_local_decision_gate_after_oauth_refresh_impl() {
    #[derive(Debug, Clone)]
    struct SeenExecutionRuntimeSyncRequest {
        trace_id: String,
        url: String,
        authorization: String,
        headers: serde_json::Value,
        body: serde_json::Value,
        plan_stream: bool,
    }

    #[derive(Debug, Clone)]
    struct SeenRefreshRequest {
        content_type: String,
        body: String,
    }

    fn hash_api_key(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn sample_auth_snapshot(api_key_id: &str, user_id: &str) -> StoredAuthApiKeySnapshot {
        StoredAuthApiKeySnapshot::new(
            user_id.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "user".to_string(),
            "local".to_string(),
            true,
            false,
            Some(serde_json::json!(["openai", "codex"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
            api_key_id.to_string(),
            Some("default".to_string()),
            true,
            false,
            false,
            Some(60),
            Some(5),
            Some(4_102_444_800_i64),
            Some(serde_json::json!(["openai", "codex"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
        )
        .expect("auth snapshot should build")
    }

    fn sample_candidate_row() -> StoredMinimalCandidateSelectionRow {
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-codex-image-local-1".to_string(),
            provider_name: "codex".to_string(),
            provider_type: "codex".to_string(),
            provider_priority: 10,
            provider_is_active: true,
            endpoint_id: "endpoint-codex-image-local-1".to_string(),
            endpoint_api_format: "openai:image".to_string(),
            endpoint_api_family: Some("openai".to_string()),
            endpoint_kind: Some("image".to_string()),
            endpoint_is_active: true,
            key_id: "key-codex-image-local-1".to_string(),
            key_name: "oauth".to_string(),
            key_auth_type: "oauth".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["openai:image".to_string()]),
            key_allowed_models: None,
            key_capabilities: None,
            key_internal_priority: 5,
            key_global_priority_by_format: Some(serde_json::json!({"openai:image": 1})),
            routing_facts: Default::default(),
            model_id: "model-codex-image-local-1".to_string(),
            global_model_id: "global-model-codex-image-local-1".to_string(),
            global_model_name: "gpt-image-2".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gpt-image-2".to_string(),
            model_provider_model_mappings: Some(vec![StoredProviderModelMapping {
                name: "gpt-image-2".to_string(),
                priority: 1,
                api_formats: Some(vec!["openai:image".to_string()]),
                endpoint_ids: None,
                operations: None,
            }]),
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_provider_catalog_provider() -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-codex-image-local-1".to_string(),
            "codex".to_string(),
            Some("https://chatgpt.com".to_string()),
            "codex".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(
            true,
            false,
            false,
            None,
            Some(2),
            None,
            Some(20.0),
            None,
            None,
        )
    }

    fn sample_provider_catalog_endpoint() -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-codex-image-local-1".to_string(),
            "provider-codex-image-local-1".to_string(),
            "openai:image".to_string(),
            Some("openai".to_string()),
            Some("image".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://chatgpt.com/backend-api/codex".to_string(),
            None,
            None,
            Some(2),
            None,
            Some(serde_json::json!({"upstream_stream_policy":"force_stream"})),
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_provider_catalog_key() -> StoredProviderCatalogKey {
        let encrypted_auth_config = encrypt_python_fernet_plaintext(
            DEVELOPMENT_ENCRYPTION_KEY,
            r#"{"provider_type":"codex","refresh_token":"rt-codex-image-local-123"}"#,
        )
        .expect("auth config should encrypt");
        StoredProviderCatalogKey::new(
            "key-codex-image-local-1".to_string(),
            "provider-codex-image-local-1".to_string(),
            "oauth".to_string(),
            "oauth".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["openai:image"])),
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "__placeholder__")
                .expect("placeholder api key should encrypt"),
            Some(encrypted_auth_config),
            None,
            Some(serde_json::json!({"openai:image": 1})),
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    let seen_execution_runtime = Arc::new(Mutex::new(None::<SeenExecutionRuntimeSyncRequest>));
    let seen_execution_runtime_clone = Arc::clone(&seen_execution_runtime);
    let seen_refresh = Arc::new(Mutex::new(None::<SeenRefreshRequest>));
    let seen_refresh_clone = Arc::clone(&seen_refresh);
    let refresh_hits = Arc::new(Mutex::new(0usize));
    let refresh_hits_clone = Arc::clone(&refresh_hits);

    let refresh = Router::new().route(
        "/oauth/token",
        any(move |request: Request| {
            let seen_refresh_inner = Arc::clone(&seen_refresh_clone);
            let refresh_hits_inner = Arc::clone(&refresh_hits_clone);
            async move {
                *refresh_hits_inner.lock().expect("mutex should lock") += 1;
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                *seen_refresh_inner.lock().expect("mutex should lock") = Some(SeenRefreshRequest {
                    content_type: parts
                        .headers
                        .get(http::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string(),
                    body: String::from_utf8(raw_body.to_vec())
                        .expect("refresh body should be utf8"),
                });
                Json(json!({
                    "access_token": "refreshed-codex-image-access-token",
                    "refresh_token": "rt-codex-image-local-456",
                    "token_type": "Bearer",
                    "expires_in": 3600
                }))
            }
        }),
    );

    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(move |request: Request| {
            let seen_execution_runtime_inner = Arc::clone(&seen_execution_runtime_clone);
            async move {
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                let payload: serde_json::Value = serde_json::from_slice(&raw_body)
                    .expect("execution runtime payload should parse");
                *seen_execution_runtime_inner
                    .lock()
                    .expect("mutex should lock") = Some(SeenExecutionRuntimeSyncRequest {
                    trace_id: parts
                        .headers
                        .get(TRACE_ID_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string(),
                    url: payload
                        .get("url")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    authorization: payload
                        .get("headers")
                        .and_then(|value| value.get("authorization"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    headers: payload.get("headers").cloned().unwrap_or_default(),
                    body: payload
                        .get("body")
                        .and_then(|value| value.get("json_body"))
                        .cloned()
                        .unwrap_or_default(),
                    plan_stream: payload
                        .get("stream")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                });
                Json(json!({
                    "request_id": "trace-codex-image-local-123",
                    "status_code": 200,
                    "headers": {
                        "content-type": "application/json"
                    },
                    "body": {
                        "body_bytes_b64": base64::engine::general_purpose::STANDARD.encode(
                            r#"{"created":1776839946,"data":[{"b64_json":"aGVsbG8=","revised_prompt":"水墨视觉海报"}],"usage":{"input_tokens":171,"output_tokens":1372,"total_tokens":1543}}"#
                        )
                    },
                    "telemetry": {
                        "elapsed_ms": 41
                    }
                }))
            }
        }),
    );

    let client_api_key = "sk-client-codex-image-local";
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        sample_auth_snapshot("key-codex-image-client-123", "user-codex-image-client-123"),
    )]));
    let candidate_selection_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(vec![
            sample_candidate_row(),
        ]));
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider_catalog_provider()],
        vec![sample_provider_catalog_endpoint()],
        vec![sample_provider_catalog_key()],
    ));

    let (refresh_url, refresh_handle) = start_server(refresh).await;
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;
    let oauth_refresh =
        crate::provider_transport::LocalOAuthRefreshCoordinator::with_adapters_for_tests(vec![
            Arc::new(
                crate::provider_transport::oauth_refresh::GenericOAuthRefreshAdapter::default()
                    .with_token_url_for_tests("codex", format!("{refresh_url}/oauth/token")),
            ),
        ]);
    let gateway_state = build_state_with_execution_runtime_override(execution_runtime_url.clone())
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                auth_repository,
                candidate_selection_repository,
                provider_catalog_repository.clone(),
                Arc::new(InMemoryRequestCandidateRepository::default()),
                DEVELOPMENT_ENCRYPTION_KEY,
            ),
        )
        .with_oauth_refresh_coordinator_for_tests(oauth_refresh);
    let gateway = build_router_with_state(gateway_state);
    let (gateway_url, gateway_handle) = start_server(gateway).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(
            http::header::AUTHORIZATION,
            format!("Bearer {client_api_key}"),
        )
        .header(TRACE_ID_HEADER, "trace-codex-image-local-123")
        .body("{\"model\":\"gpt-image-2\",\"prompt\":\"生成一张水墨视觉海报\",\"background\":\"auto\",\"quality\":\"auto\",\"size\":\"auto\",\"n\":1,\"response_format\":\"b64_json\"}")
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let response_json: serde_json::Value = response.json().await.expect("body should parse");
    assert_eq!(response_json["created"], 1776839946);
    assert_eq!(response_json["data"][0]["b64_json"], "aGVsbG8=");
    assert_eq!(response_json["data"][0]["revised_prompt"], "水墨视觉海报");
    assert_eq!(response_json["usage"]["input_tokens"], 171);
    assert_eq!(response_json["usage"]["output_tokens"], 1372);

    let seen_refresh_request = seen_refresh
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("refresh request should be captured");
    assert_eq!(
        seen_refresh_request.content_type,
        "application/x-www-form-urlencoded"
    );
    assert!(seen_refresh_request
        .body
        .contains("grant_type=refresh_token"));
    assert!(seen_refresh_request
        .body
        .contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
    assert!(seen_refresh_request
        .body
        .contains("refresh_token=rt-codex-image-local-123"));
    assert_eq!(*refresh_hits.lock().expect("mutex should lock"), 1);

    let seen_execution_runtime_request = seen_execution_runtime
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("execution runtime sync should be captured");
    assert_eq!(
        seen_execution_runtime_request.trace_id,
        "trace-codex-image-local-123"
    );
    assert_eq!(
        seen_execution_runtime_request.url,
        "https://chatgpt.com/backend-api/codex/images/generations"
    );
    assert_eq!(
        seen_execution_runtime_request.authorization,
        "Bearer refreshed-codex-image-access-token"
    );
    assert_eq!(
        seen_execution_runtime_request.body,
        json!({
            "prompt": "生成一张水墨视觉海报",
            "background": "auto",
            "model": "gpt-image-2",
            "n": 1,
            "quality": "auto",
            "size": "auto",
            "stream": true
        })
    );
    assert_eq!(
        seen_execution_runtime_request.headers["user-agent"],
        aether_ai_formats::codex_client_user_agent()
    );
    assert_eq!(
        seen_execution_runtime_request.headers["originator"],
        "codex_cli_rs"
    );
    for header in ["x-client-request-id", "session-id", "thread-id"] {
        assert!(seen_execution_runtime_request.headers.get(header).is_none());
    }
    // 上游请求体遵循 force_stream，执行器仍同步聚合后一次返回给客户端。
    assert!(!seen_execution_runtime_request.plan_stream);

    let persisted_transport_state =
        crate::data::GatewayDataState::with_provider_transport_reader_for_tests(
            provider_catalog_repository,
            DEVELOPMENT_ENCRYPTION_KEY,
        );
    let persisted_transport = persisted_transport_state
        .read_provider_transport_snapshot(
            "provider-codex-image-local-1",
            "endpoint-codex-image-local-1",
            "key-codex-image-local-1",
        )
        .await
        .expect("provider transport should read")
        .expect("provider transport should exist");
    assert_eq!(
        persisted_transport.key.decrypted_api_key,
        "refreshed-codex-image-access-token"
    );
    assert!(persisted_transport.key.expires_at_unix_secs.is_some());

    gateway_handle.abort();
    execution_runtime_handle.abort();
    refresh_handle.abort();
}

#[test]
fn gateway_executes_codex_image_sync_with_key_model_allowlist_via_real_local_upstream() {
    run_image_sync_test(
        "gateway_executes_codex_image_sync_with_key_model_allowlist_via_real_local_upstream",
        || async {
            // 同一真实 HTTP 链覆盖套餐、号池实际 Key 与非固定图片型号。
            for (plan, pooled) in [
                (None, false),
                (Some("free"), false),
                (Some("free"), true),
                (Some("plus"), true),
                (Some("pro"), false),
                (Some("prolite"), true),
            ] {
                gateway_executes_codex_image_sync_with_key_model_allowlist_via_real_local_upstream_impl(plan, pooled).await;
            }
        },
    );
}

// 与 runtime stub 版本不同：本测试不给执行 runtime 传 override 地址（空字符串会被
// 过滤为 None），网关以进程内直连执行器对下方本机真实 HTTP 图片上游发起请求。
// Key.allowed_models 采用发现刷新补全后的持久化状态：发现列表原本仅文本模型
// gpt-5.4-mini，补全后包含 gpt-image-future-test，请求必须穿过该真实模型准入门。
async fn gateway_executes_codex_image_sync_with_key_model_allowlist_via_real_local_upstream_impl(
    plan: Option<&str>,
    pooled: bool,
) {
    #[derive(Debug, Clone)]
    struct SeenUpstreamImageRequest {
        method: String,
        path: String,
        authorization: String,
        content_type: String,
        user_agent: String,
        originator: String,
        body: serde_json::Value,
    }

    #[derive(Debug, Clone)]
    struct SeenRefreshRequest {
        content_type: String,
        body: String,
    }

    fn hash_api_key(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn sample_auth_snapshot(api_key_id: &str, user_id: &str) -> StoredAuthApiKeySnapshot {
        StoredAuthApiKeySnapshot::new(
            user_id.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "user".to_string(),
            "local".to_string(),
            true,
            false,
            Some(serde_json::json!(["openai", "codex"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-future-test"])),
            api_key_id.to_string(),
            Some("default".to_string()),
            true,
            false,
            false,
            Some(60),
            Some(5),
            Some(4_102_444_800_i64),
            Some(serde_json::json!(["openai", "codex"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-future-test"])),
        )
        .expect("auth snapshot should build")
    }

    fn sample_candidate_row() -> StoredMinimalCandidateSelectionRow {
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-codex-image-allowlist-local-1".to_string(),
            provider_name: "codex".to_string(),
            provider_type: "codex".to_string(),
            provider_priority: 10,
            provider_is_active: true,
            endpoint_id: "endpoint-codex-image-allowlist-local-1".to_string(),
            endpoint_api_format: "openai:image".to_string(),
            endpoint_api_family: Some("openai".to_string()),
            endpoint_kind: Some("image".to_string()),
            endpoint_is_active: true,
            key_id: "key-codex-image-allowlist-local-1".to_string(),
            key_name: "oauth".to_string(),
            key_auth_type: "oauth".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["openai:image".to_string()]),
            // 刷新补全后的持久化白名单：文本模型保留，gpt-image-future-test 被补进。
            key_allowed_models: Some(vec![
                "gpt-5.4-mini".to_string(),
                "gpt-image-future-test".to_string(),
            ]),
            key_capabilities: None,
            key_internal_priority: 5,
            key_global_priority_by_format: Some(serde_json::json!({"openai:image": 1})),
            routing_facts: Default::default(),
            model_id: "model-codex-image-allowlist-local-1".to_string(),
            global_model_id: "global-model-codex-image-allowlist-local-1".to_string(),
            global_model_name: "gpt-image-future-test".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gpt-image-future-test".to_string(),
            model_provider_model_mappings: Some(vec![StoredProviderModelMapping {
                name: "gpt-image-future-test".to_string(),
                priority: 1,
                api_formats: Some(vec!["openai:image".to_string()]),
                endpoint_ids: None,
                operations: None,
            }]),
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_provider_catalog_provider() -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-codex-image-allowlist-local-1".to_string(),
            "codex".to_string(),
            Some("https://chatgpt.com".to_string()),
            "codex".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(
            true,
            false,
            false,
            None,
            Some(2),
            None,
            Some(20.0),
            None,
            None,
        )
    }

    fn sample_provider_catalog_endpoint(base_url: &str) -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-codex-image-allowlist-local-1".to_string(),
            "provider-codex-image-allowlist-local-1".to_string(),
            "openai:image".to_string(),
            Some("openai".to_string()),
            Some("image".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            format!("{base_url}/backend-api/codex"),
            None,
            None,
            Some(2),
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_provider_catalog_key() -> StoredProviderCatalogKey {
        let encrypted_auth_config = encrypt_python_fernet_plaintext(
            DEVELOPMENT_ENCRYPTION_KEY,
            r#"{"provider_type":"codex","refresh_token":"rt-codex-image-allowlist-local-123"}"#,
        )
        .expect("auth config should encrypt");
        StoredProviderCatalogKey::new(
            "key-codex-image-allowlist-local-1".to_string(),
            "provider-codex-image-allowlist-local-1".to_string(),
            "oauth".to_string(),
            "oauth".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["openai:image"])),
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "__placeholder__")
                .expect("placeholder api key should encrypt"),
            Some(encrypted_auth_config),
            None,
            Some(serde_json::json!({"openai:image": 1})),
            // 持久化在 Key 上的同一份白名单，供执行期 transport 快照读取。
            Some(serde_json::json!(["gpt-5.4-mini", "gpt-image-future-test"])),
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    let seen_upstream_requests = Arc::new(Mutex::new(Vec::<SeenUpstreamImageRequest>::new()));
    let seen_upstream_requests_clone = Arc::clone(&seen_upstream_requests);
    let upstream_hits = Arc::new(Mutex::new(0usize));
    let upstream_hits_clone = Arc::clone(&upstream_hits);
    let seen_refresh = Arc::new(Mutex::new(None::<SeenRefreshRequest>));
    let seen_refresh_clone = Arc::clone(&seen_refresh);
    let refresh_hits = Arc::new(Mutex::new(0usize));
    let refresh_hits_clone = Arc::clone(&refresh_hits);

    let refresh = Router::new().route(
        "/oauth/token",
        any(move |request: Request| {
            let seen_refresh_inner = Arc::clone(&seen_refresh_clone);
            let refresh_hits_inner = Arc::clone(&refresh_hits_clone);
            async move {
                *refresh_hits_inner.lock().expect("mutex should lock") += 1;
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                *seen_refresh_inner.lock().expect("mutex should lock") = Some(SeenRefreshRequest {
                    content_type: parts
                        .headers
                        .get(http::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string(),
                    body: String::from_utf8(raw_body.to_vec())
                        .expect("refresh body should be utf8"),
                });
                Json(json!({
                    "access_token": "refreshed-codex-image-allowlist-access-token",
                    "refresh_token": "rt-codex-image-allowlist-local-456",
                    "token_type": "Bearer",
                    "expires_in": 3600
                }))
            }
        }),
    );

    let upstream = Router::new().route(
        "/backend-api/codex/images/generations",
        any(move |request: Request| {
            let seen_upstream_inner = Arc::clone(&seen_upstream_requests_clone);
            let upstream_hits_inner = Arc::clone(&upstream_hits_clone);
            async move {
                *upstream_hits_inner.lock().expect("mutex should lock") += 1;
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                let payload: serde_json::Value =
                    serde_json::from_slice(&raw_body).expect("upstream image payload should parse");
                seen_upstream_inner.lock().expect("mutex should lock").push(
                    SeenUpstreamImageRequest {
                        method: parts.method.to_string(),
                        path: parts.uri.path().to_string(),
                        authorization: parts
                            .headers
                            .get(http::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                        content_type: parts
                            .headers
                            .get(http::header::CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                        user_agent: parts
                            .headers
                            .get(http::header::USER_AGENT)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                        originator: parts
                            .headers
                            .get("originator")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                        body: payload,
                    },
                );
                Json(json!({
                    "created": 1776841203_u64,
                    "data": [{
                        "b64_json": "cmVhbC1sb2NhbC11cHN0cmVhbS1pbWFnZS1ieXRlcw==",
                        "revised_prompt": "真实本地上游图片"
                    }],
                    "usage": {"input_tokens": 171, "output_tokens": 1372, "total_tokens": 1543}
                }))
            }
        }),
    );

    let client_api_key = "sk-client-codex-image-allowlist-local";
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        sample_auth_snapshot(
            "key-codex-image-allowlist-client-123",
            "user-codex-image-allowlist-client-123",
        ),
    )]));
    let row = sample_candidate_row();
    let mut rows = vec![row.clone()];
    if pooled && plan != Some("free") {
        // 首个逻辑号池代表为 Free，必须在展开后跳过它，而不能封掉整个号池。
        let mut free_row = row;
        free_row.key_id.push_str("-free");
        free_row.key_internal_priority = 0;
        rows.insert(0, free_row);
    }
    let candidate_selection_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(rows));

    let (refresh_url, refresh_handle) = start_server(refresh).await;
    let (upstream_url, upstream_handle) = start_server(upstream).await;
    let mut provider = sample_provider_catalog_provider();
    if pooled {
        provider.config = Some(json!({"pool_advanced": {}}));
    }
    let mut key = sample_provider_catalog_key();
    key.upstream_metadata = plan.map(|plan| json!({"codex": {"plan_type": plan}}));
    let mut keys = vec![key.clone()];
    if pooled && plan != Some("free") {
        let mut free_key = key;
        free_key.id.push_str("-free");
        free_key.internal_priority = 0;
        free_key.upstream_metadata = Some(json!({"codex": {"plan_type": "free"}}));
        keys.insert(0, free_key);
    }
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![sample_provider_catalog_endpoint(&upstream_url)],
        keys,
    ));
    let request_candidates = Arc::new(InMemoryRequestCandidateRepository::default());

    let oauth_refresh =
        crate::provider_transport::LocalOAuthRefreshCoordinator::with_adapters_for_tests(vec![
            Arc::new(
                crate::provider_transport::oauth_refresh::GenericOAuthRefreshAdapter::default()
                    .with_token_url_for_tests("codex", format!("{refresh_url}/oauth/token")),
            ),
        ]);
    // 空 override：网关使用进程内直连执行器，真实 HTTP 访问本机图片上游。
    let gateway_state = build_state_with_execution_runtime_override("")
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                auth_repository,
                candidate_selection_repository,
                provider_catalog_repository.clone(),
                request_candidates.clone(),
                DEVELOPMENT_ENCRYPTION_KEY,
            ),
        )
        .with_oauth_refresh_coordinator_for_tests(oauth_refresh);
    let gateway = build_router_with_state(gateway_state);
    let (gateway_url, gateway_handle) = start_server(gateway).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(
            http::header::AUTHORIZATION,
            format!("Bearer {client_api_key}"),
        )
        .header(TRACE_ID_HEADER, "trace-codex-image-allowlist-local-123")
        .body("{\"model\":\"gpt-image-future-test\",\"prompt\":\"生成一张水墨视觉海报\",\"background\":\"auto\",\"quality\":\"high\",\"size\":\"1024x1024\",\"n\":1,\"response_format\":\"b64_json\"}")
        .send()
        .await
        .expect("request should succeed");

    if plan == Some("free") {
        let status = response.status();
        let body = response.text().await.expect("rejection body");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        use aether_data_contracts::repository::candidates::RequestCandidateReadRepository;
        let candidates = request_candidates
            .list_by_request_id("trace-codex-image-allowlist-local-123")
            .await
            .expect("candidate diagnostics");
        let diagnostics = format!("{candidates:?}");
        assert!(
            diagnostics.contains("codex_plan_image_generation_unsupported"),
            "{diagnostics}"
        );
        assert_eq!(*upstream_hits.lock().expect("hits"), 0);
        assert_eq!(*refresh_hits.lock().expect("refresh hits"), 0);
        gateway_handle.abort();
        upstream_handle.abort();
        refresh_handle.abort();
        return;
    }

    assert_eq!(response.status(), StatusCode::OK);
    let response_json: serde_json::Value = response.json().await.expect("body should parse");
    assert_eq!(response_json["created"], 1776841203);
    assert_eq!(
        response_json["data"][0]["b64_json"],
        "cmVhbC1sb2NhbC11cHN0cmVhbS1pbWFnZS1ieXRlcw=="
    );
    assert_eq!(
        response_json["data"][0]["revised_prompt"],
        "真实本地上游图片"
    );
    assert_eq!(response_json["usage"]["input_tokens"], 171);
    assert_eq!(response_json["usage"]["output_tokens"], 1372);
    assert_eq!(response_json["usage"]["total_tokens"], 1543);

    let seen_refresh_request = seen_refresh
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("refresh request should be captured");
    assert_eq!(
        seen_refresh_request.content_type,
        "application/x-www-form-urlencoded"
    );
    assert!(seen_refresh_request
        .body
        .contains("refresh_token=rt-codex-image-allowlist-local-123"));
    assert_eq!(*refresh_hits.lock().expect("mutex should lock"), 1);

    let upstream_requests = seen_upstream_requests
        .lock()
        .expect("mutex should lock")
        .clone();
    assert_eq!(*upstream_hits.lock().expect("mutex should lock"), 1);
    assert_eq!(upstream_requests.len(), 1);
    let seen_upstream_request = &upstream_requests[0];
    assert_eq!(seen_upstream_request.method, "POST");
    assert_eq!(
        seen_upstream_request.path,
        "/backend-api/codex/images/generations"
    );
    assert_eq!(
        seen_upstream_request.authorization,
        "Bearer refreshed-codex-image-allowlist-access-token"
    );
    assert_eq!(seen_upstream_request.content_type, "application/json");
    assert_eq!(
        seen_upstream_request.user_agent,
        aether_ai_formats::codex_client_user_agent()
    );
    assert_eq!(seen_upstream_request.originator, "codex_cli_rs");
    assert_eq!(
        seen_upstream_request.body,
        json!({
            "prompt": "生成一张水墨视觉海报",
            "background": "auto",
            "model": "gpt-image-future-test",
            "n": 1,
            "quality": "high",
            "size": "1024x1024"
        })
    );

    let persisted_transport_state =
        crate::data::GatewayDataState::with_provider_transport_reader_for_tests(
            provider_catalog_repository,
            DEVELOPMENT_ENCRYPTION_KEY,
        );
    let persisted_transport = persisted_transport_state
        .read_provider_transport_snapshot(
            "provider-codex-image-allowlist-local-1",
            "endpoint-codex-image-allowlist-local-1",
            "key-codex-image-allowlist-local-1",
        )
        .await
        .expect("provider transport should read")
        .expect("provider transport should exist");
    assert_eq!(
        persisted_transport.key.decrypted_api_key,
        "refreshed-codex-image-allowlist-access-token"
    );
    assert!(persisted_transport.key.expires_at_unix_secs.is_some());
    // 持久化白名单真实进入执行期 transport 快照，而不只是候选行或计划里的字符串。
    assert_eq!(
        persisted_transport.key.allowed_models,
        Some(vec![
            "gpt-5.4-mini".to_string(),
            "gpt-image-future-test".to_string(),
        ])
    );

    gateway_handle.abort();
    upstream_handle.abort();
    refresh_handle.abort();
}

#[test]
fn gateway_rejects_codex_image_sync_when_key_allowlist_excludes_image_model() {
    run_image_sync_test(
        "gateway_rejects_codex_image_sync_when_key_allowlist_excludes_image_model",
        gateway_rejects_codex_image_sync_when_key_allowlist_excludes_image_model_impl,
    );
}

// 显式模型限制仍然生效：Key 白名单只保留文本模型 gpt-image-2 未补全的旧状态时，
// gpt-image-2 请求在本地调度被拒绝，且绝不触达 OAuth 刷新或图片上游。
async fn gateway_rejects_codex_image_sync_when_key_allowlist_excludes_image_model_impl() {
    fn hash_api_key(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn sample_auth_snapshot(api_key_id: &str, user_id: &str) -> StoredAuthApiKeySnapshot {
        StoredAuthApiKeySnapshot::new(
            user_id.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "user".to_string(),
            "local".to_string(),
            true,
            false,
            Some(serde_json::json!(["openai", "codex"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
            api_key_id.to_string(),
            Some("default".to_string()),
            true,
            false,
            false,
            Some(60),
            Some(5),
            Some(4_102_444_800_i64),
            Some(serde_json::json!(["openai", "codex"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
        )
        .expect("auth snapshot should build")
    }

    fn sample_candidate_row() -> StoredMinimalCandidateSelectionRow {
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-codex-image-excluded-local-1".to_string(),
            provider_name: "codex".to_string(),
            provider_type: "codex".to_string(),
            provider_priority: 10,
            provider_is_active: true,
            endpoint_id: "endpoint-codex-image-excluded-local-1".to_string(),
            endpoint_api_format: "openai:image".to_string(),
            endpoint_api_family: Some("openai".to_string()),
            endpoint_kind: Some("image".to_string()),
            endpoint_is_active: true,
            key_id: "key-codex-image-excluded-local-1".to_string(),
            key_name: "oauth".to_string(),
            key_auth_type: "oauth".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["openai:image".to_string()]),
            // 显式白名单不含 gpt-image-2：模型准入必须拒绝，不做任何绕过。
            key_allowed_models: Some(vec!["gpt-5.4-mini".to_string()]),
            key_capabilities: None,
            key_internal_priority: 5,
            key_global_priority_by_format: Some(serde_json::json!({"openai:image": 1})),
            routing_facts: Default::default(),
            model_id: "model-codex-image-excluded-local-1".to_string(),
            global_model_id: "global-model-codex-image-excluded-local-1".to_string(),
            global_model_name: "gpt-image-2".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gpt-image-2".to_string(),
            model_provider_model_mappings: Some(vec![StoredProviderModelMapping {
                name: "gpt-image-2".to_string(),
                priority: 1,
                api_formats: Some(vec!["openai:image".to_string()]),
                endpoint_ids: None,
                operations: None,
            }]),
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_provider_catalog_provider() -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-codex-image-excluded-local-1".to_string(),
            "codex".to_string(),
            Some("https://chatgpt.com".to_string()),
            "codex".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(
            true,
            false,
            false,
            None,
            Some(2),
            None,
            Some(20.0),
            None,
            None,
        )
    }

    fn sample_provider_catalog_endpoint(base_url: &str) -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-codex-image-excluded-local-1".to_string(),
            "provider-codex-image-excluded-local-1".to_string(),
            "openai:image".to_string(),
            Some("openai".to_string()),
            Some("image".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            format!("{base_url}/backend-api/codex"),
            None,
            None,
            Some(2),
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_provider_catalog_key() -> StoredProviderCatalogKey {
        let encrypted_auth_config = encrypt_python_fernet_plaintext(
            DEVELOPMENT_ENCRYPTION_KEY,
            r#"{"provider_type":"codex","refresh_token":"rt-codex-image-excluded-local-123"}"#,
        )
        .expect("auth config should encrypt");
        StoredProviderCatalogKey::new(
            "key-codex-image-excluded-local-1".to_string(),
            "provider-codex-image-excluded-local-1".to_string(),
            "oauth".to_string(),
            "oauth".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["openai:image"])),
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "__placeholder__")
                .expect("placeholder api key should encrypt"),
            Some(encrypted_auth_config),
            None,
            Some(serde_json::json!({"openai:image": 1})),
            Some(serde_json::json!(["gpt-5.4-mini"])),
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    let upstream_hits = Arc::new(Mutex::new(0usize));
    let upstream_hits_clone = Arc::clone(&upstream_hits);
    let refresh_hits = Arc::new(Mutex::new(0usize));
    let refresh_hits_clone = Arc::clone(&refresh_hits);

    let refresh = Router::new().route(
        "/oauth/token",
        any(move || {
            let refresh_hits_inner = Arc::clone(&refresh_hits_clone);
            async move {
                *refresh_hits_inner.lock().expect("mutex should lock") += 1;
                Json(json!({
                    "access_token": "refreshed-codex-image-excluded-access-token",
                    "refresh_token": "rt-codex-image-excluded-local-456",
                    "token_type": "Bearer",
                    "expires_in": 3600
                }))
            }
        }),
    );

    let upstream = Router::new().route(
        "/backend-api/codex/images/generations",
        any(move || {
            let upstream_hits_inner = Arc::clone(&upstream_hits_clone);
            async move {
                *upstream_hits_inner.lock().expect("mutex should lock") += 1;
                Json(json!({
                    "created": 1776849999_u64,
                    "data": [{"b64_json": "c2hvdWxkLW5vdC1yZWFjaC11cHN0cmVhbQ=="}],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                }))
            }
        }),
    );

    let client_api_key = "sk-client-codex-image-excluded-local";
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        sample_auth_snapshot(
            "key-codex-image-excluded-client-123",
            "user-codex-image-excluded-client-123",
        ),
    )]));
    let candidate_selection_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(vec![
            sample_candidate_row(),
        ]));

    let (refresh_url, refresh_handle) = start_server(refresh).await;
    let (upstream_url, upstream_handle) = start_server(upstream).await;
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider_catalog_provider()],
        vec![sample_provider_catalog_endpoint(&upstream_url)],
        vec![sample_provider_catalog_key()],
    ));

    let oauth_refresh =
        crate::provider_transport::LocalOAuthRefreshCoordinator::with_adapters_for_tests(vec![
            Arc::new(
                crate::provider_transport::oauth_refresh::GenericOAuthRefreshAdapter::default()
                    .with_token_url_for_tests("codex", format!("{refresh_url}/oauth/token")),
            ),
        ]);
    let gateway_state = build_state_with_execution_runtime_override("")
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                auth_repository,
                candidate_selection_repository,
                provider_catalog_repository,
                Arc::new(InMemoryRequestCandidateRepository::default()),
                DEVELOPMENT_ENCRYPTION_KEY,
            ),
        )
        .with_oauth_refresh_coordinator_for_tests(oauth_refresh);
    let gateway = build_router_with_state(gateway_state);
    let (gateway_url, gateway_handle) = start_server(gateway).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(
            http::header::AUTHORIZATION,
            format!("Bearer {client_api_key}"),
        )
        .header(TRACE_ID_HEADER, "trace-codex-image-excluded-local-123")
        .body("{\"model\":\"gpt-image-2\",\"prompt\":\"生成一张水墨视觉海报\",\"background\":\"auto\",\"quality\":\"auto\",\"size\":\"auto\",\"n\":1,\"response_format\":\"b64_json\"}")
        .send()
        .await
        .expect("request should succeed");

    let response_status = response.status();
    let response_text = response.text().await.expect("body should read");
    assert!(
        !response_status.is_success(),
        "excluded model must be rejected locally, status={response_status}, body={response_text}"
    );
    assert!(
        !response_text.contains("b64_json"),
        "no image payload may leak for an excluded model, body={response_text}"
    );
    assert_eq!(
        *upstream_hits.lock().expect("mutex should lock"),
        0,
        "image upstream must not be called for an excluded model"
    );
    assert_eq!(
        *refresh_hits.lock().expect("mutex should lock"),
        0,
        "oauth refresh must not be called for an excluded model"
    );

    gateway_handle.abort();
    upstream_handle.abort();
    refresh_handle.abort();
}

#[test]
fn gateway_plans_chatgpt_web_image_sync_with_internal_web_executor_url() {
    run_image_sync_test(
        "gateway_plans_chatgpt_web_image_sync_with_internal_web_executor_url",
        gateway_plans_chatgpt_web_image_sync_with_internal_web_executor_url_impl,
    );
}

async fn gateway_plans_chatgpt_web_image_sync_with_internal_web_executor_url_impl() {
    #[derive(Debug, Clone)]
    struct SeenExecutionRuntimeSyncRequest {
        trace_id: String,
        url: String,
        marker: String,
        authorization: String,
        operation: String,
        model: String,
        web_model: String,
        prompt: String,
        size: String,
        ratio: String,
    }

    fn hash_api_key(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn sample_auth_snapshot(api_key_id: &str, user_id: &str) -> StoredAuthApiKeySnapshot {
        StoredAuthApiKeySnapshot::new(
            user_id.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "user".to_string(),
            "local".to_string(),
            true,
            false,
            Some(serde_json::json!(["openai", "chatgpt_web"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
            api_key_id.to_string(),
            Some("default".to_string()),
            true,
            false,
            false,
            Some(60),
            Some(5),
            Some(4_102_444_800_i64),
            Some(serde_json::json!(["openai", "chatgpt_web"])),
            Some(serde_json::json!(["openai:image"])),
            Some(serde_json::json!(["gpt-image-2"])),
        )
        .expect("auth snapshot should build")
    }

    fn sample_candidate_row() -> StoredMinimalCandidateSelectionRow {
        StoredMinimalCandidateSelectionRow {
            provider_id: "provider-chatgpt-web-image-plan-1".to_string(),
            provider_name: "ChatGPT Web".to_string(),
            provider_type: "chatgpt_web".to_string(),
            provider_priority: 10,
            provider_is_active: true,
            endpoint_id: "endpoint-chatgpt-web-image-plan-1".to_string(),
            endpoint_api_format: "openai:image".to_string(),
            endpoint_api_family: Some("openai".to_string()),
            endpoint_kind: Some("image".to_string()),
            endpoint_is_active: true,
            key_id: "key-chatgpt-web-image-plan-1".to_string(),
            key_name: "manual bearer".to_string(),
            key_auth_type: "bearer".to_string(),
            key_is_active: true,
            key_api_formats: Some(vec!["openai:image".to_string()]),
            key_allowed_models: None,
            key_capabilities: None,
            key_internal_priority: 5,
            key_global_priority_by_format: Some(serde_json::json!({"openai:image": 1})),
            routing_facts: Default::default(),
            model_id: "model-chatgpt-web-image-plan-1".to_string(),
            global_model_id: "global-model-chatgpt-web-image-plan-1".to_string(),
            global_model_name: "gpt-image-2".to_string(),
            global_model_mappings: None,
            global_model_supports_streaming: Some(true),
            model_provider_model_name: "gpt-image-2".to_string(),
            model_provider_model_mappings: Some(vec![StoredProviderModelMapping {
                name: "gpt-image-2".to_string(),
                priority: 1,
                api_formats: Some(vec!["openai:image".to_string()]),
                endpoint_ids: None,
                operations: None,
            }]),
            model_supports_streaming: Some(true),
            model_is_active: true,
            model_is_available: true,
        }
    }

    fn sample_provider_catalog_provider() -> StoredProviderCatalogProvider {
        StoredProviderCatalogProvider::new(
            "provider-chatgpt-web-image-plan-1".to_string(),
            "ChatGPT Web".to_string(),
            Some("https://chatgpt.com".to_string()),
            "chatgpt_web".to_string(),
        )
        .expect("provider should build")
        .with_transport_fields(
            true,
            false,
            false,
            None,
            Some(2),
            None,
            Some(20.0),
            None,
            None,
        )
    }

    fn sample_provider_catalog_endpoint() -> StoredProviderCatalogEndpoint {
        StoredProviderCatalogEndpoint::new(
            "endpoint-chatgpt-web-image-plan-1".to_string(),
            "provider-chatgpt-web-image-plan-1".to_string(),
            "openai:image".to_string(),
            Some("openai".to_string()),
            Some("image".to_string()),
            true,
        )
        .expect("endpoint should build")
        .with_transport_fields(
            "https://chatgpt.com".to_string(),
            None,
            None,
            Some(2),
            None,
            None,
            None,
            None,
        )
        .expect("endpoint transport should build")
    }

    fn sample_provider_catalog_key() -> StoredProviderCatalogKey {
        StoredProviderCatalogKey::new(
            "key-chatgpt-web-image-plan-1".to_string(),
            "provider-chatgpt-web-image-plan-1".to_string(),
            "manual bearer".to_string(),
            "bearer".to_string(),
            None,
            true,
        )
        .expect("key should build")
        .with_transport_fields(
            Some(serde_json::json!(["openai:image"])),
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "chatgpt-web-access-token")
                .expect("access token should encrypt"),
            None,
            None,
            Some(serde_json::json!({"openai:image": 1})),
            None,
            None,
            None,
            None,
        )
        .expect("key transport should build")
    }

    let seen_execution_runtime = Arc::new(Mutex::new(None::<SeenExecutionRuntimeSyncRequest>));
    let seen_execution_runtime_clone = Arc::clone(&seen_execution_runtime);
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(move |request: Request| {
            let seen_execution_runtime_inner = Arc::clone(&seen_execution_runtime_clone);
            async move {
                let (parts, body) = request.into_parts();
                let raw_body = to_bytes(body, usize::MAX).await.expect("body should read");
                let payload: serde_json::Value = serde_json::from_slice(&raw_body)
                    .expect("execution runtime payload should parse");
                let body = payload
                    .get("body")
                    .and_then(|value| value.get("json_body"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                *seen_execution_runtime_inner
                    .lock()
                    .expect("mutex should lock") = Some(SeenExecutionRuntimeSyncRequest {
                    trace_id: parts
                        .headers
                        .get(TRACE_ID_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string(),
                    url: payload
                        .get("url")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    marker: payload
                        .get("headers")
                        .and_then(|value| value.get("x-aether-chatgpt-web-image"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    authorization: payload
                        .get("headers")
                        .and_then(|value| value.get("authorization"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    operation: body
                        .get("operation")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    model: body
                        .get("model")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    web_model: body
                        .get("web_model")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    prompt: body
                        .get("prompt")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    size: body
                        .get("size")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    ratio: body
                        .get("ratio")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string(),
                });
                Json(json!({
                    "request_id": "trace-chatgpt-web-image-plan-123",
                    "status_code": 200,
                    "headers": {
                        "content-type": "text/event-stream"
                    },
                    "body": {
                        "body_bytes_b64": base64::engine::general_purpose::STANDARD.encode(
                            concat!(
                                "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"ig_chatgpt_web_123\",\"type\":\"image_generation_call\",\"output_format\":\"png\",\"result\":\"aGVsbG8=\"}}\n\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_chatgpt_web_123\",\"object\":\"response\",\"model\":\"gpt-image-2\",\"status\":\"completed\",\"output\":[]}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        )
                    },
                    "telemetry": {
                        "elapsed_ms": 41
                    }
                }))
            }
        }),
    );

    let client_api_key = "sk-client-chatgpt-web-image-plan";
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        sample_auth_snapshot(
            "key-chatgpt-web-image-client-123",
            "user-chatgpt-web-image-client-123",
        ),
    )]));
    let candidate_selection_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(vec![
            sample_candidate_row(),
        ]));
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider_catalog_provider()],
        vec![sample_provider_catalog_endpoint()],
        vec![sample_provider_catalog_key()],
    ));

    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;
    let gateway_state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(
            crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
                auth_repository,
                candidate_selection_repository,
                provider_catalog_repository,
                Arc::new(InMemoryRequestCandidateRepository::default()),
                DEVELOPMENT_ENCRYPTION_KEY,
            ),
        );
    let gateway = build_router_with_state(gateway_state);
    let (gateway_url, gateway_handle) = start_server(gateway).await;

    let response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(
            http::header::AUTHORIZATION,
            format!("Bearer {client_api_key}"),
        )
        .header(TRACE_ID_HEADER, "trace-chatgpt-web-image-plan-123")
        .body("{\"model\":\"gpt-image-2\",\"prompt\":\"生成一张测试图\",\"size\":\"1024x1024\",\"response_format\":\"b64_json\"}")
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    let response_json: serde_json::Value = response.json().await.expect("body should parse");
    assert_eq!(response_json["data"][0]["b64_json"], "aGVsbG8=");

    let seen_execution_runtime_request = seen_execution_runtime
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("execution runtime sync should be captured");
    assert_eq!(
        seen_execution_runtime_request.trace_id,
        "trace-chatgpt-web-image-plan-123"
    );
    assert_eq!(
        seen_execution_runtime_request.url,
        "https://chatgpt.com/__aether/chatgpt-web-image"
    );
    assert!(!seen_execution_runtime_request.url.contains("/v1/responses"));
    assert_eq!(seen_execution_runtime_request.marker, "1");
    assert_eq!(
        seen_execution_runtime_request.authorization,
        "Bearer chatgpt-web-access-token"
    );
    assert_eq!(seen_execution_runtime_request.operation, "generate");
    assert_eq!(seen_execution_runtime_request.model, "gpt-image-2");
    assert_eq!(seen_execution_runtime_request.web_model, "gpt-5-5-thinking");
    assert_eq!(seen_execution_runtime_request.prompt, "生成一张测试图");
    assert_eq!(seen_execution_runtime_request.size, "1024x1024");
    assert_eq!(seen_execution_runtime_request.ratio, "1:1");

    gateway_handle.abort();
    execution_runtime_handle.abort();
}

/// 号池所有成员因并发上限跳过时，即使图片规划禁用运行态缺失诊断，也必须从
/// `pool_group_exhaustion.skip_reason_counts` 推导出纯容量 429；混入非容量成员跳过时回退 503。
#[test]
fn gateway_image_sync_pool_capacity_exhaustion_returns_429_and_mixed_pool_returns_503() {
    run_image_sync_test(
        "gateway_image_sync_pool_capacity_exhaustion_returns_429_and_mixed_pool_returns_503",
        || async {
            assert_image_sync_pool_exhaustion_status(false).await;
            assert_image_sync_pool_exhaustion_status(true).await;
        },
    );
}

async fn assert_image_sync_pool_exhaustion_status(include_incompatible_sibling: bool) {
    use aether_data_contracts::repository::candidate_selection::StoredMinimalCandidateRoutingFacts;
    use aether_data_contracts::repository::candidates::{
        RequestCandidateReadRepository, RequestCandidateStatus, StoredRequestCandidate,
    };

    use crate::tests::usage::{
        hash_api_key, sample_local_openai_auth_snapshot, sample_local_openai_candidate_row,
        sample_local_openai_endpoint, sample_local_openai_key, sample_local_openai_provider,
    };

    let upstream_hits = Arc::new(Mutex::new(0usize));
    let upstream_hits_for_handler = Arc::clone(&upstream_hits);
    let upstream = Router::new().fallback(any(move || {
        let upstream_hits = Arc::clone(&upstream_hits_for_handler);
        async move {
            *upstream_hits.lock().expect("mutex should lock") += 1;
            StatusCode::IM_A_TEAPOT
        }
    }));
    let (upstream_url, upstream_handle) = start_server(upstream).await;

    let client_api_key = "sk-client-image-pool-capacity";
    let trace_id = if include_incompatible_sibling {
        "trace-image-pool-capacity-mixed"
    } else {
        "trace-image-pool-capacity-only"
    };
    let mut auth = sample_local_openai_auth_snapshot("image-pool-client-key", "image-pool-user");
    auth.api_key_concurrent_limit = None;
    auth.user_allowed_providers = Some(vec!["openai".to_string()]);
    auth.api_key_allowed_providers = auth.user_allowed_providers.clone();
    auth.user_allowed_api_formats = Some(vec!["openai:image".to_string()]);
    auth.api_key_allowed_api_formats = auth.user_allowed_api_formats.clone();
    auth.user_allowed_models = Some(vec!["gpt-image-2".to_string()]);
    auth.api_key_allowed_models = auth.user_allowed_models.clone();
    let auth_repository = Arc::new(InMemoryAuthApiKeySnapshotRepository::seed(vec![(
        Some(hash_api_key(client_api_key)),
        auth,
    )]));

    let mut provider = sample_local_openai_provider();
    provider.config = Some(json!({"pool_advanced": {}}));
    let provider_id = provider.id.clone();
    let mut endpoint = sample_local_openai_endpoint();
    endpoint.api_format = "openai:image".to_string();
    endpoint.endpoint_kind = Some("image".to_string());
    endpoint.base_url = format!("{upstream_url}/v1");
    let endpoint_id = endpoint.id.clone();

    let build_pool_member = |key_id: &str,
                             internal_priority: i32,
                             allowed_models: Option<Vec<String>>|
     -> (StoredProviderCatalogKey, StoredMinimalCandidateSelectionRow) {
        let mut key = sample_local_openai_key();
        key.id = key_id.to_string();
        key.name = key_id.to_string();
        key.internal_priority = internal_priority;
        key.concurrent_limit = Some(1);
        key.api_formats = Some(json!(["openai:image"]));
        key.global_priority_by_format = Some(json!({"openai:image": 1}));
        key.allowed_models = allowed_models.as_ref().map(|models| json!(models));
        key.encrypted_api_key = Some(
            encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, &format!("sk-{key_id}"))
                .expect("api key should encrypt"),
        );

        let mut row = sample_local_openai_candidate_row();
        row.endpoint_api_format = "openai:image".to_string();
        row.endpoint_kind = Some("image".to_string());
        row.key_id = key_id.to_string();
        row.key_name = key_id.to_string();
        row.key_internal_priority = internal_priority;
        row.key_api_formats = Some(vec!["openai:image".to_string()]);
        row.key_allowed_models = allowed_models;
        row.key_global_priority_by_format = Some(json!({"openai:image": 1}));
        row.routing_facts = StoredMinimalCandidateRoutingFacts {
            provider_pool_enabled: true,
            ..Default::default()
        };
        row.global_model_name = "gpt-image-2".to_string();
        row.model_provider_model_name = "gpt-image-2".to_string();
        row.model_provider_model_mappings = None;
        (key, row)
    };

    let (key_1, row_1) = build_pool_member("key-image-pool-1", 0, None);
    let (key_2, row_2) = build_pool_member("key-image-pool-2", 1, None);
    let mut keys = vec![key_1, key_2];
    let mut rows = vec![row_1, row_2];
    if include_incompatible_sibling {
        let (key_3, row_3) = build_pool_member(
            "key-image-pool-3",
            2,
            Some(vec!["other-image-model".to_string()]),
        );
        keys.push(key_3);
        rows.push(row_3);
    }

    let now_unix_ms =
        i64::try_from(crate::clock::current_unix_ms()).expect("timestamp should fit i64");
    let inflight_candidate = |key_id: &str| {
        StoredRequestCandidate::new(
            format!("cand-inflight-{key_id}"),
            format!("req-inflight-{key_id}"),
            Some("user-inflight".to_string()),
            Some("api-key-inflight".to_string()),
            None,
            None,
            0,
            0,
            Some(provider_id.clone()),
            Some(endpoint_id.clone()),
            Some(key_id.to_string()),
            RequestCandidateStatus::Pending,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            now_unix_ms,
            Some(now_unix_ms),
            None,
        )
        .expect("inflight candidate should build")
    };
    let request_candidates = Arc::new(InMemoryRequestCandidateRepository::seed([
        inflight_candidate("key-image-pool-1"),
        inflight_candidate("key-image-pool-2"),
    ]));
    let candidate_repository =
        Arc::new(InMemoryMinimalCandidateSelectionReadRepository::seed(rows));
    let provider_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![endpoint],
        keys,
    ));
    let state = build_state_with_execution_runtime_override("").with_data_state_for_tests(
        crate::data::GatewayDataState::with_auth_candidate_selection_provider_catalog_and_request_candidate_repository_for_tests(
            auth_repository,
            candidate_repository,
            provider_repository,
            Arc::clone(&request_candidates),
            DEVELOPMENT_ENCRYPTION_KEY,
        ),
    );
    let (gateway_url, gateway_handle) = start_server(build_router_with_state(state)).await;

    let mut response = reqwest::Client::new()
        .post(format!("{gateway_url}/v1/images/generations"))
        .bearer_auth(client_api_key)
        .header(TRACE_ID_HEADER, trace_id)
        .json(&json!({
            "model": "gpt-image-2",
            "prompt": "a blue square",
            "n": 1,
            "size": "1024x1024"
        }))
        .send()
        .await
        .expect("image request should complete");
    let status = response.status();
    let mut body_bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.expect("error chunk should read") {
        assert!(body_bytes.len() + chunk.len() <= 64 * 1024);
        body_bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(body_bytes).expect("error body should be utf-8");

    assert_eq!(*upstream_hits.lock().expect("mutex should lock"), 0);
    let candidates = request_candidates
        .list_by_request_id(trace_id)
        .await
        .expect("candidates should read");
    assert!(
        !candidates.is_empty(),
        "exhausted image pool must persist group summary diagnostics: {candidates:#?}"
    );
    let expected_counts = if include_incompatible_sibling {
        json!({
            "provider_key_concurrency_limit_reached": 2,
            "key_model_disabled": 1,
        })
    } else {
        json!({
            "provider_key_concurrency_limit_reached": 2,
        })
    };
    for summary in &candidates {
        assert_eq!(summary.status, RequestCandidateStatus::Skipped);
        assert_eq!(summary.key_id, None);
        assert_eq!(summary.skip_reason.as_deref(), Some("pool_group_exhausted"));
        assert_eq!(
            summary
                .extra_data
                .as_ref()
                .and_then(|value| value.get("pool_group_exhaustion"))
                .and_then(|value| value.get("skip_reason_counts")),
            Some(&expected_counts)
        );
    }

    if include_incompatible_sibling {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    } else {
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }

    gateway_handle.abort();
    upstream_handle.abort();
}

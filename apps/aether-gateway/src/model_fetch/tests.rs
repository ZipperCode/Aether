use std::sync::{Arc, Mutex};
use std::time::Duration;

use aether_contracts::ExecutionPlan;
use aether_crypto::{encrypt_python_fernet_plaintext, DEVELOPMENT_ENCRYPTION_KEY};
use aether_data::repository::global_models::InMemoryGlobalModelReadRepository;
use aether_data::repository::provider_catalog::InMemoryProviderCatalogReadRepository;
use aether_data_contracts::repository::global_models::{
    AdminGlobalModelListQuery, AdminProviderModelListQuery, GlobalModelReadRepository,
    GlobalModelWriteRepository, StoredAdminGlobalModel, StoredAdminProviderModel,
    StoredModelEndpointBinding,
};
use aether_data_contracts::repository::provider_catalog::{
    ProviderCatalogReadRepository, StoredProviderCatalogEndpoint, StoredProviderCatalogKey,
    StoredProviderCatalogProvider,
};
use axum::routing::any;
use axum::{extract::Request, Json, Router};
use serde_json::json;

use super::{
    perform_model_fetch_for_key, perform_model_fetch_once, sync_global_model_provider_associations,
    ModelFetchRunSummary,
};
use crate::AppState;

async fn start_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = crate::test_support::bind_loopback_listener()
        .await
        .expect("listener should bind");
    let addr = listener.local_addr().expect("local addr should resolve");
    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("server should run");
    });
    (format!("http://{addr}"), handle)
}

fn build_state_with_execution_runtime_override(
    execution_runtime_override_base_url: impl Into<String>,
) -> AppState {
    AppState::new()
        .expect("gateway should build")
        .with_execution_runtime_override_base_url(execution_runtime_override_base_url)
}

fn sample_provider(provider_id: &str) -> StoredProviderCatalogProvider {
    StoredProviderCatalogProvider::new(
        provider_id.to_string(),
        "openai".to_string(),
        Some("https://example.com".to_string()),
        "custom".to_string(),
    )
    .expect("provider should build")
    .with_transport_fields(true, false, true, None, None, None, None, None, None)
}

fn sample_endpoint(
    provider_id: &str,
    endpoint_id: &str,
    base_url: &str,
) -> StoredProviderCatalogEndpoint {
    StoredProviderCatalogEndpoint::new(
        endpoint_id.to_string(),
        provider_id.to_string(),
        "openai:chat".to_string(),
        Some("openai".to_string()),
        Some("chat".to_string()),
        true,
    )
    .expect("endpoint should build")
    .with_transport_fields(
        base_url.to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("endpoint transport should build")
}

fn sample_key(provider_id: &str, key_id: &str) -> StoredProviderCatalogKey {
    let mut key = StoredProviderCatalogKey::new(
        key_id.to_string(),
        provider_id.to_string(),
        "primary".to_string(),
        "api_key".to_string(),
        None,
        true,
    )
    .expect("key should build")
    .with_transport_fields(
        Some(json!(["openai:chat"])),
        encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "live-secret-api-key")
            .expect("api key should encrypt"),
        None,
        None,
        None,
        Some(json!(["gpt-4.1"])),
        None,
        None,
        None,
    )
    .expect("key transport should build");
    key.auto_fetch_models = true;
    key.locked_models = Some(json!(["locked-model"]));
    key.model_include_patterns = Some(json!(["gpt-*"]));
    key.model_exclude_patterns = Some(json!(["gpt-beta"]));
    key
}

fn sample_global_model(id: &str, name: &str, mappings: &[&str]) -> StoredAdminGlobalModel {
    StoredAdminGlobalModel::new(
        id.to_string(),
        name.to_string(),
        name.to_string(),
        true,
        None,
        None,
        None,
        Some(json!({ "model_mappings": mappings })),
        0,
        0,
        0,
        Some(1_711_000_000),
        Some(1_711_000_000),
    )
    .expect("global model should build")
}

fn sample_provider_model(
    id: &str,
    provider_id: &str,
    global_model_id: &str,
    provider_model_name: &str,
    global_model_name: &str,
    mappings: &[&str],
) -> StoredAdminProviderModel {
    StoredAdminProviderModel::new(
        id.to_string(),
        provider_id.to_string(),
        global_model_id.to_string(),
        provider_model_name.to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        true,
        None,
        Some(1_711_000_000),
        Some(1_711_000_000),
        Some(global_model_name.to_string()),
        Some(global_model_name.to_string()),
        None,
        None,
        None,
        Some(json!({ "model_mappings": mappings })),
    )
    .expect("provider model should build")
}

struct TestEnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl Drop for TestEnvVarGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.as_deref() {
            std::env::set_var(self.key, previous);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn set_test_env_var(key: &'static str, value: &str) -> TestEnvVarGuard {
    let previous = std::env::var(key).ok();
    std::env::set_var(key, value);
    TestEnvVarGuard { key, previous }
}

#[tokio::test]
async fn gateway_model_fetch_updates_key_and_syncs_provider_model_whitelist_associations() {
    let seen_execution_runtime_plan = Arc::new(Mutex::new(None::<ExecutionPlan>));
    let seen_execution_runtime_plan_clone = Arc::clone(&seen_execution_runtime_plan);
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(move |Json(plan): Json<ExecutionPlan>| {
            let seen_execution_runtime_plan = Arc::clone(&seen_execution_runtime_plan_clone);
            async move {
                *seen_execution_runtime_plan
                    .lock()
                    .expect("mutex should lock") = Some(plan);
                Json(json!({
                    "request_id": "req-model-fetch-key-1",
                    "status_code": 200,
                    "headers": {
                        "content-type": "application/json"
                    },
                    "body": {
                        "json_body": {
                            "data": [
                                {"id": "gpt-5"},
                                {"id": "gpt-beta"},
                                {"id": "other-model"}
                            ]
                        }
                    }
                }))
            }
        }),
    );
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider("provider-openai")],
        vec![sample_endpoint(
            "provider-openai",
            "endpoint-openai",
            "https://api.openai.example",
        )],
        vec![sample_key("provider-openai", "key-openai")],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![
                sample_global_model("global-model-gpt5", "gpt-5", &[]),
                sample_global_model("global-model-gpt4", "gpt-4.1", &["gpt-4\\.1"]),
            ])
            .with_admin_provider_models(vec![sample_provider_model(
                "provider-model-gpt4",
                "provider-openai",
                "global-model-gpt4",
                "gpt-4.1",
                "gpt-4.1",
                &["gpt-4\\.1"],
            )])
            .with_endpoint_provider_ids([("endpoint-openai", "provider-openai")]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("model fetch should succeed");
    assert_eq!(
        summary,
        ModelFetchRunSummary {
            attempted: 1,
            succeeded: 1,
            failed: 0,
            skipped: 0,
        }
    );

    let seen_plan = seen_execution_runtime_plan
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("execution runtime plan should be captured");
    assert_eq!(seen_plan.method, "GET");
    assert_eq!(seen_plan.url, "https://api.openai.example/models");
    assert_eq!(
        seen_plan.headers.get("authorization").map(String::as_str),
        Some("Bearer live-secret-api-key")
    );

    let updated_key = provider_catalog_repository
        .list_keys_by_ids(&["key-openai".to_string()])
        .await
        .expect("keys should load")
        .into_iter()
        .next()
        .expect("updated key should exist");
    assert_eq!(
        updated_key.allowed_models,
        Some(json!(["gpt-5", "locked-model"]))
    );
    assert_eq!(updated_key.last_models_fetch_error, None);
    assert!(updated_key.last_models_fetch_at_unix_secs.is_some());

    let provider_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-openai".to_string(),
            is_active: None,
            offset: 0,
            limit: 10_000,
        })
        .await
        .expect("provider models should load");
    let mut provider_model_names = provider_models
        .iter()
        .map(|model| model.provider_model_name.as_str())
        .collect::<Vec<_>>();
    provider_model_names.sort_unstable();
    assert_eq!(provider_model_names, vec!["gpt-4.1", "gpt-5"]);
    assert!(provider_models
        .iter()
        .any(|model| model.provider_model_name == "gpt-4.1" && !model.is_available));
    assert!(provider_models
        .iter()
        .any(|model| model.provider_model_name == "gpt-5" && model.is_available));

    execution_runtime_handle.abort();
}

#[tokio::test]
async fn codex_preset_model_fetch_associates_the_api_supported_review_model() {
    let provider = StoredProviderCatalogProvider::new(
        "provider-codex".to_string(),
        "codex".to_string(),
        Some("https://chatgpt.com".to_string()),
        "codex".to_string(),
    )
    .expect("provider should build")
    .with_transport_fields(true, false, true, None, None, None, None, None, None);
    let mut key = sample_key("provider-codex", "key-codex");
    key.locked_models = None;
    key.model_include_patterns = None;
    key.model_exclude_patterns = None;
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        Vec::new(),
        vec![key],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new()).with_admin_global_models(vec![
            sample_global_model(
                "global-model-codex-auto-review",
                "codex-auto-review",
                &["codex-auto-review"],
            ),
        ]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("Codex preset model fetch should succeed");
    assert_eq!(
        summary,
        ModelFetchRunSummary {
            attempted: 1,
            succeeded: 1,
            failed: 0,
            skipped: 0,
        }
    );

    let updated_key = provider_catalog_repository
        .list_keys_by_ids(&["key-codex".to_string()])
        .await
        .expect("keys should load")
        .into_iter()
        .next()
        .expect("updated key should exist");
    assert!(updated_key
        .allowed_models
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .is_some_and(|models| models.iter().any(|model| model == "codex-auto-review")));
    assert!(updated_key
        .upstream_metadata
        .as_ref()
        .is_some_and(|metadata| {
            metadata["codex_models"]["cards"]["codex-auto-review"]["supported_in_api"] == true
        }));

    let provider_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-codex".to_string(),
            is_active: None,
            offset: 0,
            limit: 10_000,
        })
        .await
        .expect("provider models should load");
    assert!(provider_models.iter().any(|model| {
        model.provider_model_name == "codex-auto-review"
            && model.global_model_id == "global-model-codex-auto-review"
    }));
}

#[tokio::test]
async fn gateway_model_fetch_updates_key_and_syncs_provider_model_whitelist_associations_without_execution_runtime_override(
) {
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SeenUpstreamRequest {
        method: String,
        authorization: String,
    }

    let seen_upstream = Arc::new(Mutex::new(None::<SeenUpstreamRequest>));
    let seen_upstream_clone = Arc::clone(&seen_upstream);
    let upstream = Router::new().route(
        "/models",
        any(move |request: Request| {
            let seen_upstream_inner = Arc::clone(&seen_upstream_clone);
            async move {
                let authorization = request
                    .headers()
                    .get(http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                *seen_upstream_inner.lock().expect("mutex should lock") =
                    Some(SeenUpstreamRequest {
                        method: request.method().as_str().to_string(),
                        authorization,
                    });
                Json(json!({
                    "data": [
                        {"id": "gpt-5"},
                        {"id": "gpt-beta"},
                        {"id": "other-model"}
                    ]
                }))
            }
        }),
    );
    let (upstream_url, upstream_handle) = start_server(upstream).await;

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider("provider-openai")],
        vec![sample_endpoint(
            "provider-openai",
            "endpoint-openai",
            &upstream_url,
        )],
        vec![sample_key("provider-openai", "key-openai")],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![
                sample_global_model("global-model-gpt5", "gpt-5", &["gpt-5"]),
                sample_global_model("global-model-gpt4", "gpt-4.1", &["gpt-4\\.1"]),
            ])
            .with_admin_provider_models(vec![sample_provider_model(
                "provider-model-gpt4",
                "provider-openai",
                "global-model-gpt4",
                "gpt-4.1",
                "gpt-4.1",
                &["gpt-4\\.1"],
            )])
            .with_endpoint_provider_ids([("endpoint-openai", "provider-openai")]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = AppState::new()
        .expect("state should build")
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("model fetch should succeed");
    assert_eq!(
        summary,
        ModelFetchRunSummary {
            attempted: 1,
            succeeded: 1,
            failed: 0,
            skipped: 0,
        }
    );

    assert_eq!(
        seen_upstream.lock().expect("mutex should lock").clone(),
        Some(SeenUpstreamRequest {
            method: "GET".to_string(),
            authorization: "Bearer live-secret-api-key".to_string(),
        })
    );

    let updated_key = provider_catalog_repository
        .list_keys_by_ids(&["key-openai".to_string()])
        .await
        .expect("keys should load")
        .into_iter()
        .next()
        .expect("updated key should exist");
    assert_eq!(
        updated_key.allowed_models,
        Some(json!(["gpt-5", "locked-model"]))
    );
    assert_eq!(updated_key.last_models_fetch_error, None);
    assert!(updated_key.last_models_fetch_at_unix_secs.is_some());

    upstream_handle.abort();
}

#[tokio::test]
async fn gateway_background_model_fetch_updates_key_and_syncs_provider_model_whitelist_associations(
) {
    let _startup_enabled = set_test_env_var("MODEL_FETCH_STARTUP_ENABLED", "true");
    let _startup_delay = set_test_env_var("MODEL_FETCH_STARTUP_DELAY_SECONDS", "0");

    let seen_execution_runtime_plan = Arc::new(Mutex::new(None::<ExecutionPlan>));
    let seen_execution_runtime_plan_clone = Arc::clone(&seen_execution_runtime_plan);
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(move |Json(plan): Json<ExecutionPlan>| {
            let seen_execution_runtime_plan = Arc::clone(&seen_execution_runtime_plan_clone);
            async move {
                *seen_execution_runtime_plan
                    .lock()
                    .expect("mutex should lock") = Some(plan);
                Json(json!({
                    "request_id": "req-model-fetch-key-1",
                    "status_code": 200,
                    "headers": {
                        "content-type": "application/json"
                    },
                    "body": {
                        "json_body": {
                            "data": [
                                {"id": "gpt-5"},
                                {"id": "gpt-beta"},
                                {"id": "other-model"}
                            ]
                        }
                    }
                }))
            }
        }),
    );
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![sample_provider("provider-openai")],
        vec![sample_endpoint(
            "provider-openai",
            "endpoint-openai",
            "https://api.openai.example",
        )],
        vec![sample_key("provider-openai", "key-openai")],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![
                sample_global_model("global-model-gpt5", "gpt-5", &["gpt-5"]),
                sample_global_model("global-model-gpt4", "gpt-4.1", &["gpt-4\\.1"]),
            ])
            .with_admin_provider_models(vec![sample_provider_model(
                "provider-model-gpt4",
                "provider-openai",
                "global-model-gpt4",
                "gpt-4.1",
                "gpt-4.1",
                &["gpt-4\\.1"],
            )])
            .with_endpoint_provider_ids([("endpoint-openai", "provider-openai")]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let gateway_state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(data_state);

    let background_tasks = gateway_state.spawn_background_tasks();
    assert!(
        !background_tasks.is_empty(),
        "model fetch worker should spawn"
    );

    let updated_key = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let updated_key = provider_catalog_repository
                .list_keys_by_ids(&["key-openai".to_string()])
                .await
                .expect("keys should load")
                .into_iter()
                .next()
                .expect("updated key should exist");
            if updated_key.last_models_fetch_at_unix_secs.is_some() {
                break updated_key;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background worker should fetch models on startup");

    assert_eq!(
        updated_key.allowed_models,
        Some(json!(["gpt-5", "locked-model"]))
    );
    assert_eq!(updated_key.last_models_fetch_error, None);

    let provider_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-openai".to_string(),
            is_active: None,
            offset: 0,
            limit: 10_000,
        })
        .await
        .expect("provider models should load");
    let mut provider_model_names = provider_models
        .iter()
        .map(|model| model.provider_model_name.as_str())
        .collect::<Vec<_>>();
    provider_model_names.sort_unstable();
    assert_eq!(provider_model_names, vec!["gpt-4.1", "gpt-5"]);
    assert!(provider_models
        .iter()
        .any(|model| model.provider_model_name == "gpt-4.1" && !model.is_available));
    assert!(provider_models
        .iter()
        .any(|model| model.provider_model_name == "gpt-5" && model.is_available));

    let seen_plan = seen_execution_runtime_plan
        .lock()
        .expect("mutex should lock")
        .clone()
        .expect("execution runtime plan should be captured");
    assert_eq!(seen_plan.url, "https://api.openai.example/models");

    background_tasks.shutdown().await;
    execution_runtime_handle.abort();
}

/// Codex 专用 Endpoint fixture：api_format 可为 openai:responses / openai:image。
fn codex_image_sample_endpoint(
    endpoint_id: &str,
    provider_id: &str,
    api_format: &str,
    base_url: &str,
) -> StoredProviderCatalogEndpoint {
    StoredProviderCatalogEndpoint::new(
        endpoint_id.to_string(),
        provider_id.to_string(),
        api_format.to_string(),
        None,
        None,
        true,
    )
    .expect("codex endpoint should build")
    .with_transport_fields(
        base_url.to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("codex endpoint transport should build")
}

fn codex_image_sample_provider(provider_id: &str) -> StoredProviderCatalogProvider {
    StoredProviderCatalogProvider::new(
        provider_id.to_string(),
        "codex".to_string(),
        Some("https://chatgpt.com".to_string()),
        "codex".to_string(),
    )
    .expect("codex provider should build")
    .with_transport_fields(true, false, true, None, None, None, None, None, None)
}

/// Codex 专用 Key fixture：api_formats 与旧白名单显式指定。
fn codex_image_sample_key(
    key_id: &str,
    provider_id: &str,
    api_formats: &[&str],
    allowed_models: Option<Vec<&str>>,
) -> StoredProviderCatalogKey {
    let mut key = StoredProviderCatalogKey::new(
        key_id.to_string(),
        provider_id.to_string(),
        "primary".to_string(),
        "api_key".to_string(),
        None,
        true,
    )
    .expect("codex key should build")
    .with_transport_fields(
        Some(json!(api_formats)),
        encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, "live-secret-api-key")
            .expect("api key should encrypt"),
        None,
        None,
        None,
        allowed_models.map(|models| json!(models)),
        None,
        None,
        None,
    )
    .expect("codex key transport should build");
    key.auto_fetch_models = true;
    key
}

/// 断言 Provider 模型的 Endpoint 绑定集合与来源。
async fn assert_codex_image_model_bindings(
    global_model_repository: &Arc<InMemoryGlobalModelReadRepository>,
    model_id: &str,
    expected_endpoint_ids: &[&str],
) {
    let bindings = global_model_repository
        .list_model_endpoint_bindings(&[model_id.to_string()])
        .await
        .expect("bindings should load");
    assert_eq!(
        bindings
            .iter()
            .map(|binding| binding.endpoint_id.as_str())
            .collect::<Vec<_>>(),
        expected_endpoint_ids
    );
    assert!(bindings
        .iter()
        .all(|binding| binding.source == "discovered"));
}

#[tokio::test]
/// 文本目录强制刷新必须修复旧白名单（缺 gpt-image-2），恢复既有 image ProviderModel
/// 可用性并绑定图片 Endpoint；原生 codex_models 元数据不得写入本地补全卡。
async fn codex_image_model_fetch_repairs_legacy_whitelist_and_restores_image_model_availability() {
    let upstream = Router::new().route(
        "/backend-api/codex/models",
        any(|| async {
            Json(json!({
                "models": [
                    {
                        "slug": "gpt-5.4-codex",
                        "family": "gpt-5.4",
                        "display_name": "GPT-5.4 Codex",
                        "supports_search_tool": true
                    },
                    {"slug": "gpt-6-astra", "supports_search_tool": false}
                ]
            }))
        }),
    );
    let (upstream_url, upstream_handle) = start_server(upstream).await;
    let base_url = format!("{}/backend-api/codex", upstream_url.trim_end_matches('/'));
    let provider = codex_image_sample_provider("provider-codex-image");
    let endpoints = vec![
        codex_image_sample_endpoint(
            "endpoint-codex-responses",
            "provider-codex-image",
            "openai:responses",
            &base_url,
        ),
        codex_image_sample_endpoint(
            "endpoint-codex-image",
            "provider-codex-image",
            "openai:image",
            &base_url,
        ),
        codex_image_sample_endpoint(
            "endpoint-codex-search",
            "provider-codex-image",
            "openai:search",
            &base_url,
        ),
        codex_image_sample_endpoint(
            "endpoint-codex-compact",
            "provider-codex-image",
            "openai:responses:compact",
            &base_url,
        ),
        codex_image_sample_endpoint(
            "endpoint-codex-live",
            "provider-codex-image",
            "codex:live",
            &base_url,
        ),
    ];
    // 旧白名单：上次文本目录刷新写入的结果，缺 gpt-image-next-release。
    let key = codex_image_sample_key(
        "key-codex-image",
        "provider-codex-image",
        &["openai:responses", "openai:image"],
        Some(vec!["gpt-5.4-codex"]),
    );
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        endpoints,
        vec![key],
    ));
    let mut legacy_image_model = sample_provider_model(
        "provider-model-image",
        "provider-codex-image",
        "global-model-image",
        "gpt-image-next-release",
        "gpt-image-next-release",
        &["gpt-image-next-release"],
    );
    // 上一次 availability reconcile 因旧白名单缺失把图片模型标记为不可用。
    legacy_image_model.is_available = false;
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![
                sample_global_model(
                    "global-model-image",
                    "gpt-image-next-release",
                    &["gpt-image-next-release"],
                ),
                sample_global_model("global-model-codex", "gpt-5.4-codex", &["gpt-5.4-codex"]),
                sample_global_model("global-model-astra", "gpt-6-astra", &["gpt-6-astra"]),
            ])
            .with_admin_provider_models(vec![
                legacy_image_model,
                sample_provider_model(
                    "provider-model-text",
                    "provider-codex-image",
                    "global-model-codex",
                    "gpt-5.4-codex",
                    "gpt-5.4-codex",
                    &["gpt-5.4-codex"],
                ),
            ])
            .with_model_endpoint_bindings([
                StoredModelEndpointBinding::new(
                    "provider-model-image".to_string(),
                    "endpoint-codex-image".to_string(),
                    "discovered".to_string(),
                    true,
                    None,
                    None,
                )
                .expect("image binding should build"),
                StoredModelEndpointBinding::new(
                    "provider-model-text".to_string(),
                    "endpoint-codex-search".to_string(),
                    "manual".to_string(),
                    false,
                    None,
                    None,
                )
                .expect("manual disabled search binding"),
                StoredModelEndpointBinding::new(
                    "provider-model-text".to_string(),
                    "endpoint-codex-image".to_string(),
                    "manual".to_string(),
                    true,
                    None,
                    None,
                )
                .expect("legacy text image binding"),
            ])
            .with_endpoint_provider_ids([
                ("endpoint-codex-responses", "provider-codex-image"),
                ("endpoint-codex-image", "provider-codex-image"),
                ("endpoint-codex-search", "provider-codex-image"),
                ("endpoint-codex-compact", "provider-codex-image"),
                ("endpoint-codex-live", "provider-codex-image"),
            ]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_for_key(&state, "provider-codex-image", "key-codex-image")
        .await
        .expect("codex model fetch should succeed");
    assert_eq!(
        summary,
        ModelFetchRunSummary {
            attempted: 1,
            succeeded: 1,
            failed: 0,
            skipped: 0,
        }
    );

    let updated_key = provider_catalog_repository
        .list_keys_by_ids(&["key-codex-image".to_string()])
        .await
        .expect("keys should load")
        .into_iter()
        .next()
        .expect("updated key should exist");
    // 强制刷新修复旧白名单：文本目录模型与补全的 gpt-image-next-release 同时写入。
    assert_eq!(
        updated_key.allowed_models,
        Some(json!([
            "gpt-5.4-codex",
            "gpt-6-astra",
            "gpt-image-next-release"
        ]))
    );
    // 原生 codex_models 元数据不写入本地补全卡，但保留上游文本卡。
    let catalog_cards = updated_key
        .upstream_metadata
        .as_ref()
        .and_then(|metadata| metadata["codex_models"]["cards"].as_object())
        .expect("codex model catalog metadata should persist");
    assert!(catalog_cards.contains_key("gpt-5.4-codex"));
    assert!(!catalog_cards.contains_key("gpt-image-next-release"));
    assert_eq!(catalog_cards["gpt-6-astra"]["supports_search_tool"], false);

    let provider_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-codex-image".to_string(),
            is_active: None,
            offset: 0,
            limit: 10_000,
        })
        .await
        .expect("provider models should load");
    let image_model = provider_models
        .iter()
        .find(|model| model.provider_model_name == "gpt-image-next-release")
        .expect("image provider model should exist");
    assert!(
        image_model.is_available,
        "per-key force refresh must reconcile and restore image model availability"
    );
    assert_codex_image_model_bindings(
        &global_model_repository,
        &image_model.id,
        &["endpoint-codex-image"],
    )
    .await;

    let new_text_model = provider_models
        .iter()
        .find(|model| model.provider_model_name == "gpt-6-astra")
        .expect("new native model should be associated");
    assert_codex_image_model_bindings(
        &global_model_repository,
        &new_text_model.id,
        &[
            "endpoint-codex-compact",
            "endpoint-codex-responses",
            "endpoint-codex-search",
        ],
    )
    .await;
    let manual_bindings = global_model_repository
        .list_model_endpoint_bindings(&["provider-model-text".to_string()])
        .await
        .expect("manual bindings should load");
    assert!(manual_bindings
        .iter()
        .any(|binding| binding.endpoint_id == "endpoint-codex-search"
            && !binding.is_active
            && binding.source == "manual"));
    let cached: serde_json::Value = serde_json::from_str(
        &state
            .runtime_state()
            .kv_get("upstream_models:provider-codex-image:key-codex-image")
            .await
            .expect("legacy cache read")
            .expect("legacy cache exists"),
    )
    .expect("legacy cache parse");
    let text_card = cached
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "gpt-5.4-codex")
        .unwrap();
    assert!(text_card.get("supports_image_generation").is_none());
    assert!(!text_card["endpoint_ids"]
        .as_array()
        .unwrap()
        .contains(&json!("endpoint-codex-image")));

    upstream_handle.abort();
}

#[tokio::test]
/// Key 格式不允许 openai:image 或 Provider 无图片 Endpoint 时不得扩权：
/// 白名单不出现 gpt-image-next-release，既有 image ProviderModel 保持不可用。
async fn codex_image_model_fetch_without_image_permission_or_endpoint_does_not_expand_whitelist() {
    async fn run_scenario(
        include_image_endpoint: bool,
        key_api_formats: &[&str],
        exclude_patterns: &[&str],
    ) -> (Option<serde_json::Value>, bool) {
        let upstream = Router::new().route(
            "/backend-api/codex/models",
            any(|| async {
                Json(json!({
                    "models": [
                        {
                            "slug": "gpt-5.4-codex",
                            "family": "gpt-5.4",
                            "display_name": "GPT-5.4 Codex"
                        }
                    ]
                }))
            }),
        );
        let (upstream_url, upstream_handle) = start_server(upstream).await;
        let base_url = format!("{}/backend-api/codex", upstream_url.trim_end_matches('/'));
        let provider = codex_image_sample_provider("provider-codex-image");
        let mut endpoints = vec![codex_image_sample_endpoint(
            "endpoint-codex-responses",
            "provider-codex-image",
            "openai:responses",
            &base_url,
        )];
        if include_image_endpoint {
            endpoints.push(codex_image_sample_endpoint(
                "endpoint-codex-image",
                "provider-codex-image",
                "openai:image",
                &base_url,
            ));
        }
        let mut key = codex_image_sample_key(
            "key-codex-image",
            "provider-codex-image",
            key_api_formats,
            Some(vec!["gpt-5.4-codex"]),
        );
        if !exclude_patterns.is_empty() {
            key.model_exclude_patterns = Some(json!(exclude_patterns));
        }
        let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
            vec![provider],
            endpoints,
            vec![key],
        ));
        let mut legacy_image_model = sample_provider_model(
            "provider-model-image",
            "provider-codex-image",
            "global-model-image",
            "gpt-image-2",
            "gpt-image-2",
            &["gpt-image-2"],
        );
        legacy_image_model.is_available = false;
        let mut endpoint_provider_ids = vec![("endpoint-codex-responses", "provider-codex-image")];
        if include_image_endpoint {
            endpoint_provider_ids.push(("endpoint-codex-image", "provider-codex-image"));
        }
        let global_model_repository = Arc::new(
            InMemoryGlobalModelReadRepository::seed(Vec::new())
                .with_admin_global_models(vec![sample_global_model(
                    "global-model-image",
                    "gpt-image-2",
                    &["gpt-image-2"],
                )])
                .with_admin_provider_models(vec![legacy_image_model])
                .with_model_endpoint_bindings(if include_image_endpoint {
                    vec![StoredModelEndpointBinding::new(
                        "provider-model-image".to_string(),
                        "endpoint-codex-image".to_string(),
                        "discovered".to_string(),
                        true,
                        None,
                        None,
                    )
                    .expect("image binding should build")]
                } else {
                    Vec::new()
                })
                .with_endpoint_provider_ids(endpoint_provider_ids),
        );
        let data_state = crate::data::GatewayDataState::disabled()
            .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
            .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
            .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
        let state = AppState::new()
            .expect("gateway should build")
            .with_data_state_for_tests(data_state);

        perform_model_fetch_for_key(&state, "provider-codex-image", "key-codex-image")
            .await
            .expect("codex model fetch should succeed");
        upstream_handle.abort();

        let updated_key = provider_catalog_repository
            .list_keys_by_ids(&["key-codex-image".to_string()])
            .await
            .expect("keys should load")
            .into_iter()
            .next()
            .expect("updated key should exist");
        let provider_models = global_model_repository
            .list_admin_provider_models(&AdminProviderModelListQuery {
                provider_id: "provider-codex-image".to_string(),
                is_active: None,
                offset: 0,
                limit: 10_000,
            })
            .await
            .expect("provider models should load");
        let image_available = provider_models
            .iter()
            .find(|model| model.provider_model_name == "gpt-image-2")
            .expect("image provider model should exist")
            .is_available;
        (updated_key.allowed_models, image_available)
    }

    // Key 不允许 openai:image：即使存在 active 图片 Endpoint 也不补全、不恢复可用。
    let (allowed_models, image_available) = run_scenario(true, &["openai:responses"], &[]).await;
    assert_eq!(allowed_models, Some(json!(["gpt-5.4-codex"])));
    assert!(!image_available);

    // Provider 无图片 Endpoint：Key 格式允许 openai:image 也不补全。
    let (allowed_models, image_available) =
        run_scenario(false, &["openai:responses", "openai:image"], &[]).await;
    assert_eq!(allowed_models, Some(json!(["gpt-5.4-codex"])));
    assert!(!image_available);

    // 双 Endpoint 双格式允许图片，但 exclude 模式过滤补全 ID：白名单不含 image、
    // 既有 image ProviderModel 保持不可用。
    let (allowed_models, image_available) = run_scenario(
        true,
        &["openai:responses", "openai:image"],
        &["gpt-image-*"],
    )
    .await;
    assert_eq!(allowed_models, Some(json!(["gpt-5.4-codex"])));
    assert!(!image_available);
}

fn codex_oauth_sample_key(
    key_id: &str,
    provider_id: &str,
    api_formats: &[&str],
    access_token: &str,
    auth_config: serde_json::Value,
) -> StoredProviderCatalogKey {
    let raw_auth_config = auth_config.to_string();
    let encrypted_api_key =
        encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, access_token)
            .expect("oauth access token should encrypt");
    let encrypted_auth_config =
        encrypt_python_fernet_plaintext(DEVELOPMENT_ENCRYPTION_KEY, &raw_auth_config)
            .expect("oauth auth config should encrypt");
    let mut key = StoredProviderCatalogKey::new(
        key_id.to_string(),
        provider_id.to_string(),
        key_id.to_string(),
        "oauth".to_string(),
        None,
        true,
    )
    .expect("codex oauth key should build")
    .with_transport_fields(
        Some(json!(api_formats)),
        encrypted_api_key,
        Some(encrypted_auth_config),
        None,
        None,
        None,
        Some(4_102_444_800),
        None,
        None,
    )
    .expect("codex oauth key transport should build");
    key.auto_fetch_models = true;
    key
}

#[tokio::test]
async fn codex_model_discovery_fetches_account_specific_oauth_catalogs() {
    let observed_requests = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let upstream_observed = Arc::clone(&observed_requests);
    let upstream = Router::new().route(
        "/backend-api/codex/models",
        any(move |request: Request| {
            let upstream_observed = Arc::clone(&upstream_observed);
            async move {
                let authorization = request
                    .headers()
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let account_id = request
                    .headers()
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                upstream_observed
                    .lock()
                    .expect("observed requests mutex")
                    .push((authorization.clone(), account_id.clone()));
                match (authorization.as_deref(), account_id.as_deref()) {
                    (Some("Bearer synthetic-codex-oauth-free"), Some("acct-codex-free")) => (
                        axum::http::StatusCode::OK,
                        Json(json!({
                            "models": [
                                {
                                    "slug": "gpt-basic-test",
                                    "family": "gpt-basic",
                                    "display_name": "GPT Basic Test",
                                    "visibility": "list"
                                }
                            ]
                        })),
                    ),
                    (Some("Bearer synthetic-codex-oauth-paid"), Some("acct-codex-paid")) => (
                        axum::http::StatusCode::OK,
                        Json(json!({
                            "models": [
                                {
                                    "slug": "gpt-basic-test",
                                    "family": "gpt-basic",
                                    "display_name": "GPT Basic Test",
                                    "visibility": "list"
                                },
                                {
                                    "slug": "gpt-6.1-sol",
                                    "family": "gpt-6.1",
                                    "display_name": "GPT-6.1 Sol",
                                    "visibility": "list"
                                }
                            ]
                        })),
                    ),
                    _ => (
                        axum::http::StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "error": {
                                "message": "unexpected synthetic codex oauth credentials"
                            }
                        })),
                    ),
                }
            }
        }),
    );
    let (upstream_url, upstream_handle) = start_server(upstream).await;
    let base_url = format!("{}/backend-api/codex", upstream_url.trim_end_matches('/'));
    let provider = codex_image_sample_provider("provider-codex-discovery");
    let endpoints = vec![
        codex_image_sample_endpoint(
            "endpoint-codex-responses",
            "provider-codex-discovery",
            "openai:responses",
            &base_url,
        ),
        codex_image_sample_endpoint(
            "endpoint-codex-image",
            "provider-codex-discovery",
            "openai:image",
            &base_url,
        ),
    ];
    let mut free_key = codex_oauth_sample_key(
        "key-codex-free",
        "provider-codex-discovery",
        &["openai:responses", "openai:image"],
        "synthetic-codex-oauth-free",
        json!({
            "provider_type": "codex",
            "account_id": "acct-codex-free",
            "plan_type": "free",
            "expires_at": 4_102_444_800u64
        }),
    );
    free_key.locked_models = Some(json!(["gpt-6.1-sol"]));
    let paid_key = codex_oauth_sample_key(
        "key-codex-paid",
        "provider-codex-discovery",
        &["openai:responses", "openai:image"],
        "synthetic-codex-oauth-paid",
        json!({
            "provider_type": "codex",
            "account_id": "acct-codex-paid",
            "plan_type": "plus",
            "expires_at": 4_102_444_800u64
        }),
    );
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        endpoints,
        vec![free_key, paid_key],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![
                sample_global_model(
                    "global-model-image",
                    "gpt-image-next-release",
                    &["gpt-image-next-release"],
                ),
                sample_global_model("global-model-basic", "gpt-basic-test", &["gpt-basic-test"]),
                sample_global_model("global-model-sol", "gpt-6.1-sol", &["gpt-6.1-sol"]),
            ])
            .with_admin_provider_models(vec![sample_provider_model(
                "provider-model-image",
                "provider-codex-discovery",
                "global-model-image",
                "gpt-image-next-release",
                "gpt-image-next-release",
                &["gpt-image-next-release"],
            )])
            .with_model_endpoint_bindings([StoredModelEndpointBinding::new(
                "provider-model-image".to_string(),
                "endpoint-codex-image".to_string(),
                "discovered".to_string(),
                true,
                None,
                None,
            )
            .expect("image binding should build")])
            .with_endpoint_provider_ids([
                ("endpoint-codex-responses", "provider-codex-discovery"),
                ("endpoint-codex-image", "provider-codex-discovery"),
            ]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("codex oauth model fetch batch should succeed");
    upstream_handle.abort();

    assert_eq!(
        summary,
        ModelFetchRunSummary {
            attempted: 2,
            succeeded: 2,
            failed: 0,
            skipped: 0,
        }
    );

    let observed = observed_requests
        .lock()
        .expect("observed requests mutex")
        .clone();
    assert_eq!(observed.len(), 2);
    assert!(observed.contains(&(
        Some("Bearer synthetic-codex-oauth-free".to_string()),
        Some("acct-codex-free".to_string()),
    )));
    assert!(observed.contains(&(
        Some("Bearer synthetic-codex-oauth-paid".to_string()),
        Some("acct-codex-paid".to_string()),
    )));

    let updated_keys = provider_catalog_repository
        .list_keys_by_ids(&["key-codex-free".to_string(), "key-codex-paid".to_string()])
        .await
        .expect("updated keys should load");
    let updated_free = updated_keys
        .iter()
        .find(|key| key.id == "key-codex-free")
        .expect("free key should exist");
    assert_eq!(
        updated_free.allowed_models,
        Some(json!(["gpt-6.1-sol", "gpt-basic-test"]))
    );
    assert_eq!(
        updated_free
            .upstream_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("codex_model_discovery")),
        Some(&json!({
            "model_ids": ["gpt-basic-test"]
        }))
    );

    let updated_paid = updated_keys
        .iter()
        .find(|key| key.id == "key-codex-paid")
        .expect("paid key should exist");
    assert_eq!(
        updated_paid.allowed_models,
        Some(json!([
            "gpt-6.1-sol",
            "gpt-basic-test",
            "gpt-image-next-release"
        ]))
    );
    let paid_cards = updated_paid
        .upstream_metadata
        .as_ref()
        .and_then(|metadata| metadata["codex_models"]["cards"].as_object())
        .expect("paid codex_models cards should persist");
    assert!(paid_cards.contains_key("gpt-basic-test"));
    assert!(paid_cards.contains_key("gpt-6.1-sol"));
    assert!(!paid_cards.contains_key("gpt-image-next-release"));
    assert_eq!(
        updated_paid
            .upstream_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("codex_model_discovery")),
        Some(&json!({
            "model_ids": ["gpt-basic-test", "gpt-6.1-sol"]
        }))
    );
}
#[tokio::test]
async fn auto_publish_discovered_models_publishes_filtered_discovered_ids_and_keeps_flag_off_behavior(
) {
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(|| async {
            Json(json!({
                "request_id": "req-auto-publish-filter",
                "status_code": 200,
                "headers": { "content-type": "application/json" },
                "body": {
                    "json_body": {
                        "data": [
                            {"id": "gpt-5.2"},
                            {"id": "gpt-beta"},
                            {"id": "other-model"}
                        ]
                    }
                }
            }))
        }),
    );
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;

    let mut provider_off = sample_provider("provider-off");
    provider_off.config = Some(json!({
        "pool_advanced": { "auto_publish_discovered_models": false }
    }));
    let mut provider_on = sample_provider("provider-on");
    provider_on.config = Some(json!({
        "pool_advanced": { "auto_publish_discovered_models": true }
    }));

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider_off, provider_on],
        vec![
            sample_endpoint("provider-off", "ep-off", "https://api.openai.example"),
            sample_endpoint("provider-on", "ep-on", "https://api.openai.example"),
        ],
        vec![
            sample_key("provider-off", "key-off"),
            sample_key("provider-on", "key-on"),
        ],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_endpoint_provider_ids([("ep-off", "provider-off"), ("ep-on", "provider-on")]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("model fetch should succeed");
    execution_runtime_handle.abort();
    assert_eq!(summary.succeeded, 2);

    let globals = global_model_repository
        .list_admin_global_models(&AdminGlobalModelListQuery {
            offset: 0,
            limit: 100,
            is_active: None,
            search: None,
        })
        .await
        .expect("globals should list")
        .items;
    assert_eq!(globals.len(), 1);
    assert_eq!(globals[0].name, "gpt-5.2");
    assert!(globals[0].is_active);
    assert_eq!(
        globals[0].default_tiered_pricing,
        Some(json!({
            "tiers": [{
                "up_to": null,
                "input_price_per_1m": 0.0,
                "output_price_per_1m": 0.0,
            }]
        }))
    );

    let off_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-off".to_string(),
            is_active: None,
            offset: 0,
            limit: 100,
        })
        .await
        .expect("off provider models should list");
    assert!(off_models.is_empty());

    let on_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-on".to_string(),
            is_active: None,
            offset: 0,
            limit: 100,
        })
        .await
        .expect("on provider models should list");
    assert_eq!(on_models.len(), 1);
    assert_eq!(on_models[0].provider_model_name, "gpt-5.2");
    assert!(on_models[0].is_active);
    assert!(on_models[0].is_available);

    let bindings = global_model_repository
        .list_model_endpoint_bindings(&[on_models[0].id.clone()])
        .await
        .expect("bindings should list");
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].endpoint_id, "ep-on");
    assert_eq!(bindings[0].source, "discovered");
    assert!(bindings[0].is_active);
}

#[tokio::test]
async fn auto_publish_discovered_models_respects_per_account_gates() {
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(|Json(plan): Json<ExecutionPlan>| async move {
            let url = plan.url.as_str();
            if url.contains("fail.example") {
                return Json(json!({
                    "request_id": "req-fail",
                    "status_code": 500,
                    "headers": { "content-type": "application/json" },
                    "body": { "json_body": { "error": "upstream error" } }
                }));
            }
            Json(json!({
                "request_id": "req-ok",
                "status_code": 200,
                "headers": { "content-type": "application/json" },
                "body": {
                    "json_body": {
                        "data": [
                            {"id": "gpt-allowed"},
                            {"id": "gpt-excluded"}
                        ]
                    }
                }
            }))
        }),
    );
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;

    let mut provider = sample_provider("provider-gated");
    provider.config = Some(json!({
        "pool_advanced": { "auto_publish_discovered_models": true }
    }));
    let mut preset_provider = sample_provider("provider-preset");
    preset_provider.provider_type = "gemini_cli".to_string();
    preset_provider.config = Some(json!({
        "pool_advanced": { "auto_publish_discovered_models": true }
    }));

    let mut ep_chat = sample_endpoint("provider-gated", "ep-chat", "https://ok.example");
    ep_chat.api_format = "openai:chat".to_string();
    let mut ep_resp = sample_endpoint("provider-gated", "ep-resp", "https://fail.example");
    ep_resp.api_format = "openai:responses".to_string();

    let mut key_inactive = sample_key("provider-gated", "key-inactive");
    key_inactive.is_active = false;
    key_inactive.model_include_patterns = None;
    key_inactive.model_exclude_patterns = None;

    let mut key_no_autofetch = sample_key("provider-gated", "key-no-autofetch");
    key_no_autofetch.auto_fetch_models = false;
    key_no_autofetch.model_include_patterns = None;
    key_no_autofetch.model_exclude_patterns = None;

    let mut key_failed = sample_key("provider-gated", "key-failed");
    key_failed.api_formats = Some(json!(["openai:responses"]));
    key_failed.model_include_patterns = None;
    key_failed.model_exclude_patterns = None;

    let mut key_active = sample_key("provider-gated", "key-active");
    key_active.api_formats = Some(json!(["openai:chat"]));
    key_active.model_include_patterns = Some(json!(["gpt-allowed"]));
    key_active.model_exclude_patterns = Some(json!(["gpt-excluded"]));

    let mut key_preset = sample_key("provider-preset", "key-preset");
    key_preset.locked_models = None;
    key_preset.model_include_patterns = None;
    key_preset.model_exclude_patterns = None;

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider, preset_provider],
        vec![ep_chat, ep_resp],
        vec![
            key_inactive,
            key_no_autofetch,
            key_failed,
            key_active,
            key_preset,
        ],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new()).with_endpoint_provider_ids([
            ("ep-chat", "provider-gated"),
            ("ep-resp", "provider-gated"),
        ]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("model fetch should complete");
    execution_runtime_handle.abort();
    assert_eq!(summary.attempted, 3);
    assert_eq!(summary.succeeded, 2);
    assert_eq!(summary.failed, 1);

    let globals = global_model_repository
        .list_admin_global_models(&AdminGlobalModelListQuery {
            offset: 0,
            limit: 100,
            is_active: None,
            search: None,
        })
        .await
        .expect("globals should list")
        .items;
    assert_eq!(globals.len(), 1);
    assert_eq!(globals[0].name, "gpt-allowed");

    let models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-gated".to_string(),
            is_active: None,
            offset: 0,
            limit: 100,
        })
        .await
        .expect("provider models should list");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].provider_model_name, "gpt-allowed");
    let bindings = global_model_repository
        .list_model_endpoint_bindings(&[models[0].id.clone()])
        .await
        .expect("bindings should list");
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].endpoint_id, "ep-chat");

    let preset_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-preset".to_string(),
            is_active: None,
            offset: 0,
            limit: 100,
        })
        .await
        .expect("preset provider models should list");
    assert!(preset_models.is_empty());
}

#[tokio::test]
async fn auto_publish_discovered_models_respects_disabled_records_aliases_and_admin_pricing() {
    let execution_runtime = Router::new().route(
        "/v1/execute/sync",
        any(|| async {
            Json(json!({
                "request_id": "req-auto-publish-respect",
                "status_code": 200,
                "headers": { "content-type": "application/json" },
                "body": {
                    "json_body": {
                        "data": [
                            {"id": "disabled-global"},
                            {"id": "disabled-alias-2"},
                            {"id": "disabled-pm"},
                            {"id": "upstream-alias-1"},
                            {"id": "mapped-upstream-1"},
                            {"id": "brand-new"}
                        ]
                    }
                }
            }))
        }),
    );
    let (execution_runtime_url, execution_runtime_handle) = start_server(execution_runtime).await;

    let mut provider = sample_provider("provider-respect");
    provider.config = Some(json!({
        "pool_advanced": { "auto_publish_discovered_models": true }
    }));
    let mut ep_chat = sample_endpoint("provider-respect", "ep-chat", "https://api.openai.example");
    ep_chat.api_format = "openai:chat".to_string();
    let mut ep_claude = sample_endpoint(
        "provider-respect",
        "ep-claude",
        "https://api.openai.example",
    );
    ep_claude.api_format = "claude:messages".to_string();

    let mut key = sample_key("provider-respect", "key-respect");
    key.api_formats = Some(json!(["openai:chat", "claude:messages"]));
    key.locked_models = None;
    key.model_include_patterns = None;
    key.model_exclude_patterns = None;

    let mut disabled_global =
        sample_global_model("gm-disabled", "disabled-global", &["disabled-alias-.*"]);
    disabled_global.is_active = false;

    let mut existing_global = sample_global_model("gm-existing", "existing-global", &[]);
    existing_global.default_price_per_request = Some(0.99);

    let mapped_global = sample_global_model("gm-mapped", "mapped-global", &["mapped-upstream-.*"]);

    let mut disabled_pm = sample_provider_model(
        "pm-disabled",
        "provider-respect",
        "gm-existing",
        "disabled-pm",
        "existing-global",
        &[],
    );
    disabled_pm.is_active = false;

    let custom_tiered = json!({
        "tiers": [{
            "up_to": null,
            "input_price_per_1m": 12.5,
            "output_price_per_1m": 37.5,
        }]
    });
    let mut existing_aliased_pm = sample_provider_model(
        "pm-aliased",
        "provider-respect",
        "gm-existing",
        "existing-aliased",
        "existing-global",
        &[],
    );
    existing_aliased_pm.provider_model_mappings = Some(json!([{ "name": "upstream-alias-1" }]));
    existing_aliased_pm.price_per_request = Some(0.42);
    existing_aliased_pm.tiered_pricing = Some(custom_tiered.clone());

    let disabled_binding = StoredModelEndpointBinding::new(
        "pm-aliased".to_string(),
        "ep-chat".to_string(),
        "discovered".to_string(),
        false,
        None,
        None,
    )
    .expect("disabled binding should build");

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![ep_chat, ep_claude],
        vec![key],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![disabled_global, existing_global, mapped_global])
            .with_admin_provider_models(vec![disabled_pm, existing_aliased_pm])
            .with_endpoint_provider_ids([
                ("ep-chat", "provider-respect"),
                ("ep-claude", "provider-respect"),
            ]),
    );
    global_model_repository
        .upsert_model_endpoint_binding(
            &aether_data_contracts::repository::global_models::UpsertModelEndpointBindingRecord::new(
                disabled_binding.model_id,
                disabled_binding.endpoint_id,
                disabled_binding.source,
                disabled_binding.is_active,
            )
            .expect("upsert binding record should build"),
        )
        .await
        .expect("disabled binding should seed");

    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = build_state_with_execution_runtime_override(execution_runtime_url)
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("model fetch should succeed");
    assert_eq!(summary.succeeded, 1);
    let repeat_summary = perform_model_fetch_once(&state)
        .await
        .expect("repeat model fetch should remain idempotent");
    execution_runtime_handle.abort();
    assert_eq!(repeat_summary.succeeded, 1);

    let globals = global_model_repository
        .list_admin_global_models(&AdminGlobalModelListQuery {
            offset: 0,
            limit: 100,
            is_active: None,
            search: None,
        })
        .await
        .expect("globals should list")
        .items;
    assert_eq!(globals.len(), 4);
    assert!(globals
        .iter()
        .find(|g| g.id == "gm-disabled")
        .is_some_and(|g| !g.is_active));
    assert!(!globals.iter().any(|g| g.name == "disabled-alias-2"));
    assert!(!globals.iter().any(|g| g.name == "upstream-alias-1"));
    assert!(!globals.iter().any(|g| g.name == "mapped-upstream-1"));
    assert!(globals.iter().any(|g| g.name == "brand-new" && g.is_active));

    let pms = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-respect".to_string(),
            is_active: None,
            offset: 0,
            limit: 100,
        })
        .await
        .expect("provider models should list");
    assert_eq!(pms.len(), 4);
    assert!(pms
        .iter()
        .find(|m| m.id == "pm-disabled")
        .is_some_and(|m| !m.is_active));
    let aliased = pms
        .iter()
        .find(|m| m.id == "pm-aliased")
        .expect("aliased pm should exist");
    assert_eq!(aliased.price_per_request, Some(0.42));
    assert_eq!(aliased.tiered_pricing, Some(custom_tiered));
    assert!(pms
        .iter()
        .any(|m| m.provider_model_name == "mapped-global" && m.global_model_id == "gm-mapped"));
    assert!(pms.iter().any(|m| m.provider_model_name == "brand-new"));

    let aliased_bindings = global_model_repository
        .list_model_endpoint_bindings(&["pm-aliased".to_string()])
        .await
        .expect("aliased bindings should list");
    assert!(aliased_bindings
        .iter()
        .find(|b| b.endpoint_id == "ep-chat")
        .is_some_and(|b| !b.is_active));
    assert!(aliased_bindings
        .iter()
        .find(|b| b.endpoint_id == "ep-claude")
        .is_some_and(|b| b.is_active));
}

#[tokio::test]
async fn auto_publish_discovered_models_skips_supplemented_codex_image_models() {
    let upstream = Router::new().route(
        "/backend-api/codex/models",
        any(|| async {
            Json(json!({
                "models": [{
                    "slug": "gpt-basic-test",
                    "family": "gpt-basic",
                    "display_name": "GPT Basic Test",
                    "visibility": "list"
                }]
            }))
        }),
    );
    let (upstream_url, upstream_handle) = start_server(upstream).await;
    let base_url = format!("{}/backend-api/codex", upstream_url.trim_end_matches('/'));
    let mut provider = codex_image_sample_provider("provider-codex-autopublish");
    provider.config = Some(json!({
        "pool_advanced": { "auto_publish_discovered_models": true }
    }));
    let endpoints = vec![
        codex_image_sample_endpoint(
            "endpoint-codex-responses",
            "provider-codex-autopublish",
            "openai:responses",
            &base_url,
        ),
        codex_image_sample_endpoint(
            "endpoint-codex-image",
            "provider-codex-autopublish",
            "openai:image",
            &base_url,
        ),
    ];
    let key = codex_oauth_sample_key(
        "key-codex-paid",
        "provider-codex-autopublish",
        &["openai:responses", "openai:image"],
        "synthetic-codex-oauth-paid",
        json!({"provider_type":"codex","account_id":"acct-codex-paid","plan_type":"plus","expires_at":4_102_444_800u64}),
    );
    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        endpoints,
        vec![key],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![sample_global_model(
                "global-model-image",
                "gpt-image-alias",
                &["gpt-image-alias"],
            )])
            .with_admin_provider_models(vec![sample_provider_model(
                "provider-model-image",
                "provider-codex-autopublish",
                "global-model-image",
                "gpt-image-next-release",
                "gpt-image-alias",
                &["gpt-image-alias"],
            )])
            .with_model_endpoint_bindings([StoredModelEndpointBinding::new(
                "provider-model-image".to_string(),
                "endpoint-codex-image".to_string(),
                "discovered".to_string(),
                true,
                None,
                None,
            )
            .expect("image binding should build")])
            .with_endpoint_provider_ids([
                ("endpoint-codex-responses", "provider-codex-autopublish"),
                ("endpoint-codex-image", "provider-codex-autopublish"),
            ]),
    );
    let data_state = crate::data::GatewayDataState::disabled()
        .attach_provider_catalog_repository_for_tests(Arc::clone(&provider_catalog_repository))
        .with_global_model_repository_for_tests(Arc::clone(&global_model_repository))
        .with_encryption_key_for_tests(DEVELOPMENT_ENCRYPTION_KEY);
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(data_state);

    let summary = perform_model_fetch_once(&state)
        .await
        .expect("codex model fetch should succeed");
    upstream_handle.abort();
    assert_eq!(summary.succeeded, 1);

    let globals = global_model_repository
        .list_admin_global_models(&AdminGlobalModelListQuery {
            offset: 0,
            limit: 100,
            is_active: None,
            search: None,
        })
        .await
        .expect("globals should list")
        .items;
    assert_eq!(globals.len(), 2);
    assert!(globals.iter().any(|g| g.name == "gpt-basic-test"));
    assert!(!globals.iter().any(|g| g.name == "gpt-image-next-release"));

    let updated_keys = provider_catalog_repository
        .list_keys_by_ids(&["key-codex-paid".to_string()])
        .await
        .expect("updated codex key should list");
    assert_eq!(
        updated_keys[0].allowed_models,
        Some(json!(["gpt-basic-test", "gpt-image-next-release"]))
    );
}

#[tokio::test]
async fn sync_global_model_uses_cached_discovery_endpoints_and_scopes_to_target_model() {
    let provider = sample_provider("provider-multi");
    let endpoint_chat = sample_endpoint("provider-multi", "endpoint-chat", "https://example.com");
    let endpoint_responses = StoredProviderCatalogEndpoint::new(
        "endpoint-responses".to_string(),
        "provider-multi".to_string(),
        "openai:responses".to_string(),
        Some("openai".to_string()),
        Some("responses".to_string()),
        true,
    )
    .expect("responses endpoint should build")
    .with_transport_fields(
        "https://example.com".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("responses transport should build");
    let endpoint_inactive = StoredProviderCatalogEndpoint::new(
        "endpoint-inactive".to_string(),
        "provider-multi".to_string(),
        "openai:chat".to_string(),
        Some("openai".to_string()),
        Some("chat".to_string()),
        false,
    )
    .expect("inactive endpoint should build")
    .with_transport_fields(
        "https://example.com".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("inactive transport should build");
    let mut key = sample_key("provider-multi", "key-multi");
    key.api_formats = None;
    key.allowed_models = Some(json!(["gpt-5-new", "gpt-other"]));

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![endpoint_chat, endpoint_responses, endpoint_inactive],
        vec![key],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![
                sample_global_model("global-new", "gpt-5-new", &[]),
                sample_global_model("global-other", "gpt-other", &[]),
            ])
            .with_endpoint_provider_ids([
                ("endpoint-chat", "provider-multi"),
                ("endpoint-responses", "provider-multi"),
                ("endpoint-inactive", "provider-multi"),
            ]),
    );
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(
            crate::data::GatewayDataState::disabled()
                .attach_provider_catalog_repository_for_tests(Arc::clone(
                    &provider_catalog_repository,
                ))
                .with_global_model_repository_for_tests(Arc::clone(&global_model_repository)),
        );
    state
        .runtime_state()
        .kv_set(
            "upstream_models:provider-multi:key-multi",
            json!([
                {
                    "id": "gpt-5-new",
                    "endpoint_ids": ["endpoint-responses", "endpoint-inactive", "endpoint-deleted"]
                },
                {
                    "id": "gpt-other",
                    "endpoint_ids": ["endpoint-chat"]
                }
            ])
            .to_string(),
            Some(Duration::from_secs(300)),
        )
        .await
        .expect("cache should seed");

    sync_global_model_provider_associations(&state, "global-new")
        .await
        .expect("sync should succeed");

    let provider_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-multi".to_string(),
            is_active: None,
            offset: 0,
            limit: 20,
        })
        .await
        .expect("provider models should list");
    assert_eq!(provider_models.len(), 1);
    assert_eq!(provider_models[0].global_model_id, "global-new");
    assert_eq!(provider_models[0].provider_model_name, "gpt-5-new");

    let bindings = global_model_repository
        .list_model_endpoint_bindings(&[provider_models[0].id.clone()])
        .await
        .expect("bindings should list");
    let active_endpoint_ids = bindings
        .into_iter()
        .filter(|binding| binding.is_active)
        .map(|binding| binding.endpoint_id)
        .collect::<Vec<_>>();
    assert_eq!(active_endpoint_ids, vec!["endpoint-responses".to_string()]);
}

#[tokio::test]
async fn sync_global_model_falls_back_to_single_endpoint_and_skips_ambiguous_multi_endpoint() {
    let provider_single = StoredProviderCatalogProvider::new(
        "provider-single".to_string(),
        "antigravity".to_string(),
        Some("https://example.com".to_string()),
        "antigravity".to_string(),
    )
    .expect("single provider should build")
    .with_transport_fields(true, false, true, None, None, None, None, None, None);
    let endpoint_single = StoredProviderCatalogEndpoint::new(
        "endpoint-gemini".to_string(),
        "provider-single".to_string(),
        "gemini:generate_content".to_string(),
        Some("gemini".to_string()),
        Some("generate_content".to_string()),
        true,
    )
    .expect("single endpoint should build")
    .with_transport_fields(
        "https://example.com".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("single transport should build");
    let mut key_single = sample_key("provider-single", "key-single");
    key_single.api_formats = None;
    key_single.allowed_models = Some(json!(["gemini-2.5-pro"]));

    let provider_ambiguous = sample_provider("provider-ambiguous");
    let endpoint_chat = sample_endpoint("provider-ambiguous", "ep-chat", "https://example.com");
    let endpoint_responses = StoredProviderCatalogEndpoint::new(
        "ep-responses".to_string(),
        "provider-ambiguous".to_string(),
        "openai:responses".to_string(),
        Some("openai".to_string()),
        Some("responses".to_string()),
        true,
    )
    .expect("responses endpoint should build")
    .with_transport_fields(
        "https://example.com".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("responses transport should build");
    let mut key_ambiguous = sample_key("provider-ambiguous", "key-ambiguous");
    key_ambiguous.api_formats = None;
    key_ambiguous.allowed_models = Some(json!(["gemini-2.5-pro"]));

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider_single, provider_ambiguous],
        vec![endpoint_single, endpoint_chat, endpoint_responses],
        vec![key_single, key_ambiguous],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![sample_global_model(
                "global-gemini",
                "gemini-2.5-pro",
                &[],
            )])
            .with_endpoint_provider_ids([
                ("endpoint-gemini", "provider-single"),
                ("ep-chat", "provider-ambiguous"),
                ("ep-responses", "provider-ambiguous"),
            ]),
    );
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(
            crate::data::GatewayDataState::disabled()
                .attach_provider_catalog_repository_for_tests(Arc::clone(
                    &provider_catalog_repository,
                ))
                .with_global_model_repository_for_tests(Arc::clone(&global_model_repository)),
        );

    sync_global_model_provider_associations(&state, "global-gemini")
        .await
        .expect("sync should succeed");

    let single_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-single".to_string(),
            is_active: None,
            offset: 0,
            limit: 20,
        })
        .await
        .expect("single provider models should list");
    assert_eq!(single_models.len(), 1);
    let single_bindings = global_model_repository
        .list_model_endpoint_bindings(&[single_models[0].id.clone()])
        .await
        .expect("single bindings should list");
    assert_eq!(single_bindings.len(), 1);
    assert_eq!(single_bindings[0].endpoint_id, "endpoint-gemini");

    let ambiguous_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-ambiguous".to_string(),
            is_active: None,
            offset: 0,
            limit: 20,
        })
        .await
        .expect("ambiguous provider models should list");
    assert!(ambiguous_models.is_empty());
}

#[tokio::test]
async fn sync_global_model_codex_uses_persisted_metadata_when_cache_missing() {
    let provider = StoredProviderCatalogProvider::new(
        "provider-codex".to_string(),
        "codex".to_string(),
        Some("https://chatgpt.com/backend-api/codex".to_string()),
        "codex".to_string(),
    )
    .expect("codex provider should build")
    .with_transport_fields(true, false, true, None, None, None, None, None, None);
    let endpoint_responses = StoredProviderCatalogEndpoint::new(
        "ep-codex-responses".to_string(),
        "provider-codex".to_string(),
        "openai:responses".to_string(),
        Some("openai".to_string()),
        Some("responses".to_string()),
        true,
    )
    .expect("responses endpoint should build")
    .with_transport_fields(
        "https://chatgpt.com/backend-api/codex".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("responses transport should build");
    let endpoint_image = StoredProviderCatalogEndpoint::new(
        "ep-codex-image".to_string(),
        "provider-codex".to_string(),
        "openai:image".to_string(),
        Some("openai".to_string()),
        Some("image".to_string()),
        true,
    )
    .expect("image endpoint should build")
    .with_transport_fields(
        "https://chatgpt.com/backend-api/codex".to_string(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .expect("image transport should build");
    let mut key = sample_key("provider-codex", "key-codex");
    key.auth_type = "oauth".to_string();
    key.api_formats = Some(json!(["openai:responses", "openai:image"]));
    key.allowed_models = Some(json!(["gpt-5.3-codex"]));
    key.upstream_metadata = Some(json!({
        "codex_models": {
            "cards": {
                "gpt-5.3-codex": { "supported_in_api": true }
            }
        }
    }));

    let provider_catalog_repository = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![endpoint_responses, endpoint_image],
        vec![key],
    ));
    let global_model_repository = Arc::new(
        InMemoryGlobalModelReadRepository::seed(Vec::new())
            .with_admin_global_models(vec![sample_global_model(
                "global-codex",
                "gpt-5.3-codex",
                &[],
            )])
            .with_endpoint_provider_ids([
                ("ep-codex-responses", "provider-codex"),
                ("ep-codex-image", "provider-codex"),
            ]),
    );
    let state = AppState::new()
        .expect("gateway should build")
        .with_data_state_for_tests(
            crate::data::GatewayDataState::disabled()
                .attach_provider_catalog_repository_for_tests(Arc::clone(
                    &provider_catalog_repository,
                ))
                .with_global_model_repository_for_tests(Arc::clone(&global_model_repository)),
        );

    sync_global_model_provider_associations(&state, "global-codex")
        .await
        .expect("sync should succeed");

    let provider_models = global_model_repository
        .list_admin_provider_models(&AdminProviderModelListQuery {
            provider_id: "provider-codex".to_string(),
            is_active: None,
            offset: 0,
            limit: 20,
        })
        .await
        .expect("codex provider models should list");
    assert_eq!(provider_models.len(), 1);
    let bindings = global_model_repository
        .list_model_endpoint_bindings(&[provider_models[0].id.clone()])
        .await
        .expect("codex bindings should list");
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].endpoint_id, "ep-codex-responses");
}

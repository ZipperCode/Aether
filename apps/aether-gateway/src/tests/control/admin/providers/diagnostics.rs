use super::*;
use aether_data_contracts::repository::provider_catalog::{
    ProviderCatalogWriteRepository, ProviderKeyDiagnostic, ProviderKeyDiagnosticKind,
    ProviderKeyDiagnosticRecord, ProviderKeyDiagnosticsQuery,
};
use aether_scheduler_core::SchedulerRequestCandidateStatusUpdate;

#[tokio::test]
async fn admin_provider_key_diagnostics_list_filters_and_clear_work_end_to_end() {
    let provider_a = sample_provider("provider-diag-a", "Provider Alpha", 1);
    let mut provider_b = sample_provider("provider-diag-b", "Provider Beta", 2);
    provider_b.provider_type = "antigravity".to_string();
    let endpoint_a = sample_endpoint(
        "ep-diag-a",
        "provider-diag-a",
        "openai",
        "https://alpha.example.com",
    );
    let endpoint_b = sample_endpoint(
        "ep-diag-b",
        "provider-diag-b",
        "gemini",
        "https://beta.example.com",
    );
    let mut key_a1 = sample_key(
        "key-diag-a1",
        "provider-diag-a",
        "openai",
        "sk-super-secret-do-not-leak",
    );
    key_a1.name = "Alpha Key One".to_string();
    let mut key_a2 = sample_key("key-diag-a2", "provider-diag-a", "openai", "sk-disabled");
    key_a2.name = "Alpha Key Disabled".to_string();
    key_a2.is_active = false;
    let mut key_b1 = sample_key("key-diag-b1", "provider-diag-b", "gemini", "sk-beta");
    key_b1.name = "Beta Key Pool".to_string();
    let mut key_clean = sample_key("key-diag-clean", "provider-diag-a", "openai", "sk-clean");
    key_clean.name = "Alpha Key Clean".to_string();

    let catalog = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider_a, provider_b],
        vec![endpoint_a, endpoint_b],
        vec![key_a1, key_a2, key_b1, key_clean],
    ));
    catalog
        .upsert_key_diagnostics(&[
            ProviderKeyDiagnosticRecord {
                key_id: "key-diag-a1".to_string(),
                diagnostic: ProviderKeyDiagnostic {
                    observed_at_ms: 3_000,
                    kind: ProviderKeyDiagnosticKind::UpstreamError,
                    reason_code: "rate_limit".to_string(),
                    http_status: Some(429),
                    upstream_code: Some("INSUFFICIENT_G1_CREDITS_BALANCE".to_string()),
                    request_id: Some("req-a1".to_string()),
                    model: Some("gpt-5".to_string()),
                    endpoint_id: Some("ep-diag-a".to_string()),
                    api_format: Some("openai".to_string()),
                },
            },
            ProviderKeyDiagnosticRecord {
                key_id: "key-diag-a2".to_string(),
                diagnostic: ProviderKeyDiagnostic {
                    observed_at_ms: 2_000,
                    kind: ProviderKeyDiagnosticKind::ExecutionError,
                    reason_code: "timeout".to_string(),
                    http_status: None,
                    upstream_code: None,
                    request_id: Some("req-a2".to_string()),
                    model: Some("gpt-5".to_string()),
                    endpoint_id: Some("ep-diag-a".to_string()),
                    api_format: Some("openai".to_string()),
                },
            },
            ProviderKeyDiagnosticRecord {
                key_id: "key-diag-b1".to_string(),
                diagnostic: ProviderKeyDiagnostic {
                    observed_at_ms: 1_000,
                    kind: ProviderKeyDiagnosticKind::SchedulingSkip,
                    reason_code: "pool_score_member_missing".to_string(),
                    http_status: None,
                    upstream_code: None,
                    request_id: Some("req-b1".to_string()),
                    model: Some("gemini-4-neon".to_string()),
                    endpoint_id: Some("ep-diag-b".to_string()),
                    api_format: Some("gemini".to_string()),
                },
            },
        ])
        .await
        .expect("seed diagnostics");

    let gateway = build_router_with_state(AppState::new().unwrap().with_data_state_for_tests(
        GatewayDataState::with_provider_catalog_repository_for_tests(catalog.clone()),
    ));
    let (gateway_url, gateway_handle) = start_server(gateway).await;
    let client = reqwest::Client::new();
    let authed_get = |path: &str| {
        client
            .get(format!("{gateway_url}{path}"))
            .header(GATEWAY_HEADER, "rust-phase3b")
            .header(TRUSTED_ADMIN_USER_ID_HEADER, "admin-user-123")
            .header(TRUSTED_ADMIN_USER_ROLE_HEADER, "admin")
            .header(TRUSTED_ADMIN_SESSION_ID_HEADER, "session-123")
    };
    let authed_post = |path: &str, body: serde_json::Value| {
        client
            .post(format!("{gateway_url}{path}"))
            .header(GATEWAY_HEADER, "rust-phase3b")
            .header(TRUSTED_ADMIN_USER_ID_HEADER, "admin-user-123")
            .header(TRUSTED_ADMIN_USER_ROLE_HEADER, "admin")
            .header(TRUSTED_ADMIN_SESSION_ID_HEADER, "session-123")
            .json(&body)
    };

    // 1. Default view=issues returns only keys with diagnostics, newest first, and never leaks secrets.
    let res = authed_get("/api/admin/provider-key-diagnostics")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body_text = res.text().await.unwrap();
    assert!(!body_text.contains("sk-super-secret-do-not-leak"));
    let payload: serde_json::Value = serde_json::from_str(&body_text).unwrap();
    assert_eq!(payload["total"], 3);
    assert_eq!(payload["items"][0]["key_id"], "key-diag-a1");
    assert_eq!(payload["items"][1]["key_id"], "key-diag-a2");
    assert_eq!(payload["items"][2]["key_id"], "key-diag-b1");

    // 2. view=all includes keys without diagnostics, placed after diagnosed keys.
    let all_view: serde_json::Value = authed_get("/api/admin/provider-key-diagnostics?view=all")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_view["total"], 4);
    assert_eq!(all_view["items"][3]["key_id"], "key-diag-clean");
    assert!(all_view["items"][3]["last_diagnostic"].is_null());

    // 3. Filtering by provider_id, model, search, and invalid view -> 400.
    let filtered: serde_json::Value = authed_get(
        "/api/admin/provider-key-diagnostics?provider_id=provider-diag-b&model=gemini-4-neon",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["items"][0]["key_id"], "key-diag-b1");

    let searched: serde_json::Value =
        authed_get("/api/admin/provider-key-diagnostics?search=INSUFFICIENT_G1_CREDITS_BALANCE")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(searched["total"], 1);
    assert_eq!(searched["items"][0]["key_id"], "key-diag-a1");

    let bad_view = authed_get("/api/admin/provider-key-diagnostics?view=bogus")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_view.status(), StatusCode::BAD_REQUEST);

    // 4. Clear validation: empty key_ids must return 400.
    let empty_clear = authed_post(
        "/api/admin/provider-key-diagnostics/clear",
        json!({ "key_ids": [] }),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(empty_clear.status(), StatusCode::BAD_REQUEST);

    // 5. Clear specific key_ids works and reflects immediately in list.
    let cleared_one: serde_json::Value = authed_post(
        "/api/admin/provider-key-diagnostics/clear",
        json!({ "key_ids": ["key-diag-a1", "key-diag-a2"] }),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(cleared_one["cleared"], 2);

    let after_clear: serde_json::Value = authed_get("/api/admin/provider-key-diagnostics")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_clear["total"], 1);
    assert_eq!(after_clear["items"][0]["key_id"], "key-diag-b1");

    gateway_handle.abort();
}

#[tokio::test]
async fn gateway_runtime_records_attempt_failure_diagnostic_via_candidate_status() {
    let provider = sample_provider("provider-exec-diag", "Exec Diag", 1);
    let endpoint = sample_endpoint(
        "ep-exec-diag",
        "provider-exec-diag",
        "openai",
        "https://exec.example.com",
    );
    let mut key_exec = sample_key(
        "key-exec-fail",
        "provider-exec-diag",
        "openai",
        "sk-exec-fail",
    );
    key_exec.name = "Exec Fail Key".to_string();

    let catalog = Arc::new(InMemoryProviderCatalogReadRepository::seed(
        vec![provider],
        vec![endpoint],
        vec![key_exec],
    ));

    let state = AppState::new().unwrap().with_data_state_for_tests(
        GatewayDataState::with_provider_catalog_repository_for_tests(catalog.clone()),
    );
    let plan = aether_contracts::ExecutionPlan {
        request_id: "req-exec-1".to_string(),
        candidate_id: Some("cand-exec-1".to_string()),
        provider_name: Some("Exec Diag".to_string()),
        provider_id: "provider-exec-diag".to_string(),
        endpoint_id: "ep-exec-diag".to_string(),
        key_id: "key-exec-fail".to_string(),
        method: "POST".to_string(),
        url: "https://exec.example.com/v1/chat/completions".to_string(),
        headers: std::collections::BTreeMap::new(),
        additional_headers: Vec::new(),
        content_type: Some("application/json".to_string()),
        content_encoding: None,
        body: aether_contracts::RequestBody {
            json_body: None,
            body_bytes_b64: None,
            body_ref: None,
        },
        stream: false,
        client_api_format: "openai".to_string(),
        provider_api_format: "openai".to_string(),
        model_name: Some("gpt-5".to_string()),
        proxy: None,
        transport_profile: None,
        timeouts: None,
    };
    crate::request_candidate_runtime::record_local_request_candidate_status(
        &state,
        &plan,
        Some(&json!({
            "request_id": "req-exec-1",
            "candidate_id": "cand-exec-1"
        })),
        SchedulerRequestCandidateStatusUpdate {
            status: RequestCandidateStatus::Failed,
            status_code: Some(503),
            error_type: Some("service_unavailable".to_string()),
            error_message: Some("upstream 503".to_string()),
            latency_ms: Some(80),
            started_at_unix_ms: Some(1_700_000_100_000),
            finished_at_unix_ms: Some(1_700_000_100_080),
        },
    )
    .await;

    let page = catalog
        .list_key_diagnostics_page(&ProviderKeyDiagnosticsQuery {
            provider_id: Some("provider-exec-diag".to_string()),
            limit: 20,
            ..Default::default()
        })
        .await
        .expect("list diagnostics");
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].key_id, "key-exec-fail");
    let diag = page.items[0]
        .last_diagnostic
        .as_ref()
        .expect("last_diagnostic should be populated");
    assert_eq!(diag.kind, ProviderKeyDiagnosticKind::UpstreamError);
    assert_eq!(diag.reason_code, "service_unavailable");
    assert_eq!(diag.http_status, Some(503));
}

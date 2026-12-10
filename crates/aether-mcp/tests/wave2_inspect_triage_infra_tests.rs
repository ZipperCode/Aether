use aether_mcp::admin_client::AdminClient;
use aether_mcp::domain::dedupe::{
    evaluate_provider_merge_group, normalize_gmail_identity, normalize_provider_url,
    verify_key_conservation, MergeGroupStatus, ProviderEndpointSnapshot, ProviderMergeCandidate,
};
use aether_mcp::domain::triage::{
    classify_official_balance, classify_probe_outcome, format_canonical_disable_note,
    write_private_key_archive, KeyHealthVerdict,
};
use aether_mcp::redact::sha256_prefix12;
use aether_mcp::{register_all_tools, McpError, ToolContext, ToolRegistry};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use uuid::Uuid;

async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

fn make_ctx(base_url: &str, backup_dir: Option<std::path::PathBuf>) -> (ToolRegistry, ToolContext) {
    let mut registry = ToolRegistry::new();
    register_all_tools(&mut registry);
    let admin = AdminClient::new(base_url, "ae-test-token", None);
    let ctx = ToolContext {
        admin,
        backup_dir,
        default_upstream_proxy: None,
        registered_tools_count: registry.len(),
    };
    (registry, ctx)
}

// =============================================================================
// 1. Domain Triage Unit Tests
// =============================================================================

#[test]
fn domain_triage_classifies_all_verdict_branches_and_formats_notes() {
    // 402 Insufficient account balance -> QuotaBalanceExhausted
    let c402 = classify_probe_outcome(
        Some(402),
        r#"{"error":{"message":"Insufficient account balance. Please recharge."}}"#,
        None,
    );
    assert_eq!(c402.verdict, KeyHealthVerdict::QuotaBalanceExhausted);
    assert!(c402.verdict.is_deletable());

    // Zhipu 429 code 1113 -> QuotaBalanceExhausted
    let czhipu = classify_probe_outcome(
        Some(429),
        r#"{"error":{"code":"1113","message":"余额不足或无可用资源包,请充值。"}}"#,
        Some("zhipu"),
    );
    assert_eq!(czhipu.verdict, KeyHealthVerdict::QuotaBalanceExhausted);

    // Kimi 403 subscription does not have access -> QuotaSubscriptionWindow
    let ckimi = classify_probe_outcome(
        Some(403),
        r#"{"error":{"message":"Your subscription does not have access to this model"}}"#,
        Some("kimi"),
    );
    assert_eq!(ckimi.verdict, KeyHealthVerdict::QuotaSubscriptionWindow);
    assert!(ckimi.verdict.should_disable_only());
    assert!(!ckimi.verdict.is_deletable());

    // 429 periodic window quota exhausted -> QuotaSubscriptionWindow
    let cwindow = classify_probe_outcome(
        Some(429),
        r#"{"error":{"type":"token_plan_error","message":"5h usage limit reached, quota exhausted"}}"#,
        None,
    );
    assert_eq!(cwindow.verdict, KeyHealthVerdict::QuotaSubscriptionWindow);

    // CF 1010 HTML -> Uncertain (never judge dead!)
    let ccf = classify_probe_outcome(
        Some(403),
        "<!DOCTYPE html><html><head><title>403 Forbidden</title></head><body>Error code: 1010 Cloudflare</body></html>",
        None,
    );
    assert_eq!(ccf.verdict, KeyHealthVerdict::Uncertain);

    // HTTP 200 SPA HTML -> Uncertain (never Alive!)
    let cspa = classify_probe_outcome(
        Some(200),
        "<!doctype html><html><body><div id=\"root\"></div></body></html>",
        None,
    );
    assert_eq!(cspa.verdict, KeyHealthVerdict::Uncertain);

    // HTTP 200 wrapped error -> classified accurately, NOT Alive
    let c200_err = classify_probe_outcome(
        Some(200),
        r#"{"code": 1113, "message": "余额不足或无可用资源包"}"#,
        Some("glm"),
    );
    assert_eq!(c200_err.verdict, KeyHealthVerdict::QuotaBalanceExhausted);

    let c200_auth = classify_probe_outcome(
        Some(200),
        r#"{"error": {"message": "Invalid API key provided"}}"#,
        None,
    );
    assert_eq!(c200_auth.verdict, KeyHealthVerdict::DeadAuth);

    // 400 / 404 model mismatch -> ModelMismatch
    let cmismatch = classify_probe_outcome(
        Some(400),
        r#"{"error":{"code":"model_not_found","message":"The model `gpt-99` does not exist"}}"#,
        None,
    );
    assert_eq!(cmismatch.verdict, KeyHealthVerdict::ModelMismatch);

    // 401 DeadAuth
    let cdead = classify_probe_outcome(
        Some(401),
        r#"{"error":{"message":"无效的令牌 (token_revoked)"}}"#,
        None,
    );
    assert_eq!(cdead.verdict, KeyHealthVerdict::DeadAuth);

    // 503 relay failure / timeout -> Uncertain
    let crelay = classify_probe_outcome(
        Some(503),
        r#"{"error":{"message":"all channels failed: do request failed"}}"#,
        None,
    );
    assert_eq!(crelay.verdict, KeyHealthVerdict::Uncertain);
    assert_eq!(
        classify_probe_outcome(None, "request timed out", None).verdict,
        KeyHealthVerdict::Uncertain
    );

    // Valid 200 AI response -> Alive
    let calive = classify_probe_outcome(
        Some(200),
        r#"{"id":"chatcmpl-1","choices":[{"index":0,"message":{"role":"assistant","content":"OK"}}]}"#,
        None,
    );
    assert_eq!(calive.verdict, KeyHealthVerdict::Alive);

    // Official balance checks
    let ds_zero = classify_official_balance(
        "deepseek",
        200,
        r#"{"is_available":false,"balance_infos":[{"currency":"CNY","total_balance":"0.00"}]}"#,
    );
    assert_eq!(ds_zero.verdict, KeyHealthVerdict::QuotaBalanceExhausted);

    let ds_ok = classify_official_balance(
        "deepseek",
        200,
        r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"12.50"}]}"#,
    );
    assert_eq!(ds_ok.verdict, KeyHealthVerdict::Alive);

    // Standard disable note preserves existing note and is idempotent
    let note1 = format_canonical_disable_note(
        Some("team-prod"),
        KeyHealthVerdict::QuotaSubscriptionWindow,
        "2026-12-10",
        "5h quota exhausted",
    );
    assert_eq!(
        note1,
        "team-prod | [aether-mcp:quota_subscription_window 2026-12-10] 5h quota exhausted"
    );
    let note2 = format_canonical_disable_note(
        Some(&note1),
        KeyHealthVerdict::QuotaSubscriptionWindow,
        "2026-12-10",
        "5h quota exhausted",
    );
    assert_eq!(note1, note2);
}

#[test]
fn domain_triage_archive_writes_0600_file_without_echoing_plaintext() {
    let dir =
        std::env::temp_dir().join(format!("aether-mcp-arch-test-{}", Uuid::new_v4().simple()));
    let secret = "sk-super-secret-plaintext-key-99998888";
    let records = vec![json!({
        "key_id": "k-1",
        "provider_id": "p-1",
        "name": "acct-1",
        "api_key": secret,
        "verdict": "quota_balance_exhausted",
        "reason": "HTTP 402"
    })];

    let summary = write_private_key_archive(&dir, "unit-test", &records).expect("write archive");
    assert_eq!(summary.record_count, 1);
    assert_eq!(summary.records[0].sha256_prefix12, sha256_prefix12(secret));
    let summary_json = serde_json::to_string(&summary).unwrap();
    assert!(
        !summary_json.contains(secret),
        "archive summary must never echo plaintext secret"
    );

    let file_content = std::fs::read_to_string(&summary.path).expect("read archive file");
    assert!(
        file_content.contains(secret),
        "disk archive must hold full restorable plaintext"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&summary.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// =============================================================================
// 2. Domain Dedupe Unit Tests
// =============================================================================

#[test]
fn domain_dedupe_url_normalization_merge_blocks_gmail_and_conservation() {
    // URL normalization: strip trailing /, add https://, lowercase, strip single /v1, distinct ports
    let u1 = normalize_provider_url("  API.Example.COM/v1/ ").unwrap();
    let u2 = normalize_provider_url("https://api.example.com").unwrap();
    assert_eq!(u1.host_port, "api.example.com");
    assert_eq!(u1.canonical_base_url, u2.canonical_base_url);

    let p8080 = normalize_provider_url("https://relay.example.com:8080/v1").unwrap();
    let p8443 = normalize_provider_url("https://relay.example.com:8443/v1").unwrap();
    assert_ne!(p8080.host_port, p8443.host_port);
    assert_eq!(p8080.host_port, "relay.example.com:8080");
    assert_eq!(p8443.host_port, "relay.example.com:8443");

    // Different product lines on same host: GLM paas/v4 vs coding/paas/v4 -> HARD BLOCK
    let providers = vec![
        ProviderMergeCandidate {
            provider_id: "glm-paas".into(),
            name: "GLM Standard".into(),
            base_url: Some("https://open.bigmodel.cn/api/paas/v4".into()),
            is_active: true,
            description: None,
            active_key_count: 5,
            total_key_count: 5,
            endpoints: vec![ProviderEndpointSnapshot {
                endpoint_id: "ep1".into(),
                api_format: "openai:chat".into(),
                base_url: "https://open.bigmodel.cn/api/paas/v4".into(),
                is_active: true,
            }],
        },
        ProviderMergeCandidate {
            provider_id: "glm-coding".into(),
            name: "GLM Coding Plan".into(),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            is_active: true,
            description: None,
            active_key_count: 2,
            total_key_count: 2,
            endpoints: vec![ProviderEndpointSnapshot {
                endpoint_id: "ep2".into(),
                api_format: "openai:chat".into(),
                base_url: "https://open.bigmodel.cn/api/coding/paas/v4".into(),
                is_active: true,
            }],
        },
        // Same host different ports -> NOT grouped together
        ProviderMergeCandidate {
            provider_id: "port-a".into(),
            name: "Relay 8080".into(),
            base_url: Some("https://relay.local:8080/v1".into()),
            is_active: true,
            description: None,
            active_key_count: 1,
            total_key_count: 1,
            endpoints: vec![],
        },
        ProviderMergeCandidate {
            provider_id: "port-b".into(),
            name: "Relay 8443".into(),
            base_url: Some("https://relay.local:8443/v1".into()),
            is_active: true,
            description: None,
            active_key_count: 1,
            total_key_count: 1,
            endpoints: vec![],
        },
        // OpenRouter Paid vs Free -> separated, never merged together
        ProviderMergeCandidate {
            provider_id: "or-paid".into(),
            name: "OpenRouter Paid".into(),
            base_url: Some("https://openrouter.ai/api/v1".into()),
            is_active: true,
            description: None,
            active_key_count: 3,
            total_key_count: 3,
            endpoints: vec![ProviderEndpointSnapshot {
                endpoint_id: "ep-or-1".into(),
                api_format: "openai:chat".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                is_active: true,
            }],
        },
        ProviderMergeCandidate {
            provider_id: "or-free".into(),
            name: "OpenRouter Free Tier".into(),
            base_url: Some("https://openrouter.ai/api/v1".into()),
            is_active: true,
            description: None,
            active_key_count: 4,
            total_key_count: 4,
            endpoints: vec![ProviderEndpointSnapshot {
                endpoint_id: "ep-or-2".into(),
                api_format: "openai:chat".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                is_active: true,
            }],
        },
        // Safe duplicate pair: disabled provider has MORE keys, active provider MUST still win survivor!
        ProviderMergeCandidate {
            provider_id: "dup-disabled".into(),
            name: "Dup Disabled".into(),
            base_url: Some("https://api.dup.test/v1".into()),
            is_active: false,
            description: None,
            active_key_count: 10,
            total_key_count: 10,
            endpoints: vec![ProviderEndpointSnapshot {
                endpoint_id: "ep-d1".into(),
                api_format: "openai:chat".into(),
                base_url: "https://api.dup.test/v1".into(),
                is_active: true,
            }],
        },
        ProviderMergeCandidate {
            provider_id: "dup-active".into(),
            name: "Dup Active".into(),
            base_url: Some("https://api.dup.test".into()),
            is_active: true,
            description: None,
            active_key_count: 1,
            total_key_count: 1,
            endpoints: vec![ProviderEndpointSnapshot {
                endpoint_id: "ep-d2".into(),
                api_format: "openai:chat".into(),
                base_url: "https://api.dup.test".into(),
                is_active: true,
            }],
        },
    ];

    let eval = evaluate_provider_merge_group(&providers);
    assert_eq!(eval.blocked_groups.len(), 1);
    assert_eq!(eval.blocked_groups[0].host_port, "open.bigmodel.cn");
    assert_eq!(
        eval.blocked_groups[0].status,
        MergeGroupStatus::BlockedDifferentProductLines
    );
    assert!(!eval.blocked_groups[0].can_merge);

    assert_eq!(eval.openrouter_split_notes.len(), 1);
    assert_eq!(eval.mergeable_groups.len(), 1);
    assert_eq!(eval.mergeable_groups[0].host_port, "api.dup.test");
    assert_eq!(
        eval.mergeable_groups[0].survivor_provider_id.as_deref(),
        Some("dup-active")
    );
    assert_eq!(
        eval.mergeable_groups[0].source_provider_ids,
        vec!["dup-disabled"]
    );

    // Gmail dot-insensitive identity normalization
    assert_eq!(
        normalize_gmail_identity("Alice.B.Smith@gmail.com [ultra]"),
        "alicebsmith@gmail.com"
    );
    assert_eq!(
        normalize_gmail_identity("alicebsmith@googlemail.com[pro]"),
        "alicebsmith@gmail.com"
    );
    assert_eq!(
        normalize_gmail_identity("User <A.B@corp.example.com> (team)"),
        "a.b@corp.example.com"
    );

    // Key conservation check: passes when complete, fails on false dup-skip key drop
    let before: BTreeSet<String> = [
        "aaaa11112222".into(),
        "bbbb33334444".into(),
        "dead00001111".into(),
    ]
    .into_iter()
    .collect();
    let migrated: BTreeSet<String> = ["aaaa11112222".into()].into_iter().collect();
    let dead: BTreeSet<String> = ["dead00001111".into()].into_iter().collect();
    let survivor_ok: BTreeSet<String> = ["aaaa11112222".into(), "bbbb33334444".into()]
        .into_iter()
        .collect();
    let rep_ok = verify_key_conservation(&before, &migrated, &dead, &survivor_ok);
    assert!(rep_ok.conserved);
    assert!(rep_ok.missing_hashes.is_empty());

    // False dup-skip: bbbb33334444 was skipped thinking it existed in survivor, but isn't there!
    let survivor_missing: BTreeSet<String> = ["aaaa11112222".into()].into_iter().collect();
    let rep_fail = verify_key_conservation(&before, &migrated, &dead, &survivor_missing);
    assert!(!rep_fail.conserved);
    assert_eq!(rep_fail.missing_hashes, vec!["bbbb33334444".to_string()]);
}

// =============================================================================
// 3. Tool Integration Tests: inspect_provider, diagnose_scheduling, verify_serving
// =============================================================================

#[derive(Clone, Default)]
struct InspectMockState {
    temp_keys_active: Arc<Mutex<BTreeSet<String>>>,
    temp_keys_created: Arc<Mutex<Vec<String>>>,
    temp_keys_deleted: Arc<Mutex<Vec<String>>>,
    e2e_should_fail: Arc<Mutex<bool>>,
}

fn build_inspect_mock_router(state: InspectMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|Path(pid): Path<String>| async move {
                Json(json!({
                    "id": pid,
                    "name": "Demo Provider",
                    "is_active": true,
                    "base_url": "https://api.demo.test/v1",
                    "provider_priority": 100
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get(|| async {
                Json(json!({
                    "endpoints": [
                        { "id": "ep-1", "api_format": "openai:chat", "base_url": "https://api.demo.test/v1", "is_active": true }
                    ]
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let page: usize = q.get("page").and_then(|s| s.parse().ok()).unwrap_or(1);
                if page == 1 {
                    Json(json!({
                        "total": 2,
                        "total_pages": 2,
                        "keys": [{
                            "id": "k-1",
                            "name": "primary",
                            "is_active": true,
                            "api_key": "sk-secret-value-11112222",
                            "consecutive_failures": 0
                        }]
                    }))
                } else {
                    Json(json!({
                        "total": 2,
                        "total_pages": 2,
                        "keys": [{
                            "id": "k-2",
                            "name": "cooldown-key",
                            "is_active": false,
                            "in_cooldown": true,
                            "consecutive_failures": 4
                        }]
                    }))
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|| async {
                Json(json!({
                    "models": [
                        { "id": "m-1", "model_id": "gpt-4o", "is_active": true, "global_model_id": "gm-gpt4o", "endpoint_bindings": [{"endpoint_id": "ep-1"}] },
                        { "id": "m-2", "model_id": "gpt-4o-mini", "is_active": true, "global_model_id": null, "endpoint_bindings": [] }
                    ]
                }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/pool-status",
            get(|| async { Json(json!({ "healthy_keys": 1, "total_keys": 2 })) }),
        )
        .route(
            "/api/admin/monitoring/scheduling-audit",
            get(|| async {
                Json(json!({
                    "window_hours": 24,
                    "sampled_candidates": 100,
                    "sampled_requests": 20,
                    "by_status_reason": [
                        { "status": "skipped", "reason": "format_conversion_disabled", "count": 30 },
                        { "status": "failed", "reason": "candidate_list_empty", "count": 4 },
                        { "status": "skipped", "reason": "pool_group_exhausted", "count": 5 }
                    ],
                    "by_provider": [
                        {
                            "provider_id": "p-bad",
                            "provider_name": "BadRelay",
                            "attempts": 10,
                            "success": 2,
                            "failed": 8,
                            "skipped": 0,
                            "status_400": 4,
                            "status_401": 0,
                            "status_403": 2,
                            "status_429": 0,
                            "status_5xx": 0,
                            "avg_latency_ms": 120.0
                        }
                    ],
                    "chain_length_histogram": { "1": 10, "6": 10 },
                    "priority_tier_summary": {
                        "active_providers_count": 35,
                        "distinct_priority_count": 28
                    }
                }))
            }),
        )
        .route(
            "/api/admin/routing/groups",
            get(|| async { Json(json!({ "groups": [{ "id": "rg-1", "name": "default" }] })) }),
        )
        .route(
            "/api/admin/models/global/{mid}/routing",
            get(|| async { Json(json!({ "candidates": [], "active_keys": 0 })) }),
        )
        .route(
            "/api/admin/usage/records",
            get(|| async { Json(json!({ "items": [] })) }),
        )
        .route(
            "/api/admin/provider-query/test-model",
            post(|Json(body): Json<Value>| async move {
                let model = body["model"].as_str().unwrap_or("");
                if model == "gpt-4o-false-neg" {
                    Json(json!({
                        "success": false,
                        "error": "unsupported format on /v1/messages",
                        "attempts": [{ "request_url": "https://api.demo.test/v1/messages", "status_code": 400 }]
                    }))
                } else {
                    Json(json!({
                        "success": true,
                        "attempts": [{ "request_url": "https://api.demo.test/v1/chat/completions", "status_code": 200 }]
                    }))
                }
            }),
        )
        .route(
            "/api/admin/api-keys",
            post(|State(st): State<InspectMockState>, Json(body): Json<Value>| async move {
                let id = format!("ck-{}", Uuid::new_v4().simple());
                st.temp_keys_active.lock().unwrap().insert(id.clone());
                st.temp_keys_created.lock().unwrap().push(id.clone());
                Json(json!({
                    "id": id,
                    "name": body["name"],
                    "key": format!("sk-client-temp-{}", Uuid::new_v4().simple()),
                    "is_active": true
                }))
            }),
        )
        .route(
            "/api/admin/api-keys/{kid}",
            delete(
                |State(st): State<InspectMockState>, Path(kid): Path<String>| async move {
                    st.temp_keys_active.lock().unwrap().remove(&kid);
                    st.temp_keys_deleted.lock().unwrap().push(kid);
                    Json(json!({ "deleted": true }))
                },
            ),
        )
        .route(
            "/v1/chat/completions",
            post(|State(st): State<InspectMockState>| async move {
                if *st.e2e_should_fail.lock().unwrap() {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": { "message": "simulated gateway 500" } })),
                    )
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": "chatcmpl-e2e-ok",
                            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "OK" } }]
                        })),
                    )
                }
            }),
        )
        .with_state(state)
}

#[tokio::test]
async fn inspect_provider_diagnose_scheduling_and_verify_serving_work_end_to_end() {
    let state = InspectMockState::default();
    let (base_url, handle) = spawn_router(build_inspect_mock_router(state.clone())).await;
    let (registry, ctx) = make_ctx(&base_url, None);

    // 1. inspect_provider (single mode: paginated keys + redaction + model coverage)
    let inspect_tool = registry
        .get("inspect_provider")
        .expect("inspect_provider registered");
    let out = inspect_tool
        .call(&ctx, json!({ "provider_id": "p-demo" }))
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(out.data["key_stats"]["total"], 2);
    assert_eq!(out.data["key_stats"]["active"], 1);
    assert_eq!(out.data["key_stats"]["disabled"], 1);
    assert_eq!(out.data["key_stats"]["cooldown"], 1);
    assert_eq!(out.data["model_stats"]["total"], 2);
    assert_eq!(out.data["model_stats"]["with_global_model_id"], 1);
    assert_eq!(out.data["model_stats"]["global_model_coverage_pct"], 50.0);
    assert!(
        !out.data.to_string().contains("sk-secret-value-11112222"),
        "inspect_provider must redact plaintext api_key"
    );

    // 2. diagnose_scheduling -> G1 findings
    let diag_tool = registry
        .get("diagnose_scheduling")
        .expect("diagnose_scheduling registered");
    let diag_out = diag_tool
        .call(&ctx, json!({ "model": "gpt-4o", "hours": 24 }))
        .await
        .unwrap();
    let finding_codes: BTreeSet<String> = diag_out.data["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["code"].as_str().map(str::to_string))
        .collect();
    assert!(finding_codes.contains("format_conversion_disabled_spike"));
    assert!(finding_codes.contains("empty_candidate_pool"));
    assert!(finding_codes.contains("provider_4xx_model_advertisement_mismatch"));
    assert!(finding_codes.contains("priority_tier_fragmentation"));
    assert!(finding_codes.contains("candidate_chain_inflation"));

    // 3. verify_serving: provider_test false-negative hint
    let verify_tool = registry
        .get("verify_serving")
        .expect("verify_serving registered");
    let pt_out = verify_tool
        .call(
            &ctx,
            json!({
                "mode": "provider_test",
                "provider_id": "p-demo",
                "model": "gpt-4o-false-neg"
            }),
        )
        .await
        .unwrap();
    assert_eq!(pt_out.data["success"], false);
    assert_eq!(pt_out.data["false_negative_hint"], true);
    assert_eq!(
        pt_out.data["detected_protocols"],
        json!(["anthropic:messages"])
    );

    // 4. verify_serving: gateway_e2e SUCCESS cleans up temp client key 100%
    let e2e_ok = verify_tool
        .call(
            &ctx,
            json!({
                "mode": "gateway_e2e",
                "provider_id": "p-demo",
                "model": "gpt-4o",
                "api_format": "openai:chat"
            }),
        )
        .await
        .unwrap();
    assert_eq!(e2e_ok.data["success"], true);
    assert_eq!(e2e_ok.data["temp_key_cleaned"], true);
    assert!(state.temp_keys_active.lock().unwrap().is_empty());
    assert_eq!(state.temp_keys_created.lock().unwrap().len(), 1);
    assert_eq!(state.temp_keys_deleted.lock().unwrap().len(), 1);

    // 5. verify_serving: gateway_e2e FAILURE (HTTP 500) STILL cleans up temp client key 100%
    *state.e2e_should_fail.lock().unwrap() = true;
    let e2e_fail = verify_tool
        .call(
            &ctx,
            json!({
                "mode": "gateway_e2e",
                "provider_id": "p-demo",
                "model": "gpt-4o",
                "api_format": "openai:chat"
            }),
        )
        .await
        .unwrap();
    assert_eq!(e2e_fail.data["success"], false);
    assert_eq!(e2e_fail.data["temp_key_cleaned"], true);
    assert!(state.temp_keys_active.lock().unwrap().is_empty());
    assert_eq!(state.temp_keys_created.lock().unwrap().len(), 2);
    assert_eq!(state.temp_keys_deleted.lock().unwrap().len(), 2);

    // 6. verify_serving: gateway_e2e TRANSPORT ERROR (unreachable port) STILL cleans up temp key 100%
    let e2e_net_err = verify_tool
        .call(
            &ctx,
            json!({
                "mode": "gateway_e2e",
                "model": "gpt-4o",
                "gateway_base_url": "http://127.0.0.1:1"
            }),
        )
        .await
        .unwrap();
    assert_eq!(e2e_net_err.data["success"], false);
    assert_eq!(e2e_net_err.data["temp_key_cleaned"], true);
    assert!(state.temp_keys_active.lock().unwrap().is_empty());
    assert_eq!(state.temp_keys_created.lock().unwrap().len(), 3);
    assert_eq!(state.temp_keys_deleted.lock().unwrap().len(), 3);

    handle.abort();
}

// =============================================================================
// 4. Triage Quota & Health Integration Test (archive+delete / disable / keep)
// =============================================================================

#[derive(Clone)]
struct TriageMockState {
    upstream_url: String,
    keys: Arc<Mutex<BTreeMap<String, Value>>>,
    secrets: Arc<Mutex<BTreeMap<String, String>>>,
    deleted_keys: Arc<Mutex<Vec<String>>>,
    updated_keys: Arc<Mutex<Vec<(String, Value)>>>,
    test_model_calls: Arc<Mutex<Vec<Value>>>,
}

#[tokio::test]
async fn triage_quota_and_health_archives_deletes_disables_and_preserves_correctly() {
    // Spawn mock upstream simulating 3 distinct key outcomes by Bearer token
    let upstream_router = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({ "data": [{ "id": "glm-4" }] })) }),
        )
        .route(
            "/v1/chat/completions",
            post(|headers: axum::http::HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth.contains("sk-balance-zero") {
                    (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({ "error": { "message": "Insufficient account balance" } })),
                    )
                } else if auth.contains("sk-sub-window") {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({ "error": { "message": "5h usage limit quota exhausted" } })),
                    )
                } else {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "error": { "message": "all channels failed: busy" } })),
                    )
                }
            }),
        );
    let (upstream_url, upstream_handle) = spawn_router(upstream_router).await;

    let mut keys_map = BTreeMap::new();
    keys_map.insert(
        "k-bal".into(),
        json!({ "id": "k-bal", "name": "bal-zero-acct", "is_active": true, "consecutive_failures": 5, "note": "orig" }),
    );
    keys_map.insert(
        "k-sub".into(),
        json!({ "id": "k-sub", "name": "sub-window-acct", "is_active": true, "consecutive_failures": 5, "note": "plan-a" }),
    );
    keys_map.insert(
        "k-unc".into(),
        json!({ "id": "k-unc", "name": "flaky-relay-acct", "is_active": true, "consecutive_failures": 5 }),
    );

    let mut secrets_map = BTreeMap::new();
    secrets_map.insert("k-bal".into(), "sk-balance-zero-11112222".into());
    secrets_map.insert("k-sub".into(), "sk-sub-window-33334444".into());
    secrets_map.insert("k-unc".into(), "sk-uncertain-55556666".into());

    let st = TriageMockState {
        upstream_url: upstream_url.clone(),
        keys: Arc::new(Mutex::new(keys_map)),
        secrets: Arc::new(Mutex::new(secrets_map)),
        deleted_keys: Arc::new(Mutex::new(Vec::new())),
        updated_keys: Arc::new(Mutex::new(Vec::new())),
        test_model_calls: Arc::new(Mutex::new(Vec::new())),
    };

    let admin_router = Router::new()
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|State(st): State<TriageMockState>, Path(pid): Path<String>| async move {
                Json(json!({
                    "id": pid,
                    "name": "TriageRelay",
                    "is_active": true,
                    "base_url": format!("{}/v1", st.upstream_url)
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get(|State(st): State<TriageMockState>| async move {
                Json(json!({
                    "endpoints": [{
                        "id": "ep-1",
                        "api_format": "openai:chat",
                        "base_url": format!("{}/v1", st.upstream_url),
                        "is_active": true
                    }]
                }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|| async { Json(json!({ "models": [{ "model_id": "glm-4", "is_active": true }] })) }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|State(st): State<TriageMockState>| async move {
                let items: Vec<Value> = st.keys.lock().unwrap().values().cloned().collect();
                Json(json!({ "keys": items, "total": items.len(), "total_pages": 1 }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/reveal",
            get(|State(st): State<TriageMockState>, Path(kid): Path<String>| async move {
                let secret = st.secrets.lock().unwrap().get(&kid).cloned().unwrap_or_default();
                Json(json!({ "auth_type": "api_key", "api_key": secret }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/batch-delete",
            post(|State(st): State<TriageMockState>, Json(body): Json<Value>| async move {
                let ids: Vec<String> = body["ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                let mut keys = st.keys.lock().unwrap();
                for id in &ids {
                    keys.remove(id);
                }
                st.deleted_keys.lock().unwrap().extend(ids.clone());
                Json(json!({ "success_count": ids.len(), "failed_count": 0, "failed": [] }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(
                |State(st): State<TriageMockState>, Path(kid): Path<String>, Json(body): Json<Value>| async move {
                    st.updated_keys.lock().unwrap().push((kid.clone(), body.clone()));
                    if let Some(k) = st.keys.lock().unwrap().get_mut(&kid) {
                        if let Some(active) = body.get("is_active") {
                            k["is_active"] = active.clone();
                        }
                        if let Some(note) = body.get("note") {
                            k["note"] = note.clone();
                        }
                    }
                    Json(json!({ "id": kid, "updated": true }))
                },
            ),
        )
        .route(
            "/api/admin/provider-query/test-model",
            post(|State(st): State<TriageMockState>, Json(body): Json<Value>| async move {
                st.test_model_calls.lock().unwrap().push(body.clone());
                // When called without api_key_ids (post-delete provider verify), return success.
                if body.get("api_key_ids").is_none() {
                    return Json(json!({ "success": true }));
                }
                // For per-key authoritative check, mirror failure so direct verdict holds.
                Json(json!({ "success": false, "status_code": 503, "error": "all channels failed" }))
            }),
        )
        .with_state(st.clone());

    let (admin_url, admin_handle) = spawn_router(admin_router).await;
    let backup_dir = std::env::temp_dir().join(format!(
        "aether-mcp-triage-test-{}",
        Uuid::new_v4().simple()
    ));
    let (registry, ctx) = make_ctx(&admin_url, Some(backup_dir.clone()));

    let tool = registry
        .get("triage_quota_and_health")
        .expect("triage_quota_and_health registered");

    // Step 1: default dry_run=true performs NO mutations
    let dry = tool
        .call(
            &ctx,
            json!({ "provider_id": "p-triage", "allow_delete": true }),
        )
        .await
        .unwrap();
    assert_eq!(dry.data["dry_run"], true);
    assert!(st.deleted_keys.lock().unwrap().is_empty());
    assert!(st.updated_keys.lock().unwrap().is_empty());
    assert!(
        !dry.data.to_string().contains("sk-balance-zero-11112222"),
        "dry_run output must never expose plaintext key"
    );

    // Step 2: dry_run=false executes verdict-specific actions
    let exec = tool
        .call(
            &ctx,
            json!({
                "provider_id": "p-triage",
                "dry_run": false,
                "allow_delete": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(exec.data["dry_run"], false);

    // Balance-exhausted key -> archived (0600) + deleted
    assert_eq!(*st.deleted_keys.lock().unwrap(), vec!["k-bal".to_string()]);
    let archive_path = exec.data["archive"]["path"]
        .as_str()
        .expect("archive path present");
    assert!(std::path::Path::new(archive_path).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(archive_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(
        !exec.data.to_string().contains("sk-balance-zero-11112222"),
        "execute output must never expose plaintext key"
    );

    // Subscription-window key -> disabled with canonical note, NOT deleted, name unchanged
    let updates = st.updated_keys.lock().unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, "k-sub");
    assert_eq!(updates[0].1["is_active"], false);
    let note = updates[0].1["note"].as_str().unwrap();
    assert!(note.contains("plan-a"));
    assert!(note.contains("[aether-mcp:quota_subscription_window"));
    assert!(updates[0].1.get("name").is_none());

    // Uncertain key -> kept completely untouched
    let kept: Vec<String> = exec.data["kept_unchanged_key_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(kept.contains(&"k-unc".to_string()));
    assert!(st.keys.lock().unwrap().contains_key("k-unc"));
    assert!(st.keys.lock().unwrap().contains_key("k-sub"));
    assert!(!st.keys.lock().unwrap().contains_key("k-bal"));

    let _ = std::fs::remove_dir_all(&backup_dir);
    admin_handle.abort();
    upstream_handle.abort();
}

// =============================================================================
// 5. Dedupe & Merge Providers: Conservation Pass vs Conservation Failure Abort
// =============================================================================

#[derive(Clone)]
struct DedupeMockState {
    drop_created_key: bool,
    providers: Arc<Mutex<BTreeMap<String, Value>>>,
    endpoints: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    keys: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    secrets: Arc<Mutex<BTreeMap<String, String>>>,
    disabled_providers: Arc<Mutex<Vec<(String, Value)>>>,
    created_keys: Arc<Mutex<Vec<Value>>>,
    cache_invalidated: Arc<Mutex<bool>>,
}

fn build_dedupe_mock_router(st: DedupeMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/providers/summary",
            get(|State(st): State<DedupeMockState>| async move {
                let items: Vec<Value> = st.providers.lock().unwrap().values().cloned().collect();
                Json(json!({ "items": items, "total": items.len(), "total_pages": 1 }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get(
                |State(st): State<DedupeMockState>, Path(pid): Path<String>| async move {
                    let eps = st
                        .endpoints
                        .lock()
                        .unwrap()
                        .get(&pid)
                        .cloned()
                        .unwrap_or_default();
                    Json(json!({ "endpoints": eps }))
                },
            )
            .post(
                |State(st): State<DedupeMockState>,
                 Path(pid): Path<String>,
                 Json(body): Json<Value>| async move {
                    let mut ep = body.clone();
                    ep["id"] = json!(format!("ep-new-{}", Uuid::new_v4().simple()));
                    st.endpoints
                        .lock()
                        .unwrap()
                        .entry(pid)
                        .or_default()
                        .push(ep.clone());
                    Json(ep)
                },
            ),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(
                |State(st): State<DedupeMockState>, Path(pid): Path<String>| async move {
                    let items = st
                        .keys
                        .lock()
                        .unwrap()
                        .get(&pid)
                        .cloned()
                        .unwrap_or_default();
                    Json(json!({ "keys": items, "total": items.len(), "total_pages": 1 }))
                },
            )
            .post(
                |State(st): State<DedupeMockState>,
                 Path(pid): Path<String>,
                 Json(body): Json<Value>| async move {
                    st.created_keys.lock().unwrap().push(body.clone());
                    let new_id = format!("k-mig-{}", Uuid::new_v4().simple());
                    if !st.drop_created_key {
                        let secret = body["api_key"].as_str().unwrap_or("").to_string();
                        st.secrets.lock().unwrap().insert(new_id.clone(), secret);
                        let mut stored = body.clone();
                        stored["id"] = json!(new_id.clone());
                        st.keys.lock().unwrap().entry(pid).or_default().push(stored);
                    }
                    Json(json!({ "id": new_id }))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/reveal",
            get(
                |State(st): State<DedupeMockState>, Path(kid): Path<String>| async move {
                    let secret = st
                        .secrets
                        .lock()
                        .unwrap()
                        .get(&kid)
                        .cloned()
                        .unwrap_or_default();
                    Json(json!({ "auth_type": "api_key", "api_key": secret }))
                },
            ),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch(
                |State(st): State<DedupeMockState>,
                 Path(pid): Path<String>,
                 Json(body): Json<Value>| async move {
                    st.disabled_providers
                        .lock()
                        .unwrap()
                        .push((pid.clone(), body.clone()));
                    if let Some(p) = st.providers.lock().unwrap().get_mut(&pid) {
                        if let Some(a) = body.get("is_active") {
                            p["is_active"] = a.clone();
                        }
                        if let Some(d) = body.get("description") {
                            p["description"] = d.clone();
                        }
                    }
                    Json(json!({ "id": pid, "updated": true }))
                },
            ),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<DedupeMockState>| async move {
                *st.cache_invalidated.lock().unwrap() = true;
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(st)
}

fn seed_dedupe_state(drop_created_key: bool) -> DedupeMockState {
    let mut providers = BTreeMap::new();
    providers.insert(
        "p-surv".into(),
        json!({ "id": "p-surv", "name": "RelayPrimary", "is_active": true, "base_url": "https://api.merge.test/v1" }),
    );
    providers.insert(
        "p-src".into(),
        json!({ "id": "p-src", "name": "RelayDup", "is_active": true, "base_url": "https://api.merge.test" }),
    );

    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        "p-surv".into(),
        vec![
            json!({ "id": "ep-s1", "api_format": "openai:chat", "base_url": "https://api.merge.test/v1", "is_active": true }),
            json!({ "id": "ep-s2", "api_format": "openai:responses", "base_url": "https://api.merge.test/v1", "is_active": true }),
        ],
    );
    endpoints.insert(
        "p-src".into(),
        vec![
            json!({ "id": "ep-d1", "api_format": "openai:chat", "base_url": "https://api.merge.test", "is_active": true }),
            json!({ "id": "ep-d2", "api_format": "anthropic:messages", "base_url": "https://api.merge.test", "is_active": true }),
        ],
    );

    let mut keys = BTreeMap::new();
    keys.insert(
        "p-surv".into(),
        vec![
            json!({ "id": "k-s1", "name": "surv-1", "is_active": true }),
            json!({ "id": "k-s2", "name": "surv-2", "is_active": true }),
        ],
    );
    keys.insert(
        "p-src".into(),
        vec![json!({
            "id": "k-src1",
            "name": "src-1",
            "is_active": true,
            "api_formats": ["openai:chat"],
            "allow_auth_channel_mismatch_formats": ["openai:chat", "google:gemini"],
            "allowed_models": ["gpt-4o"]
        })],
    );

    let mut secrets = BTreeMap::new();
    secrets.insert("k-s1".into(), "sk-surv-1-aaaa1111".into());
    secrets.insert("k-s2".into(), "sk-surv-2-bbbb2222".into());
    secrets.insert("k-src1".into(), "sk-src-1-cccc3333".into());

    DedupeMockState {
        drop_created_key,
        providers: Arc::new(Mutex::new(providers)),
        endpoints: Arc::new(Mutex::new(endpoints)),
        keys: Arc::new(Mutex::new(keys)),
        secrets: Arc::new(Mutex::new(secrets)),
        disabled_providers: Arc::new(Mutex::new(Vec::new())),
        created_keys: Arc::new(Mutex::new(Vec::new())),
        cache_invalidated: Arc::new(Mutex::new(false)),
    }
}

#[tokio::test]
async fn dedupe_and_merge_disables_source_only_when_conservation_passes() {
    // Case A: Conservation passes -> source provider disabled with merge note
    let st_ok = seed_dedupe_state(false);
    let (url_ok, h_ok) = spawn_router(build_dedupe_mock_router(st_ok.clone())).await;
    let (registry, ctx_ok) = make_ctx(&url_ok, None);
    let tool = registry
        .get("dedupe_and_merge_providers")
        .expect("dedupe_and_merge_providers registered");

    let out_ok = tool
        .call(&ctx_ok, json!({ "dry_run": false }))
        .await
        .unwrap();
    assert_eq!(
        out_ok.data["group_reports"][0]["status"],
        "merged_and_verified"
    );
    assert_eq!(
        out_ok.data["group_reports"][0]["conservation"]["conserved"],
        true
    );
    assert!(*st_ok.cache_invalidated.lock().unwrap());

    // Verify migrated key had auto_fetch_models=false and filtered allow_auth_channel_mismatch_formats
    {
        let created = st_ok.created_keys.lock().unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0]["auto_fetch_models"], false);
        assert_eq!(
            created[0]["allow_auth_channel_mismatch_formats"],
            json!(["openai:chat"])
        );
    }

    // Source provider disabled with canonical merge description
    {
        let disabled = st_ok.disabled_providers.lock().unwrap();
        assert_eq!(disabled.len(), 1);
        assert_eq!(disabled[0].0, "p-src");
        assert_eq!(disabled[0].1["is_active"], false);
        assert!(disabled[0].1["description"]
            .as_str()
            .unwrap()
            .contains("Merged duplicate provider into RelayPrimary (p-surv)"));
    }
    h_ok.abort();

    // Case B: Conservation FAILS (key silently dropped on survivor) -> MUST ABORT and NOT disable source!
    let st_fail = seed_dedupe_state(true);
    let (url_fail, h_fail) = spawn_router(build_dedupe_mock_router(st_fail.clone())).await;
    let (_, ctx_fail) = make_ctx(&url_fail, None);

    let out_fail = tool
        .call(&ctx_fail, json!({ "dry_run": false }))
        .await
        .unwrap();
    assert_eq!(
        out_fail.data["group_reports"][0]["status"],
        "aborted_conservation_failed"
    );
    assert_eq!(
        out_fail.data["group_reports"][0]["conservation"]["conserved"],
        false
    );
    assert!(
        st_fail.disabled_providers.lock().unwrap().is_empty(),
        "source provider MUST NOT be disabled when key conservation fails"
    );

    h_fail.abort();
}

// =============================================================================
// 6. Infra Tools: manage_proxy_nodes & manage_client_keys_and_system
// =============================================================================

#[derive(Clone, Default)]
struct InfraMockState {
    provider_proxy: Arc<Mutex<Value>>,
    endpoint_proxy: Arc<Mutex<Value>>,
    key_proxy: Arc<Mutex<Value>>,
    system_configs: Arc<Mutex<BTreeMap<String, Value>>>,
    proxy_test_succeeds: Arc<Mutex<bool>>,
    cache_invalidated: Arc<Mutex<bool>>,
}

#[tokio::test]
async fn manage_proxy_nodes_and_client_keys_and_system_work_end_to_end() {
    let st = InfraMockState {
        proxy_test_succeeds: Arc::new(Mutex::new(true)),
        ..Default::default()
    };

    let router = Router::new()
        .route(
            "/api/admin/proxy-nodes",
            get(|| async { Json(json!({ "nodes": [{ "id": "pn-1", "name": "US-West", "proxy_url": "http://u:pass@1.2.3.4:8080" }] })) }),
        )
        .route(
            "/api/admin/proxy-nodes/{nid}",
            get(|Path(nid): Path<String>| async move {
                Json(json!({ "id": nid, "name": "US-West", "proxy_url": "http://1.2.3.4:8080" }))
            }),
        )
        .route(
            "/api/admin/proxy-nodes/{nid}/test",
            post(|State(st): State<InfraMockState>| async move {
                let ok = *st.proxy_test_succeeds.lock().unwrap();
                Json(json!({ "success": ok, "latency_ms": 42 }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|State(st): State<InfraMockState>, Path(pid): Path<String>| async move {
                let proxy = st.provider_proxy.lock().unwrap().clone();
                Json(json!({ "id": pid, "name": "P1", "proxy": proxy }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch(
                |State(st): State<InfraMockState>, Path(pid): Path<String>, Json(body): Json<Value>| async move {
                    *st.provider_proxy.lock().unwrap() = body["proxy"].clone();
                    Json(json!({ "id": pid, "proxy": body["proxy"] }))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/{eid}",
            get(|State(st): State<InfraMockState>, Path(eid): Path<String>| async move {
                let proxy = st.endpoint_proxy.lock().unwrap().clone();
                Json(json!({ "id": eid, "proxy": proxy }))
            })
            .put(
                |State(st): State<InfraMockState>, Path(eid): Path<String>, Json(body): Json<Value>| async move {
                    *st.endpoint_proxy.lock().unwrap() = body["proxy"].clone();
                    Json(json!({ "id": eid, "proxy": body["proxy"] }))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(
                |State(st): State<InfraMockState>, Path(kid): Path<String>, Json(body): Json<Value>| async move {
                    *st.key_proxy.lock().unwrap() = body["proxy"].clone();
                    Json(json!({ "id": kid, "proxy": body["proxy"] }))
                },
            ),
        )
        .route(
            "/api/admin/api-keys",
            post(|Json(body): Json<Value>| async move {
                Json(json!({
                    "id": "ck-100",
                    "name": body["name"],
                    "key": "sk-client-secret-99887766",
                    "is_active": true
                }))
            }),
        )
        .route(
            "/api/admin/system/configs/{key}",
            get(|State(st): State<InfraMockState>, Path(key): Path<String>| async move {
                let val = st.system_configs.lock().unwrap().get(&key).cloned().unwrap_or(Value::Null);
                Json(json!({ "key": key, "value": val }))
            })
            .put(
                |State(st): State<InfraMockState>, Path(key): Path<String>, Json(body): Json<Value>| async move {
                    st.system_configs.lock().unwrap().insert(key.clone(), body["value"].clone());
                    Json(json!({ "key": key, "value": body["value"] }))
                },
            ),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<InfraMockState>| async move {
                *st.cache_invalidated.lock().unwrap() = true;
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(st.clone());

    let (base_url, handle) = spawn_router(router).await;
    let (registry, ctx) = make_ctx(&base_url, None);

    // 1. manage_proxy_nodes: bind_to_provider with verify_before_bind=true + read-back verification
    let proxy_tool = registry
        .get("manage_proxy_nodes")
        .expect("manage_proxy_nodes registered");
    let bind_out = proxy_tool
        .call(
            &ctx,
            json!({
                "action": "bind_to_provider",
                "provider_id": "p-1",
                "proxy_node_id": "pn-1",
                "verify_before_bind": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(bind_out.data["verified"], true);
    assert_eq!(st.provider_proxy.lock().unwrap()["node_id"], json!("pn-1"));

    // verify_before_bind failure aborts bind cleanly
    *st.proxy_test_succeeds.lock().unwrap() = false;
    let bind_err = proxy_tool
        .call(
            &ctx,
            json!({
                "action": "bind_to_endpoint",
                "endpoint_id": "ep-1",
                "proxy_node_id": "pn-1",
                "verify_before_bind": true
            }),
        )
        .await;
    assert!(matches!(bind_err, Err(McpError::InvalidParams(_))));
    assert!(st.endpoint_proxy.lock().unwrap().is_null());

    // bind_to_key works
    *st.proxy_test_succeeds.lock().unwrap() = true;
    let key_bind = proxy_tool
        .call(
            &ctx,
            json!({
                "action": "bind_to_key",
                "key_id": "k-1",
                "proxy_node_id": "pn-1"
            }),
        )
        .await
        .unwrap();
    assert_eq!(key_bind.data["verified"], true);
    assert_eq!(st.key_proxy.lock().unwrap()["node_id"], json!("pn-1"));

    // 2. manage_client_keys_and_system
    let sys_tool = registry
        .get("manage_client_keys_and_system")
        .expect("manage_client_keys_and_system registered");

    // create_client_key defaults to masked
    let ck_masked = sys_tool
        .call(
            &ctx,
            json!({ "action": "create_client_key", "name": "ops-key" }),
        )
        .await
        .unwrap();
    assert_eq!(ck_masked.data["secret_returned"], false);
    assert!(
        !ck_masked
            .data
            .to_string()
            .contains("sk-client-secret-99887766"),
        "default create_client_key must not echo plaintext secret"
    );

    // create_client_key with return_secret=true returns plaintext once
    let ck_plain = sys_tool
        .call(
            &ctx,
            json!({
                "action": "create_client_key",
                "name": "ops-key-once",
                "return_secret": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(ck_plain.data["secret_returned"], true);
    assert_eq!(
        ck_plain.data["client_key"]["key"],
        json!("sk-client-secret-99887766")
    );

    // update_system_config: rejects non-whitelisted key
    let blocked_cfg = sys_tool
        .call(
            &ctx,
            json!({
                "action": "update_system_config",
                "key": "smtp_password",
                "value": "evil"
            }),
        )
        .await;
    assert!(matches!(blocked_cfg, Err(McpError::Forbidden(_))));

    // update_system_config: allows whitelisted key with dry_run and execute
    let dry_cfg = sys_tool
        .call(
            &ctx,
            json!({
                "action": "update_system_config",
                "key": "request_record_level",
                "value": "headers",
                "dry_run": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(dry_cfg.data["dry_run"], true);
    assert!(!st
        .system_configs
        .lock()
        .unwrap()
        .contains_key("request_record_level"));

    let exec_cfg = sys_tool
        .call(
            &ctx,
            json!({
                "action": "update_system_config",
                "key": "request_record_level",
                "value": "headers",
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert_eq!(exec_cfg.data["readback"]["value"], json!("headers"));

    // invalidate_routing_cache calls G2
    let inv = sys_tool
        .call(&ctx, json!({ "action": "invalidate_routing_cache" }))
        .await
        .unwrap();
    assert!(!inv.is_error);
    assert!(*st.cache_invalidated.lock().unwrap());

    handle.abort();
}

// =============================================================================
// 7. Audit Disabled Entities End-to-End Test
// =============================================================================

#[tokio::test]
async fn audit_disabled_entities_splits_buckets_skips_merged_and_reenables_with_priority_warning() {
    let upstream_router = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({ "data": [{ "id": "gpt-4o-mini" }] })) }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "id": "chatcmpl-alive",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "OK" } }]
                }))
            }),
        );
    let (upstream_url, upstream_handle) = spawn_router(upstream_router).await;

    let reenabled_providers = Arc::new(Mutex::new(Vec::<String>::new()));
    let reenabled_keys = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let cache_inv = Arc::new(Mutex::new(false));

    let ep_url = format!("{upstream_url}/v1");
    let rp_c = Arc::clone(&reenabled_providers);
    let rk_c = Arc::clone(&reenabled_keys);
    let ci_c = Arc::clone(&cache_inv);

    let admin_router = Router::new()
        .route(
            "/api/admin/providers/summary",
            get({
                let ep_url = ep_url.clone();
                move || {
                    let ep_url = ep_url.clone();
                    async move {
                        Json(json!({
                            "items": [
                                { "id": "p-merged", "name": "OldDup", "is_active": false, "description": "Merged duplicate provider into Main (p-main)", "base_url": ep_url },
                                { "id": "p-dis-ka", "name": "DisabledLowPrio", "is_active": false, "provider_priority": 900, "base_url": ep_url },
                                { "id": "p-act-kd", "name": "ActiveWithDisabledKey", "is_active": true, "provider_priority": 50, "base_url": ep_url }
                            ],
                            "total": 3,
                            "total_pages": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get({
                let ep_url = ep_url.clone();
                move || {
                    let ep_url = ep_url.clone();
                    async move {
                        Json(json!({
                            "endpoints": [{ "id": "ep-1", "api_format": "openai:chat", "base_url": ep_url, "is_active": true }]
                        }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|| async { Json(json!({ "models": [{ "model_id": "gpt-4o-mini", "is_active": true }] })) }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|Path(pid): Path<String>| async move {
                let keys = match pid.as_str() {
                    "p-dis-ka" => vec![json!({ "id": "k-a1", "name": "alive-in-disabled-p", "is_active": true })],
                    "p-act-kd" => vec![json!({ "id": "k-d1", "name": "disabled-in-active-p", "is_active": false, "note": "old" })],
                    _ => vec![],
                };
                Json(json!({ "keys": keys, "total": keys.len(), "total_pages": 1 }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/reveal",
            get(|| async { Json(json!({ "auth_type": "api_key", "api_key": "sk-recovered-11223344" })) }),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch(move |Path(pid): Path<String>, Json(_body): Json<Value>| {
                let rp_c = Arc::clone(&rp_c);
                async move {
                    rp_c.lock().unwrap().push(pid.clone());
                    Json(json!({ "id": pid, "is_active": true }))
                }
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(move |Path(kid): Path<String>, Json(body): Json<Value>| {
                let rk_c = Arc::clone(&rk_c);
                async move {
                    rk_c.lock().unwrap().push((kid.clone(), body));
                    Json(json!({ "id": kid, "is_active": true }))
                }
            }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(move || {
                let ci_c = Arc::clone(&ci_c);
                async move {
                    *ci_c.lock().unwrap() = true;
                    Json(json!({ "invalidated": true }))
                }
            }),
        )
        .route(
            "/api/admin/provider-query/test-model",
            post(|| async { Json(json!({ "success": true })) }),
        );

    let (admin_url, admin_handle) = spawn_router(admin_router).await;
    let (registry, ctx) = make_ctx(&admin_url, None);
    let tool = registry
        .get("audit_disabled_entities")
        .expect("audit_disabled_entities registered");

    // Dry run splits buckets and skips merged duplicate provider
    let dry = tool.call(&ctx, json!({})).await.unwrap();
    assert_eq!(dry.data["dry_run"], true);
    assert_eq!(dry.data["skipped_merged_duplicates_count"], 1);
    assert_eq!(
        dry.data["buckets"]["provider_disabled_keys_active"]["count"],
        1
    );
    assert_eq!(
        dry.data["buckets"]["key_disabled_provider_active"]["count"],
        1
    );
    assert_eq!(
        dry.data["re_enable_candidates"].as_array().unwrap().len(),
        2
    );

    // Execute re-enable with explicit IDs
    let exec = tool
        .call(
            &ctx,
            json!({
                "dry_run": false,
                "re_enable_provider_ids": ["p-dis-ka"],
                "re_enable_key_ids": ["k-d1"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(exec.data["dry_run"], false);
    assert_eq!(exec.data["routing_cache_invalidated"], true);
    assert!(*cache_inv.lock().unwrap());
    assert_eq!(
        *reenabled_providers.lock().unwrap(),
        vec!["p-dis-ka".to_string()]
    );
    assert_eq!(reenabled_keys.lock().unwrap().len(), 1);
    assert_eq!(reenabled_keys.lock().unwrap()[0].0, "k-d1");
    assert!(reenabled_keys.lock().unwrap()[0].1["note"]
        .as_str()
        .unwrap()
        .contains("[aether-mcp:re_enabled"));
    // Low priority > 500 warning emitted
    assert_eq!(exec.data["priority_warnings"].as_array().unwrap().len(), 1);
    assert_eq!(exec.data["priority_warnings"][0]["provider_id"], "p-dis-ka");

    admin_handle.abort();
    upstream_handle.abort();
}

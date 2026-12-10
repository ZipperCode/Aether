use aether_mcp::admin_client::AdminClient;
use aether_mcp::tools::models::model_normalizer::{
    build_canonical_mapping_regex, check_mapping_downgrade_violation, detect_model_replacements,
    normalize_comparison_key, normalize_model_name, validate_mapping_regex,
};
use aether_mcp::{register_all_tools, ToolContext, ToolRegistry};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

async fn spawn_mock_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

fn build_context(base_url: &str) -> (ToolRegistry, ToolContext) {
    let mut registry = ToolRegistry::new();
    register_all_tools(&mut registry);
    let ctx = ToolContext {
        admin: AdminClient::new(base_url, "test-admin-token", None),
        backup_dir: None,
        default_upstream_proxy: None,
        registered_tools_count: registry.len(),
    };
    (registry, ctx)
}

// ============================================================================
// 1. model_normalizer unit/contract tests
// ============================================================================

#[test]
fn model_normalizer_rejects_lookaround_and_backreference_and_builds_canonical_regex() {
    // Reject PCRE lookarounds & backreferences
    for invalid in [
        r"^(?!.*mini).*gpt-6\.2.*$",
        r"^(?=.*opus)claude.*$",
        r"(?<=openai/)gpt-6\.2",
        r"(?<!mini-)gpt-6\.2",
        r"^(gpt)-\1$",
        r"[unterminated",
        "",
    ] {
        let err = validate_mapping_regex(invalid)
            .expect_err(&format!("expected `{invalid}` to be rejected"));
        assert!(!err.is_empty());
    }

    // Standard prefix-optional regex generation
    let glm_re = build_canonical_mapping_regex("zai-org/GLM-5.3-Flash");
    assert!(glm_re.starts_with("^(?:.*/)?"));
    assert!(glm_re.ends_with('$'));
    assert!(glm_re.contains(r"5\.3"));
    let compiled_glm = validate_mapping_regex(&glm_re).expect("valid Rust regex");
    assert!(compiled_glm.is_match("zai-org/GLM-5.3-Flash"));
    assert!(compiled_glm.is_match("glm-5.3-flash"));
    assert!(!compiled_glm.is_match("glm-5x3-flash"));
    assert!(!compiled_glm.is_match("glm-5.3-flash-lite"));

    let gpt_re = build_canonical_mapping_regex("openai/gpt-6.2-sol");
    let compiled_gpt = validate_mapping_regex(&gpt_re).expect("valid Rust regex");
    assert!(compiled_gpt.is_match("openai/gpt-6.2-sol"));
    assert!(compiled_gpt.is_match("gpt-6.2-sol"));
    assert!(!compiled_gpt.is_match("gpt-6x2-sol"));

    // Separator variant normalization
    assert_eq!(
        normalize_comparison_key("anthropic/claude-opus-4-6"),
        normalize_comparison_key("claude_opus_4.6")
    );
    assert_eq!(
        normalize_model_name("zai-org/GLM-5.3-Flash"),
        "glm-5.3-flash"
    );
}

#[test]
fn model_normalizer_blocks_tier_and_version_downgrades() {
    // High -> Low tier downgrades MUST be blocked
    assert!(check_mapping_downgrade_violation("gpt-6-astra", "gpt-6-luna").is_err());
    assert!(check_mapping_downgrade_violation("gpt-6.2-sol", "openai/gpt-6.2-luna").is_err());
    assert!(check_mapping_downgrade_violation("claude-opus-4-6", "claude-haiku-4-5").is_err());
    assert!(check_mapping_downgrade_violation("claude-opus-4-6", "claude-sonnet-4-6").is_err());
    assert!(check_mapping_downgrade_violation("gpt-4o", "gpt-4o-mini").is_err());

    // Major/minor version downgrades MUST be blocked
    assert!(check_mapping_downgrade_violation("gpt-6.2", "gpt-5.6").is_err());
    assert!(check_mapping_downgrade_violation("gpt-6.2-sol", "gpt-5.6-sol").is_err());
    assert!(
        check_mapping_downgrade_violation("claude-opus-4-6", r"^(?:.*/)?(?i)claude-opus-4-5$")
            .is_err()
    );

    // Broad wildcard blocked
    assert!(check_mapping_downgrade_violation("claude-opus-4-6", "^.*$").is_err());

    // Safe canonical vendor-prefix / same-version mappings MUST pass
    assert!(check_mapping_downgrade_violation(
        "gpt-6.2-sol",
        &build_canonical_mapping_regex("openai/gpt-6.2-sol")
    )
    .is_ok());
    assert!(check_mapping_downgrade_violation(
        "claude-opus-4-6",
        &build_canonical_mapping_regex("anthropic/claude-opus-4-6")
    )
    .is_ok());
}

#[test]
fn model_normalizer_pairs_generation_replacements() {
    let retired = vec![
        "gpt-5.6-sol".to_string(),
        "anthropic/claude-opus-4-5".to_string(),
        "zai-org/GLM-4.7-Flash".to_string(),
    ];
    let newly_added = vec![
        "gpt-6.2-sol".to_string(),
        "anthropic/claude-opus-4-6".to_string(),
        "zai-org/GLM-5.3-Flash".to_string(),
    ];

    let pairs = detect_model_replacements(&retired, &newly_added);
    assert_eq!(pairs.len(), 3);

    let gpt_pair = pairs
        .iter()
        .find(|p| p.retired_model == "gpt-5.6-sol")
        .expect("gpt replacement pair");
    assert_eq!(gpt_pair.replacement_model, "gpt-6.2-sol");
    assert_eq!(gpt_pair.family_slot, "gpt-<ver>-sol");
    assert_eq!(gpt_pair.confidence_level, "high");

    // Downgrade must NEVER be suggested as a replacement
    let downgrade_pairs = detect_model_replacements(
        &["gpt-6.2-sol".to_string()],
        &["gpt-5.6-sol".to_string(), "gpt-6.2-luna".to_string()],
    );
    assert!(downgrade_pairs.is_empty());
}

// ============================================================================
// 2. sync_provider_model_lifecycle tests (empty-key abort + stale/new/routing)
// ============================================================================

#[derive(Clone, Default)]
struct LifecycleMockState {
    keys: Arc<Mutex<Vec<Value>>>,
    provider_models: Arc<Mutex<Vec<Value>>>,
    deleted_model_ids: Arc<Mutex<Vec<String>>>,
    assigned_global_ids: Arc<Mutex<Vec<String>>>,
    routing_patch_calls: Arc<Mutex<usize>>,
    cache_invalidations: Arc<Mutex<usize>>,
}

fn build_lifecycle_mock(state: LifecycleMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|| async {
                Json(json!({
                    "id": "prov-1",
                    "name": "ThirdParty Relay",
                    "provider_type": "openai",
                    "provider_priority": 100
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get(|| async {
                Json(json!({
                    "endpoints": [{ "id": "ep-1", "api_format": "openai:chat" }]
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|State(st): State<LifecycleMockState>| async move {
                let keys = st.keys.lock().unwrap().clone();
                Json(json!({ "keys": keys, "total": keys.len() }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|State(st): State<LifecycleMockState>| async move {
                let models = st.provider_models.lock().unwrap().clone();
                Json(json!({ "models": models }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models/{mid}",
            delete(
                |State(st): State<LifecycleMockState>,
                 Path((_pid, mid)): Path<(String, String)>| async move {
                    st.deleted_model_ids.lock().unwrap().push(mid.clone());
                    st.provider_models
                        .lock()
                        .unwrap()
                        .retain(|m| m.get("id").and_then(Value::as_str) != Some(mid.as_str()));
                    Json(json!({ "deleted": mid }))
                },
            ),
        )
        .route(
            "/api/admin/providers/{pid}/assign-global-models",
            post(
                |State(st): State<LifecycleMockState>, Json(body): Json<Value>| async move {
                    if let Some(ids) = body.get("global_model_ids").and_then(Value::as_array) {
                        let mut guard = st.assigned_global_ids.lock().unwrap();
                        let mut pm = st.provider_models.lock().unwrap();
                        for id in ids.iter().filter_map(Value::as_str) {
                            guard.push(id.to_string());
                            if id == "gm-gpt-62-sol" {
                                pm.push(json!({
                                    "id": "pm-new-62",
                                    "provider_model_name": "gpt-6.2-sol",
                                    "global_model_id": "gm-gpt-62-sol"
                                }));
                            }
                        }
                    }
                    Json(json!({ "assigned": true }))
                },
            ),
        )
        .route(
            "/api/admin/models/global",
            get(|| async {
                Json(json!({
                    "models": [
                        {
                            "id": "gm-gpt-56-sol",
                            "name": "gpt-5.6-sol",
                            "display_name": "GPT 5.6 Sol",
                            "config": { "model_mappings": ["^(?:.*/)?(?i)gpt-5\\.6-sol$"] }
                        },
                        {
                            "id": "gm-gpt-62-sol",
                            "name": "gpt-6.2-sol",
                            "display_name": "GPT 6.2 Sol",
                            "config": { "model_mappings": ["^(?:.*/)?(?i)gpt-6\\.2-sol$"] }
                        }
                    ]
                }))
            }),
        )
        .route(
            "/api/admin/routing/groups",
            get(|| async {
                Json(json!({
                    "items": [{
                        "id": "rg-prod",
                        "name": "Production",
                        "version": 4,
                        "config_json": {
                            "model_policies": [
                                { "model": "gpt-5.6-sol", "allowed_providers": ["prov-1"] }
                            ]
                        }
                    }]
                }))
            }),
        )
        .route(
            "/api/admin/routing/groups/{gid}",
            patch(|State(st): State<LifecycleMockState>| async move {
                *st.routing_patch_calls.lock().unwrap() += 1;
                Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<LifecycleMockState>| async move {
                *st.cache_invalidations.lock().unwrap() += 1;
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(state)
}

#[tokio::test]
async fn sync_provider_model_lifecycle_aborts_safely_when_active_keys_allowed_models_empty() {
    let state = LifecycleMockState::default();
    *state.keys.lock().unwrap() = vec![
        json!({ "id": "k1", "is_active": true, "allowed_models": [] }),
        json!({ "id": "k2", "is_active": true, "allowed_models": [] }),
    ];
    *state.provider_models.lock().unwrap() = vec![json!({
        "id": "pm-old-56",
        "provider_model_name": "gpt-5.6-sol",
        "global_model_id": "gm-gpt-56-sol"
    })];

    let (base_url, handle) = spawn_mock_router(build_lifecycle_mock(state.clone())).await;
    let (registry, ctx) = build_context(&base_url);
    let tool = registry
        .get("sync_provider_model_lifecycle")
        .expect("tool registered");

    let out = tool
        .call(
            &ctx,
            json!({
                "provider_id": "prov-1",
                "dry_run": false
            }),
        )
        .await
        .expect("tool call returns ToolOutput::error");

    assert!(out.is_error, "must abort with error when live models empty");
    assert_eq!(out.data["details"]["aborted_for_safety"], json!(true));
    assert!(
        state.deleted_model_ids.lock().unwrap().is_empty(),
        "must NEVER delete existing models when active keys have empty allowed_models"
    );

    handle.abort();
}

#[tokio::test]
async fn sync_provider_model_lifecycle_detects_stale_routing_warns_and_applies_sync() {
    let state = LifecycleMockState::default();
    *state.keys.lock().unwrap() = vec![json!({
        "id": "k1",
        "is_active": true,
        "allowed_models": ["gpt-6.2-sol"]
    })];
    *state.provider_models.lock().unwrap() = vec![json!({
        "id": "pm-old-56",
        "provider_model_name": "gpt-5.6-sol",
        "global_model_id": "gm-gpt-56-sol"
    })];

    let (base_url, handle) = spawn_mock_router(build_lifecycle_mock(state.clone())).await;
    let (registry, ctx) = build_context(&base_url);
    let tool = registry
        .get("sync_provider_model_lifecycle")
        .expect("tool registered");

    // 1. Dry-run preview
    let dry = tool
        .call(&ctx, json!({ "provider_id": "prov-1", "dry_run": true }))
        .await
        .expect("dry run succeeds");
    assert!(!dry.is_error);
    assert_eq!(
        dry.data["stale_provider_models"].as_array().unwrap().len(),
        1
    );
    assert_eq!(dry.data["new_upstream_models"].as_array().unwrap().len(), 1);
    assert_eq!(
        dry.data["suspected_replacements"][0]["retired_model"],
        json!("gpt-5.6-sol")
    );
    assert_eq!(
        dry.data["suspected_replacements"][0]["replacement_model"],
        json!("gpt-6.2-sol")
    );
    assert_eq!(
        dry.data["routing_impact_warnings"][0]["group_id"],
        json!("rg-prod")
    );
    assert!(state.deleted_model_ids.lock().unwrap().is_empty());

    // 2. Apply with dry_run=false (default clean_stale_from_routing=false -> warn only on routing)
    let applied = tool
        .call(&ctx, json!({ "provider_id": "prov-1", "dry_run": false }))
        .await
        .expect("apply succeeds");
    assert!(!applied.is_error);
    assert_eq!(
        *state.deleted_model_ids.lock().unwrap(),
        vec!["pm-old-56".to_string()]
    );
    assert_eq!(
        *state.assigned_global_ids.lock().unwrap(),
        vec!["gm-gpt-62-sol".to_string()]
    );
    assert_eq!(*state.routing_patch_calls.lock().unwrap(), 0);
    assert_eq!(*state.cache_invalidations.lock().unwrap(), 1);
    assert_eq!(applied.data["verification"]["verified"], json!(true));

    handle.abort();
}

// ============================================================================
// 3. merge_global_models strict execution order test
// ============================================================================

#[derive(Clone, Default)]
struct MergeMockState {
    call_log: Arc<Mutex<Vec<String>>>,
    variant_migrated: Arc<Mutex<bool>>,
}

#[tokio::test]
async fn merge_global_models_migrates_provider_models_before_deleting_variant() {
    let state = MergeMockState::default();
    let router = Router::new()
        .route(
            "/api/admin/models/global/{mid}",
            get(|Path(mid): Path<String>| async move {
                match mid.as_str() {
                    "gm-canon" => Json(json!({
                        "id": "gm-canon",
                        "name": "claude-opus-4-6",
                        "display_name": "Claude Opus 4.6",
                        "config": { "model_mappings": ["^(?:.*/)?(?i)claude-opus-4-6$"] }
                    })),
                    "gm-var" => Json(json!({
                        "id": "gm-var",
                        "name": "claude-opus-4.6",
                        "display_name": "Claude Opus 4.6 (dot)",
                        "config": { "model_mappings": ["^(?:.*/)?(?i)claude-opus-4\\.6$"] }
                    })),
                    _ => Json(json!({})),
                }
            })
            .patch(
                |State(st): State<MergeMockState>,
                 Path(mid): Path<String>,
                 Json(_body): Json<Value>| async move {
                    st.call_log
                        .lock()
                        .unwrap()
                        .push(format!("PATCH_GLOBAL:{mid}"));
                    Json(json!({ "id": mid, "updated": true }))
                },
            )
            .delete(
                |State(st): State<MergeMockState>, Path(mid): Path<String>| async move {
                    st.call_log
                        .lock()
                        .unwrap()
                        .push(format!("DELETE_GLOBAL:{mid}"));
                    Json(json!({ "deleted": mid }))
                },
            ),
        )
        .route(
            "/api/admin/models/global/{mid}/providers",
            get(
                |State(st): State<MergeMockState>, Path(mid): Path<String>| async move {
                    if mid == "gm-var" {
                        if *st.variant_migrated.lock().unwrap() {
                            return Json(json!({ "providers": [], "total": 0 }));
                        }
                        return Json(json!({
                            "providers": [{
                                "provider_id": "prov-a",
                                "provider_name": "Provider A",
                                "model_id": "pm-var-1",
                                "target_model": "anthropic/claude-opus-4.6"
                            }],
                            "total": 1
                        }));
                    }
                    Json(json!({
                        "providers": [{
                            "provider_id": "prov-a",
                            "provider_name": "Provider A",
                            "model_id": "pm-var-1",
                            "target_model": "anthropic/claude-opus-4.6"
                        }],
                        "total": 1
                    }))
                },
            ),
        )
        .route(
            "/api/admin/models/global/{mid}/routing",
            get(|Path(mid): Path<String>| async move {
                Json(json!({ "global_model_id": mid, "candidates": [] }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models/{mid}",
            patch(
                |State(st): State<MergeMockState>,
                 Path((pid, mid)): Path<(String, String)>,
                 Json(body): Json<Value>| async move {
                    assert_eq!(body["global_model_id"], json!("gm-canon"));
                    *st.variant_migrated.lock().unwrap() = true;
                    st.call_log
                        .lock()
                        .unwrap()
                        .push(format!("MIGRATE_PM:{pid}/{mid}"));
                    Json(json!({ "id": mid, "global_model_id": "gm-canon" }))
                },
            ),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<MergeMockState>| async move {
                st.call_log
                    .lock()
                    .unwrap()
                    .push("INVALIDATE_CACHE".to_string());
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(state.clone());

    let (base_url, handle) = spawn_mock_router(router).await;
    let (registry, ctx) = build_context(&base_url);
    let tool = registry
        .get("merge_global_models")
        .expect("tool registered");

    let out = tool
        .call(
            &ctx,
            json!({
                "canonical_global_model_id": "gm-canon",
                "variant_global_model_ids": ["gm-var"],
                "dry_run": false
            }),
        )
        .await
        .expect("merge succeeds");
    assert!(!out.is_error);

    let log = state.call_log.lock().unwrap().clone();
    assert_eq!(
        log,
        vec![
            "MIGRATE_PM:prov-a/pm-var-1",
            "PATCH_GLOBAL:gm-canon",
            "DELETE_GLOBAL:gm-var",
            "INVALIDATE_CACHE",
        ],
        "strict merge order violated: {log:?}"
    );

    handle.abort();
}

// ============================================================================
// 4. manage_routing_profile tests (incremental merge + expected_version + dry-run before publish)
// ============================================================================

#[derive(Clone, Default)]
struct RoutingMockState {
    call_log: Arc<Mutex<Vec<String>>>,
    last_patch_body: Arc<Mutex<Option<Value>>>,
    last_dry_run_body: Arc<Mutex<Option<Value>>>,
    fail_dry_run: Arc<Mutex<bool>>,
    published: Arc<Mutex<bool>>,
}

fn build_routing_mock(state: RoutingMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/routing/groups/{gid}",
            get(
                |State(st): State<RoutingMockState>, Path(gid): Path<String>| async move {
                    let pub_at = if *st.published.lock().unwrap() {
                        json!(1700000100)
                    } else {
                        Value::Null
                    };
                    Json(json!({
                        "id": gid,
                        "name": "Main Group",
                        "version": 7,
                        "published_at": pub_at,
                        "config_json": {
                            "user_visible": true,
                            "billing_multiplier": 1.25,
                            "default_policy": {
                                "scheduling_mode": "round_robin",
                                "priority_mode": "provider",
                                "sticky_key_attempts": 2,
                                "enable_cf_heartbeat": true,
                                "cancel_on_client_disconnect": true
                            },
                            "model_policies": [
                                {
                                    "model": "claude-opus-4-6",
                                    "allowed_providers": ["prov-keep"]
                                }
                            ],
                            "rules": [
                                {
                                    "id": "rule-keep",
                                    "priority": 10,
                                    "enabled": true
                                }
                            ]
                        }
                    }))
                },
            )
            .patch(
                |State(st): State<RoutingMockState>, Json(body): Json<Value>| async move {
                    st.call_log.lock().unwrap().push("PATCH_GROUP".to_string());
                    *st.last_patch_body.lock().unwrap() = Some(body.clone());
                    Json(json!({
                        "id": "rg-1",
                        "version": 8,
                        "config_json": body["config_json"]
                    }))
                },
            ),
        )
        .route(
            "/api/admin/routing/groups/{gid}/dry-run",
            post(
                |State(st): State<RoutingMockState>, Json(body): Json<Value>| async move {
                    st.call_log
                        .lock()
                        .unwrap()
                        .push("DRY_RUN_GROUP".to_string());
                    *st.last_dry_run_body.lock().unwrap() = Some(body.clone());
                    if body
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "detail": "model must not be empty" })),
                        );
                    }
                    if *st.fail_dry_run.lock().unwrap() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "detail": "simulated dry-run failure" })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "candidate_preview": { "status": "policy_only" },
                            "patch_summary": { "failed_action": null }
                        })),
                    )
                },
            ),
        )
        .route(
            "/api/admin/routing/groups/{gid}/publish",
            post(|State(st): State<RoutingMockState>| async move {
                st.call_log
                    .lock()
                    .unwrap()
                    .push("PUBLISH_GROUP".to_string());
                *st.published.lock().unwrap() = true;
                Json(json!({ "id": "rg-1", "version": 8, "published_at": 1700000100 }))
            }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<RoutingMockState>| async move {
                st.call_log
                    .lock()
                    .unwrap()
                    .push("INVALIDATE_CACHE".to_string());
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(state)
}

#[tokio::test]
async fn manage_routing_profile_merges_incrementally_passes_expected_version_and_dry_runs_before_publish(
) {
    let state = RoutingMockState::default();
    let (base_url, handle) = spawn_mock_router(build_routing_mock(state.clone())).await;
    let (registry, ctx) = build_context(&base_url);
    let tool = registry
        .get("manage_routing_profile")
        .expect("tool registered");

    let out = tool
        .call(
            &ctx,
            json!({
                "action": "update_and_publish",
                "group_id": "rg-1",
                "config_patch": {
                    "sticky_key_attempts": 3,
                    "model_policies": [
                        {
                            "model": "gpt-6.2-sol",
                            "allowed_providers": ["prov-fast"]
                        }
                    ]
                },
                "dry_run": false
            }),
        )
        .await
        .expect("update_and_publish succeeds");
    assert!(!out.is_error);

    // Verify expected_version & incremental merge preservation
    let patch_body = state
        .last_patch_body
        .lock()
        .unwrap()
        .clone()
        .expect("PATCH called");
    assert_eq!(patch_body["expected_version"], json!(7));
    let cfg = &patch_body["config_json"];
    assert_eq!(cfg["billing_multiplier"], json!(1.25));
    assert_eq!(cfg["default_policy"]["sticky_key_attempts"], json!(3));
    assert_eq!(
        cfg["default_policy"]["enable_cf_heartbeat"],
        json!(true),
        "unmentioned default_policy fields must be preserved"
    );
    assert_eq!(
        cfg["model_policies"].as_array().unwrap().len(),
        2,
        "untouched model_policies entry (`claude-opus-4-6`) must be preserved"
    );
    assert_eq!(
        cfg["rules"][0]["id"],
        json!("rule-keep"),
        "untouched rules must be preserved"
    );

    // Verify non-empty model body sent to dry-run
    let dry_body = state
        .last_dry_run_body
        .lock()
        .unwrap()
        .clone()
        .expect("dry-run called");
    assert_eq!(dry_body["model"], json!("gpt-6.2-sol"));

    // Verify strict order: PATCH -> DRY_RUN -> PUBLISH -> INVALIDATE_CACHE
    assert_eq!(
        *state.call_log.lock().unwrap(),
        vec![
            "PATCH_GROUP",
            "DRY_RUN_GROUP",
            "PUBLISH_GROUP",
            "INVALIDATE_CACHE",
        ]
    );

    // Verify failed dry-run aborts before publish
    let fail_state = RoutingMockState::default();
    *fail_state.fail_dry_run.lock().unwrap() = true;
    let (fail_url, fail_handle) = spawn_mock_router(build_routing_mock(fail_state.clone())).await;
    let (fail_reg, fail_ctx) = build_context(&fail_url);
    let fail_tool = fail_reg.get("manage_routing_profile").unwrap();
    let fail_out = fail_tool
        .call(
            &fail_ctx,
            json!({
                "action": "update_and_publish",
                "group_id": "rg-1",
                "config_patch": { "sticky_key_attempts": 4 },
                "dry_run_models": ["gpt-6.2-sol"],
                "dry_run": false
            }),
        )
        .await
        .expect("returns ToolOutput::error");
    assert!(fail_out.is_error);
    assert!(
        !*fail_state.published.lock().unwrap(),
        "publish must NOT run when dry-run fails"
    );

    handle.abort();
    fail_handle.abort();
}

// ============================================================================
// 5. tune_provider_scheduling tests (mutex presets + OAuth exempt + pool_advanced deep merge)
// ============================================================================

#[derive(Clone, Default)]
struct SchedulingMockState {
    patched_providers: Arc<Mutex<Vec<(String, Value)>>>,
}

#[tokio::test]
async fn tune_provider_scheduling_enforces_mutex_presets_oauth_exemption_and_deep_merge() {
    let state = SchedulingMockState::default();
    let router = Router::new()
        .route(
            "/api/admin/pool/scheduling-presets",
            get(|| async {
                Json(json!({
                    "presets": [
                        { "name": "cache_affinity", "mutex_group": "distribution_mode" },
                        { "name": "lru", "mutex_group": "distribution_mode" },
                        { "name": "load_balance", "mutex_group": "distribution_mode" },
                        { "name": "latency_first", "mutex_group": "distribution_mode" },
                        { "name": "health_first", "mutex_group": "distribution_mode" },
                        { "name": "recent_refresh", "mutex_group": null }
                    ]
                }))
            }),
        )
        .route(
            "/api/admin/providers/summary",
            get(|| async {
                Json(json!({
                    "items": [
                        { "id": "p-codex", "name": "Codex OAuth", "provider_type": "codex", "provider_priority": 17 },
                        { "id": "p-claude", "name": "Claude Code", "provider_type": "claude_code", "provider_priority": 33 },
                        { "id": "p-relay-a", "name": "Relay A", "provider_type": "openai", "provider_priority": 14 },
                        { "id": "p-relay-b", "name": "Relay B", "provider_type": "anthropic", "provider_priority": 63 }
                    ],
                    "total": 4
                }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|Path(pid): Path<String>| async move {
                Json(json!({
                    "id": pid,
                    "name": "Relay A",
                    "provider_type": "openai",
                    "provider_priority": 14,
                    "pool_advanced": {
                        "cooldown_seconds": 45,
                        "nested": {
                            "keep_me": true,
                            "replace_me": 1
                        }
                    },
                    "failover_rules": {
                        "max_attempts": 3
                    }
                }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch(
                |State(st): State<SchedulingMockState>,
                 Path(pid): Path<String>,
                 Json(body): Json<Value>| async move {
                    st.patched_providers
                        .lock()
                        .unwrap()
                        .push((pid.clone(), body));
                    Json(json!({ "id": pid, "updated": true }))
                },
            ),
        )
        .route(
            "/api/admin/providers/{pid}/pool-status",
            get(|Path(pid): Path<String>| async move {
                Json(json!({ "provider_id": pid, "active_keys": 5 }))
            }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|| async { Json(json!({ "invalidated": true })) }),
        )
        .with_state(state.clone());

    let (base_url, handle) = spawn_mock_router(router).await;
    let (registry, ctx) = build_context(&base_url);
    let tool = registry
        .get("tune_provider_scheduling")
        .expect("tool registered");

    // 5a. Conflicting scheduling_presets in same mutex_group MUST be rejected
    let conflict = tool
        .call(
            &ctx,
            json!({
                "action": "update_provider",
                "provider_id": "p-relay-a",
                "pool_advanced": {
                    "scheduling_presets": [
                        { "preset": "cache_affinity", "enabled": true },
                        { "preset": "lru", "enabled": true }
                    ]
                },
                "dry_run": false
            }),
        )
        .await
        .expect("returns ToolOutput::error");
    assert!(conflict.is_error, "mutex preset conflict must be blocked");
    assert_eq!(
        conflict.data["details"]["mutex_group"],
        json!("distribution_mode")
    );
    assert!(
        state.patched_providers.lock().unwrap().is_empty(),
        "must not PATCH provider on mutex conflict"
    );

    // 5b. Deep merge of pool_advanced + CF 524 safe timeouts
    let merged_out = tool
        .call(
            &ctx,
            json!({
                "action": "update_provider",
                "provider_id": "p-relay-a",
                "pool_advanced": {
                    "nested": { "replace_me": 99 },
                    "scheduling_presets": [
                        { "preset": "cache_affinity", "enabled": true },
                        { "preset": "recent_refresh", "enabled": true }
                    ]
                },
                "apply_cf_524_safe_timeouts": true,
                "dry_run": false
            }),
        )
        .await
        .expect("deep merge succeeds");
    assert!(!merged_out.is_error);
    {
        let patches = state.patched_providers.lock().unwrap();
        assert_eq!(patches.len(), 1);
        let (pid, body) = &patches[0];
        assert_eq!(pid, "p-relay-a");
        assert_eq!(body["pool_advanced"]["cooldown_seconds"], json!(45));
        assert_eq!(body["pool_advanced"]["nested"]["keep_me"], json!(true));
        assert_eq!(body["pool_advanced"]["nested"]["replace_me"], json!(99));
        assert_eq!(body["stream_first_byte_timeout"], json!(30.0));
        assert_eq!(body["request_timeout"], json!(90.0));
    }

    // 5c. tier_converge exempts OAuth fixed template providers (`codex`, `claude_code`)
    state.patched_providers.lock().unwrap().clear();
    let tier_out = tool
        .call(
            &ctx,
            json!({
                "action": "tier_converge",
                "dry_run": false
            }),
        )
        .await
        .expect("tier_converge succeeds");
    assert!(!tier_out.is_error);
    let exempted = tier_out.data["exempted_oauth_providers"]
        .as_array()
        .expect("exempted array");
    assert_eq!(exempted.len(), 2);

    let patched = state.patched_providers.lock().unwrap().clone();
    let patched_ids: Vec<&str> = patched.iter().map(|(id, _)| id.as_str()).collect();
    assert!(patched_ids.contains(&"p-relay-a"));
    assert!(patched_ids.contains(&"p-relay-b"));
    assert!(!patched_ids.contains(&"p-codex"), "codex must be exempted");
    assert!(
        !patched_ids.contains(&"p-claude"),
        "claude_code must be exempted"
    );
    let relay_a_patch = patched.iter().find(|(id, _)| id == "p-relay-a").unwrap();
    assert_eq!(relay_a_patch.1["provider_priority"], json!(10));
    let relay_b_patch = patched.iter().find(|(id, _)| id == "p-relay-b").unwrap();
    assert_eq!(relay_b_patch.1["provider_priority"], json!(50));

    handle.abort();
}

// ============================================================================
// 6. batch_manage_pool_keys tests (expected_total check + mismatch abort + full chunked execution)
// ============================================================================

#[derive(Clone, Default)]
struct BatchPoolMockState {
    resolve_bodies: Arc<Mutex<Vec<Value>>>,
    batch_action_chunks: Arc<Mutex<Vec<usize>>>,
    poll_count: Arc<Mutex<usize>>,
    force_resolve_mismatch: Arc<Mutex<bool>>,
}

fn build_batch_pool_mock(state: BatchPoolMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/pool/{pid}/keys",
            get(|Query(_q): Query<HashMap<String, String>>| async move {
                // Simulate 120 matching keys total, page 1 only returns 50 items
                let page_items: Vec<Value> = (1..=50)
                    .map(|i| json!({ "id": format!("k-{i}"), "status": "error" }))
                    .collect();
                Json(json!({
                    "total": 120,
                    "items": page_items
                }))
            }),
        )
        .route(
            "/api/admin/pool/{pid}/keys/resolve-selection",
            post(
                |State(st): State<BatchPoolMockState>, Json(body): Json<Value>| async move {
                    st.resolve_bodies.lock().unwrap().push(body);
                    let count = if *st.force_resolve_mismatch.lock().unwrap() {
                        118
                    } else {
                        120
                    };
                    let items: Vec<Value> = (1..=count)
                        .map(|i| json!({ "id": format!("k-{i}") }))
                        .collect();
                    Json(json!({
                        "total": count,
                        "items": items
                    }))
                },
            ),
        )
        .route(
            "/api/admin/pool/{pid}/keys/batch-action",
            post(
                |State(st): State<BatchPoolMockState>, Json(body): Json<Value>| async move {
                    let len = body["key_ids"].as_array().map(|a| a.len()).unwrap_or(0);
                    st.batch_action_chunks.lock().unwrap().push(len);
                    Json(json!({
                        "task_id": "task-batch-1",
                        "status": "pending"
                    }))
                },
            ),
        )
        .route(
            "/api/admin/pool/{pid}/keys/batch-delete-task/{tid}",
            get(|State(st): State<BatchPoolMockState>| async move {
                let mut c = st.poll_count.lock().unwrap();
                *c += 1;
                if *c == 1 {
                    Json(json!({ "task_id": "task-batch-1", "status": "running" }))
                } else {
                    Json(json!({ "task_id": "task-batch-1", "status": "completed", "done": true }))
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}/pool-status",
            get(|| async { Json(json!({ "active_keys": 0 })) }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|| async { Json(json!({ "invalidated": true })) }),
        )
        .with_state(state)
}

#[tokio::test]
async fn batch_manage_pool_keys_verifies_expected_total_aborts_on_mismatch_and_chunks_all_keys() {
    // 6a. Abort on resolve-selection count mismatch
    let mismatch_state = BatchPoolMockState::default();
    *mismatch_state.force_resolve_mismatch.lock().unwrap() = true;
    let (mismatch_url, mismatch_handle) =
        spawn_mock_router(build_batch_pool_mock(mismatch_state.clone())).await;
    let (reg, ctx) = build_context(&mismatch_url);
    let tool = reg.get("batch_manage_pool_keys").expect("tool registered");

    let mismatch_out = tool
        .call(
            &ctx,
            json!({
                "provider_id": "p-pool",
                "operation": "batch_action",
                "status": "error",
                "action": "disable",
                "dry_run": false
            }),
        )
        .await
        .expect("returns ToolOutput::error");
    assert!(mismatch_out.is_error, "must abort on count mismatch");
    assert_eq!(
        mismatch_out.data["details"]["aborted_for_mismatch"],
        json!(true)
    );
    assert_eq!(
        mismatch_state.resolve_bodies.lock().unwrap()[0]["expected_total"],
        json!(120),
        "must explicitly pass expected_total to resolve-selection"
    );
    assert!(
        mismatch_state
            .batch_action_chunks
            .lock()
            .unwrap()
            .is_empty(),
        "must NEVER execute batch_action after mismatch"
    );
    mismatch_handle.abort();

    // 6b. Happy path processes ALL 120 keys across 2 chunks (100 + 20) & polls async task
    let ok_state = BatchPoolMockState::default();
    let (ok_url, ok_handle) = spawn_mock_router(build_batch_pool_mock(ok_state.clone())).await;
    let (ok_reg, ok_ctx) = build_context(&ok_url);
    let ok_tool = ok_reg.get("batch_manage_pool_keys").unwrap();

    let ok_out = ok_tool
        .call(
            &ok_ctx,
            json!({
                "provider_id": "p-pool",
                "operation": "batch_action",
                "status": "error",
                "action": "disable",
                "dry_run": false
            }),
        )
        .await
        .expect("batch_action succeeds");
    assert!(!ok_out.is_error);
    assert_eq!(
        ok_state.resolve_bodies.lock().unwrap()[0]["expected_total"],
        json!(120)
    );
    assert_eq!(
        *ok_state.batch_action_chunks.lock().unwrap(),
        vec![100, 20],
        "must process all 120 resolved keys in chunks of 100, not truncate to 50"
    );
    assert!(
        *ok_state.poll_count.lock().unwrap() >= 2,
        "must poll async task_id to terminal completion"
    );

    ok_handle.abort();
}

// ============================================================================
// 7. reconcile_model_mappings test (broken regex detection + create/update/assign)
// ============================================================================

#[tokio::test]
async fn reconcile_model_mappings_reports_invalid_regex_and_applies_mappings() {
    let created_models = Arc::new(Mutex::new(Vec::<Value>::new()));
    let assigned = Arc::new(Mutex::new(Vec::<Value>::new()));
    let created_c = created_models.clone();
    let assigned_c = assigned.clone();

    let router = Router::new()
        .route(
            "/api/admin/models/global",
            get(|| async {
                Json(json!({
                    "models": [{
                        "id": "gm-broken",
                        "name": "gpt-6.2-sol",
                        "display_name": "GPT 6.2 Sol",
                        "config": {
                            "model_mappings": [
                                "^(?!.*mini)gpt-6\\.2-sol$",
                                "^(?:.*/)?(?i)gpt-6\\.2-sol$"
                            ]
                        }
                    }]
                }))
            })
            .post(move |Json(body): Json<Value>| {
                let created_c = created_c.clone();
                async move {
                    created_c.lock().unwrap().push(body.clone());
                    Json(json!({
                        "id": "gm-new-glm",
                        "name": body["name"],
                        "config": body["config"]
                    }))
                }
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|| async {
                Json(json!({
                    "keys": [{
                        "id": "k1",
                        "is_active": true,
                        "allowed_models": ["openai/gpt-6.2-sol", "zai-org/GLM-5.3-Flash"]
                    }],
                    "total": 1
                }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|| async { Json(json!({ "models": [] })) }),
        )
        .route(
            "/api/admin/providers/{pid}/assign-global-models",
            post(move |Json(body): Json<Value>| {
                let assigned_c = assigned_c.clone();
                async move {
                    assigned_c.lock().unwrap().push(body);
                    Json(json!({ "assigned": true }))
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}/mapping-preview",
            get(|| async { Json(json!({ "matched": 2 })) }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|| async { Json(json!({ "invalidated": true })) }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(|| async { Json(json!({ "updated": true })) }),
        );

    let (base_url, handle) = spawn_mock_router(router).await;
    let (registry, ctx) = build_context(&base_url);
    let tool = registry
        .get("reconcile_model_mappings")
        .expect("tool registered");

    let out = tool
        .call(
            &ctx,
            json!({
                "provider_id": "prov-chaos",
                "dry_run": false
            }),
        )
        .await
        .expect("reconcile succeeds");
    assert!(!out.is_error);
    assert_eq!(
        out.data["invalid_existing_regexes"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "broken lookaround regex in existing global_model must be reported"
    );
    assert_eq!(created_models.lock().unwrap().len(), 1);
    assert_eq!(
        created_models.lock().unwrap()[0]["name"],
        json!("glm-5.3-flash")
    );
    assert_eq!(assigned.lock().unwrap().len(), 1);
    let assigned_ids = assigned.lock().unwrap()[0]["global_model_ids"]
        .as_array()
        .unwrap()
        .clone();
    assert!(assigned_ids.contains(&json!("gm-broken")));
    assert!(assigned_ids.contains(&json!("gm-new-glm")));

    handle.abort();
}

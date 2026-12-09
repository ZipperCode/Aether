use super::responses::build_admin_providers_data_unavailable_response;
use crate::handlers::admin::request::{AdminAppState, AdminRequestContext};
use crate::handlers::admin::shared::{attach_admin_audit_response, query_param_value};
use crate::GatewayError;
use aether_data_contracts::repository::provider_catalog::{
    ProviderKeyDiagnosticsQuery, ProviderKeyDiagnosticsView,
};
use axum::{
    body::{Body, Bytes},
    http,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

const MAX_KEY_DIAGNOSTICS_PAGE_SIZE: usize = 200;
const DEFAULT_KEY_DIAGNOSTICS_PAGE_SIZE: usize = 50;
const MAX_CLEAR_KEY_IDS: usize = 500;

#[derive(Debug, Deserialize)]
struct AdminProviderKeyDiagnosticsClearRequest {
    #[serde(default)]
    key_ids: Vec<String>,
}

fn build_bad_request_response(detail: impl Into<String>) -> Response<Body> {
    (
        http::StatusCode::BAD_REQUEST,
        Json(json!({ "detail": detail.into() })),
    )
        .into_response()
}

fn is_provider_key_diagnostics_root(path: &str) -> bool {
    matches!(
        path,
        "/api/admin/provider-key-diagnostics" | "/api/admin/provider-key-diagnostics/"
    )
}

fn is_provider_key_diagnostics_clear_path(path: &str) -> bool {
    matches!(
        path,
        "/api/admin/provider-key-diagnostics/clear" | "/api/admin/provider-key-diagnostics/clear/"
    )
}

fn parse_diagnostics_view(raw: Option<String>) -> Result<ProviderKeyDiagnosticsView, String> {
    let Some(raw) = raw else {
        return Ok(ProviderKeyDiagnosticsView::Issues);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("issues") {
        return Ok(ProviderKeyDiagnosticsView::Issues);
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(ProviderKeyDiagnosticsView::All);
    }
    Err("view 仅支持 issues 或 all".to_string())
}

pub(crate) async fn maybe_build_local_admin_provider_key_diagnostics_response(
    state: &AdminAppState<'_>,
    request_context: &AdminRequestContext<'_>,
    request_body: Option<&Bytes>,
    route_kind: Option<&str>,
) -> Result<Option<Response<Body>>, GatewayError> {
    if route_kind == Some("list_provider_key_diagnostics")
        && request_context.method() == http::Method::GET
        && is_provider_key_diagnostics_root(request_context.path())
    {
        if !state.has_provider_catalog_data_reader() {
            return Ok(Some(build_admin_providers_data_unavailable_response()));
        }
        let query_string = request_context.query_string();
        let view = match parse_diagnostics_view(query_param_value(query_string, "view")) {
            Ok(view) => view,
            Err(message) => return Ok(Some(build_bad_request_response(message))),
        };
        let provider_id = query_param_value(query_string, "provider_id")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("all"));
        let search = query_param_value(query_string, "search")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let model = query_param_value(query_string, "model")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("all"));
        let page = query_param_value(query_string, "page")
            .and_then(|value| value.parse::<usize>().ok())
            .map(|value| value.max(1))
            .unwrap_or(1);
        let page_size = query_param_value(query_string, "page_size")
            .and_then(|value| value.parse::<usize>().ok())
            .map(|value| value.clamp(1, MAX_KEY_DIAGNOSTICS_PAGE_SIZE))
            .unwrap_or(DEFAULT_KEY_DIAGNOSTICS_PAGE_SIZE);
        let offset = page.saturating_sub(1).saturating_mul(page_size);

        let query = ProviderKeyDiagnosticsQuery {
            view,
            provider_id,
            search,
            model,
            offset,
            limit: page_size,
        };
        let result = state.list_provider_key_diagnostics_page(&query).await?;
        return Ok(Some(
            Json(json!({
                "items": result.items,
                "total": result.total,
                "page": page,
                "page_size": page_size,
            }))
            .into_response(),
        ));
    }

    if route_kind == Some("clear_provider_key_diagnostics")
        && request_context.method() == http::Method::POST
        && is_provider_key_diagnostics_clear_path(request_context.path())
    {
        if !state.has_provider_catalog_data_writer() {
            return Ok(Some(build_admin_providers_data_unavailable_response()));
        }
        let Some(request_body) = request_body else {
            return Ok(Some(build_bad_request_response("请求体不能为空")));
        };
        let payload =
            match serde_json::from_slice::<AdminProviderKeyDiagnosticsClearRequest>(request_body) {
                Ok(payload) => payload,
                Err(_) => {
                    return Ok(Some(build_bad_request_response(
                        "请求体必须是合法的 JSON 对象",
                    )));
                }
            };

        let mut deduped_key_ids = Vec::new();
        let mut seen_key_ids = BTreeSet::new();
        for raw_key_id in payload.key_ids {
            let trimmed = raw_key_id.trim();
            if !trimmed.is_empty() && seen_key_ids.insert(trimmed.to_string()) {
                deduped_key_ids.push(trimmed.to_string());
            }
        }
        if deduped_key_ids.is_empty() {
            return Ok(Some(build_bad_request_response("请至少指定一个 key_id")));
        }
        if deduped_key_ids.len() > MAX_CLEAR_KEY_IDS {
            return Ok(Some(build_bad_request_response(format!(
                "单次最多清除 {MAX_CLEAR_KEY_IDS} 个 key_ids"
            ))));
        }

        let audit_target = if deduped_key_ids.len() == 1 {
            deduped_key_ids[0].clone()
        } else {
            format!("keys:{}", deduped_key_ids.len())
        };
        let cleared = state
            .clear_provider_key_diagnostics(&deduped_key_ids)
            .await?;
        return Ok(Some(attach_admin_audit_response(
            Json(json!({
                "cleared": cleared,
                "message": format!("已清除 {cleared} 条 Key 诊断记录"),
            }))
            .into_response(),
            "admin_provider_key_diagnostics_cleared",
            "clear_provider_key_diagnostics",
            "provider_key_diagnostics",
            &audit_target,
        )));
    }

    Ok(None)
}

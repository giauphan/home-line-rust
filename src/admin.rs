use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::auth::{AuthManager, SanitizedTenantView, TenantConfig};
use crate::config::{LineMap, Settings};
use crate::security::constant_time_eq;
use crate::tunnel::{AgentInfoView, TunnelHub};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
pub struct AdminContext {
    pub settings: Arc<Settings>,
    pub lines: LineMap,
    pub active_line_id: Arc<RwLock<String>>,
    pub auth: Arc<AuthManager>,
    pub hub: Arc<TunnelHub>,
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub version: &'static str,
    pub tunnel_agents: usize,
}

#[derive(Serialize)]
pub struct AdminStatsResponse {
    pub version: &'static str,
    pub active_line: String,
    pub block_private_egress: bool,
    pub configured_lines: Vec<String>,
    pub tunnel_agents: Vec<AgentInfoView>,
    pub banned_ips: usize,
    pub tenants: Vec<SanitizedTenantView>,
}

#[derive(Deserialize)]
pub struct SwitchLineRequest {
    pub active_line: String,
}

#[derive(Serialize)]
struct ApiMessage {
    ok: bool,
    message: String,
}

fn verify_admin(headers: &HeaderMap, expected_token: &str) -> Result<(), Response> {
    let expected = expected_token.trim();
    if expected.is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiMessage {
                ok: false,
                message: "admin API disabled (ADMIN_TOKEN not configured)".to_string(),
            }),
        )
            .into_response());
    }

    let provided = headers
        .get("x-admin-token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
        })
        .unwrap_or("");

    if !constant_time_eq(provided.trim().as_bytes(), expected.as_bytes()) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ApiMessage {
                ok: false,
                message: "invalid admin token".to_string(),
            }),
        )
            .into_response());
    }
    Ok(())
}

pub async fn healthz_handler(State(ctx): State<AdminContext>) -> impl IntoResponse {
    let agents = ctx.hub.agent_count().await;
    (
        StatusCode::OK,
        Json(HealthResponse {
            ok: true,
            version: APP_VERSION,
            tunnel_agents: agents,
        }),
    )
}

pub async fn admin_stats_handler(State(ctx): State<AdminContext>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_admin(&headers, &ctx.settings.admin_token) {
        return resp;
    }
    let active_line = ctx.active_line_id.read().await.clone();
    let mut configured_lines: Vec<String> = ctx
        .lines
        .read()
        .await
        .values()
        .map(|l| l.id.clone())
        .collect();
    configured_lines.sort();
    let tunnel_agents = ctx.hub.list_agents().await;
    let tenants = ctx.auth.list_sanitized();
    let banned_ips = ctx.auth.banned_ip_count();

    (
        StatusCode::OK,
        Json(AdminStatsResponse {
            version: APP_VERSION,
            active_line,
            block_private_egress: ctx.settings.block_private_egress,
            configured_lines,
            tunnel_agents,
            banned_ips,
            tenants,
        }),
    )
        .into_response()
}

pub async fn admin_list_users_handler(
    State(ctx): State<AdminContext>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = verify_admin(&headers, &ctx.settings.admin_token) {
        return resp;
    }
    (StatusCode::OK, Json(ctx.auth.list_sanitized())).into_response()
}

pub async fn admin_upsert_user_handler(
    State(ctx): State<AdminContext>,
    headers: HeaderMap,
    Json(payload): Json<TenantConfig>,
) -> Response {
    if let Err(resp) = verify_admin(&headers, &ctx.settings.admin_token) {
        return resp;
    }
    match ctx.auth.upsert_user(payload, true) {
        Ok(()) => (
            StatusCode::OK,
            Json(ApiMessage {
                ok: true,
                message: "tenant saved".to_string(),
            }),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiMessage {
                ok: false,
                message: e,
            }),
        )
            .into_response(),
    }
}

pub async fn admin_delete_user_handler(
    State(ctx): State<AdminContext>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Response {
    if let Err(resp) = verify_admin(&headers, &ctx.settings.admin_token) {
        return resp;
    }
    match ctx.auth.remove_user(&username, true) {
        Ok(true) => (
            StatusCode::OK,
            Json(ApiMessage {
                ok: true,
                message: format!("removed '{username}'"),
            }),
        )
            .into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ApiMessage {
                ok: false,
                message: format!("user '{username}' not found"),
            }),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiMessage {
                ok: false,
                message: e,
            }),
        )
            .into_response(),
    }
}

pub async fn admin_reset_quota_handler(
    State(ctx): State<AdminContext>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Response {
    if let Err(resp) = verify_admin(&headers, &ctx.settings.admin_token) {
        return resp;
    }
    if ctx.auth.reset_quota(&username) {
        (
            StatusCode::OK,
            Json(ApiMessage {
                ok: true,
                message: format!("reset quota counters for '{username}'"),
            }),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(ApiMessage {
                ok: false,
                message: format!("user '{username}' not found"),
            }),
        )
            .into_response()
    }
}

pub async fn admin_switch_line_handler(
    State(ctx): State<AdminContext>,
    headers: HeaderMap,
    Json(req): Json<SwitchLineRequest>,
) -> Response {
    if let Err(resp) = verify_admin(&headers, &ctx.settings.admin_token) {
        return resp;
    }
    let next = req.active_line.trim().to_string();
    *ctx.active_line_id.write().await = next.clone();
    (
        StatusCode::OK,
        Json(ApiMessage {
            ok: true,
            message: format!("active_line switched to '{next}'"),
        }),
    )
        .into_response()
}

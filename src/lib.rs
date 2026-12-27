#![forbid(unsafe_code)]

pub mod admin;
pub mod auth;
pub mod config;
pub mod dial;
pub mod local_proxy;
pub mod pool;
pub mod proxy_codec;
pub mod security;
pub mod socks5_proxy;
pub mod tunnel;
pub mod tunnel_agent;
pub mod tunnel_proto;
pub mod vless;
pub mod watchdog;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, RwLock, Semaphore};
use tokio::task::JoinHandle;

use crate::admin::{
    admin_delete_user_handler, admin_list_users_handler, admin_reset_quota_handler,
    admin_stats_handler, admin_switch_line_handler, admin_upsert_user_handler, healthz_handler,
    AdminContext,
};
use crate::auth::AuthManager;
use crate::config::{spawn_config_refresher, LineMap, Settings};
use crate::dial::Dialer;
use crate::local_proxy::{
    run_http_proxy_on_listener, run_socks5_proxy_on_listener, ProxyRuntimeDeps,
};
use crate::pool::{build_tls_connector, WarmPool};
use crate::tunnel::{spawn_tunnel_agent, TunnelHub};
use crate::watchdog::Watchdog;

const INDEX_HTML: &str = "<!doctype html><title>Notes</title><h1>Notes</h1><p>Personal notes service. Nothing to see here.</p><!-- relay-entry-rs -->";

#[derive(Clone)]
struct AppState {
    lines: LineMap,
    dialer: Arc<Dialer>,
    hub: Arc<TunnelHub>,
}

#[derive(Clone)]
pub struct RunningServerHandle {
    pub main_addr: SocketAddr,
    pub http_proxy_addr: Option<SocketAddr>,
    pub socks_proxy_addr: Option<SocketAddr>,
    pub auth: Arc<AuthManager>,
    pub hub: Arc<TunnelHub>,
}

async fn tunnel_ws_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if !state.hub.is_enabled() {
        return (StatusCode::FORBIDDEN, "tunnel hub disabled").into_response();
    }
    let secret = headers
        .get("x-tunnel-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !state.hub.verify_secret(secret) {
        return (StatusCode::UNAUTHORIZED, "invalid tunnel secret").into_response();
    }
    let raw_agent_id = headers
        .get("x-agent-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("home-default");
    let agent_id = sanitize_agent_id(raw_agent_id);

    let Ok(ws_upgrade) = ws else {
        return (StatusCode::BAD_REQUEST, "websocket upgrade required").into_response();
    };
    let hub = state.hub.clone();
    ws_upgrade.on_upgrade(move |socket| hub.handle_agent_ws(agent_id, socket))
}

fn sanitize_agent_id(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "home-default".to_string()
    } else {
        cleaned
    }
}

async fn route_handler(
    State(state): State<AppState>,
    uri: Uri,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let path = uri.path().to_string();

    if let Ok(ws_upgrade) = ws {
        let line = state.lines.read().await.get(&path).cloned();
        match line {
            Some(line) => {
                let dialer = state.dialer.clone();
                return ws_upgrade
                    .on_upgrade(move |socket| vless::handle_socket(socket, line, dialer));
            }
            None => return StatusCode::NOT_FOUND.into_response(),
        }
    }

    (StatusCode::OK, Html(INDEX_HTML)).into_response()
}

pub async fn spawn_server_with_handle(
    settings: Arc<Settings>,
    active_line_id: Arc<RwLock<String>>,
    exit_on_selfheal: bool,
    shutdown: oneshot::Receiver<()>,
) -> Result<(RunningServerHandle, JoinHandle<Result<(), String>>), String> {
    let lines: LineMap = Arc::new(RwLock::new(HashMap::new()));
    let connector = build_tls_connector()?;
    let pool = WarmPool::new(&settings, connector.clone());
    let watchdog = Watchdog::new(&settings, exit_on_selfheal);
    let dialer = Dialer::new(settings.clone(), pool.clone(), watchdog);
    let egress_policy = Arc::new(settings.build_egress_policy());
    let hub = TunnelHub::new(settings.tunnel_secret.clone());

    let users_file = if settings.users_file.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(settings.users_file.trim()))
    };
    let auth = AuthManager::new(
        &settings.proxy_user,
        &settings.proxy_pass,
        users_file,
        settings.auth_max_failures,
        settings.auth_ban_secs,
    );
    let global_sem = Arc::new(Semaphore::new(settings.max_global_conns.max(8)));

    let refresher_handle = {
        let pool_for_reload = pool.clone();
        spawn_config_refresher(settings.clone(), lines.clone(), move |line_list| {
            let p = pool_for_reload.clone();
            tokio::spawn(async move {
                p.sync_pools(&line_list).await;
            });
        })
    };

    let sweeper_handle = {
        let pool_sweep = pool.clone();
        let lines_sweep = lines.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(20));
            loop {
                ticker.tick().await;
                let active: Vec<_> = lines_sweep.read().await.values().cloned().collect();
                pool_sweep.sync_pools(&active).await;
            }
        })
    };

    let probe_handle = dialer.spawn_self_probe(lines.clone());
    let agent_handle = spawn_tunnel_agent(settings.clone(), egress_policy.clone(), connector);

    let proxy_bind_ip = if settings.allow_lan && !settings.bind_ephemeral_for_test {
        [0, 0, 0, 0]
    } else {
        [127, 0, 0, 1]
    };

    let proxy_deps = ProxyRuntimeDeps {
        settings: settings.clone(),
        lines: lines.clone(),
        active_line_id: active_line_id.clone(),
        dialer: dialer.clone(),
        auth: auth.clone(),
        hub: hub.clone(),
        egress_policy,
        global_sem,
    };

    let (http_proxy_addr, http_proxy_handle) =
        if settings.local_http_port > 0 || settings.bind_ephemeral_for_test {
            let p = if settings.bind_ephemeral_for_test {
                0
            } else {
                settings.local_http_port
            };
            let addr = SocketAddr::from((proxy_bind_ip, p));
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|e| format!("HTTP proxy bind {addr} failed: {e}"))?;
            let bound = listener
                .local_addr()
                .map_err(|e| format!("HTTP proxy local_addr error: {e}"))?;
            let deps_c = proxy_deps.clone();
            let h = tokio::spawn(async move {
                if let Err(e) = run_http_proxy_on_listener(listener, deps_c).await {
                    eprintln!("{e}");
                }
            });
            (Some(bound), Some(h))
        } else {
            (None, None)
        };

    let (socks_proxy_addr, socks_proxy_handle) =
        if settings.local_socks_port > 0 || settings.bind_ephemeral_for_test {
            let p = if settings.bind_ephemeral_for_test {
                0
            } else {
                settings.local_socks_port
            };
            let addr = SocketAddr::from((proxy_bind_ip, p));
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|e| format!("SOCKS5 proxy bind {addr} failed: {e}"))?;
            let bound = listener
                .local_addr()
                .map_err(|e| format!("SOCKS5 proxy local_addr error: {e}"))?;
            let deps_c = proxy_deps;
            let h = tokio::spawn(async move {
                if let Err(e) = run_socks5_proxy_on_listener(listener, deps_c).await {
                    eprintln!("{e}");
                }
            });
            (Some(bound), Some(h))
        } else {
            (None, None)
        };

    let admin_ctx = AdminContext {
        settings: settings.clone(),
        lines: lines.clone(),
        active_line_id,
        auth: auth.clone(),
        hub: hub.clone(),
    };

    let state = AppState {
        lines,
        dialer,
        hub: hub.clone(),
    };

    let admin_router = Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/_admin/stats", get(admin_stats_handler))
        .route(
            "/_admin/users",
            get(admin_list_users_handler).post(admin_upsert_user_handler),
        )
        .route(
            "/_admin/users/{username}",
            delete(admin_delete_user_handler),
        )
        .route(
            "/_admin/users/{username}/reset-quota",
            post(admin_reset_quota_handler),
        )
        .route("/_admin/switch-line", post(admin_switch_line_handler))
        .with_state(admin_ctx);

    let app = Router::new()
        .route("/_tunnel/ws", get(tunnel_ws_handler))
        .route("/", any(route_handler))
        .route("/{*path}", any(route_handler))
        .with_state(state)
        .merge(admin_router);

    let main_ip = if settings.bind_ephemeral_for_test {
        [127, 0, 0, 1]
    } else {
        [0, 0, 0, 0]
    };
    let main_p = if settings.bind_ephemeral_for_test {
        0
    } else {
        settings.port
    };
    let main_bind = SocketAddr::from((main_ip, main_p));
    let listener = TcpListener::bind(main_bind)
        .await
        .map_err(|e| format!("Failed to bind port {main_p}: {e}"))?;
    let main_addr = listener
        .local_addr()
        .map_err(|e| format!("Failed reading main local_addr: {e}"))?;

    println!("listening on {main_addr}");

    let handle_info = RunningServerHandle {
        main_addr,
        http_proxy_addr,
        socks_proxy_addr,
        auth,
        hub,
    };

    let join = tokio::spawn(async move {
        let res = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.await;
            })
            .await
            .map_err(|e| format!("server error: {e}"));

        if let Some(h) = refresher_handle {
            h.abort();
        }
        sweeper_handle.abort();
        if let Some(h) = probe_handle {
            h.abort();
        }
        if let Some(h) = agent_handle {
            h.abort();
        }
        if let Some(h) = http_proxy_handle {
            h.abort();
        }
        if let Some(h) = socks_proxy_handle {
            h.abort();
        }
        res
    });

    Ok((handle_info, join))
}

pub async fn run_server(
    settings: Arc<Settings>,
    active_line_id: Arc<RwLock<String>>,
    exit_on_selfheal: bool,
    shutdown: oneshot::Receiver<()>,
) -> Result<(), String> {
    let (_info, join) =
        spawn_server_with_handle(settings, active_line_id, exit_on_selfheal, shutdown).await?;
    join.await
        .map_err(|e| format!("server task join error: {e}"))?
}

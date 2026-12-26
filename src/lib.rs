pub mod config;
pub mod dial;
pub mod local_proxy;
pub mod pool;
pub mod vless;
pub mod watchdog;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use tokio::sync::{oneshot, RwLock};

use crate::config::{spawn_config_refresher, LineMap, Settings};
use crate::dial::Dialer;
use crate::local_proxy::{run_http_proxy, run_socks5_proxy, ProxyAuth};
use crate::pool::{build_tls_connector, WarmPool};
use crate::watchdog::Watchdog;

const INDEX_HTML: &str = "<!doctype html><title>Notes</title><h1>Notes</h1><p>Personal notes service. Nothing to see here.</p><!-- relay-entry-rs -->";

#[derive(Clone)]
struct AppState {
    lines: LineMap,
    dialer: Arc<Dialer>,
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

/// Run VLESS-over-WS + optional local HTTP & SOCKS5 proxy servers until `shutdown` resolves.
pub async fn run_server(
    settings: Arc<Settings>,
    active_line_id: Arc<RwLock<String>>,
    exit_on_selfheal: bool,
    shutdown: oneshot::Receiver<()>,
) -> Result<(), String> {
    let lines: LineMap = Arc::new(RwLock::new(HashMap::new()));
    let connector = build_tls_connector();
    let pool = WarmPool::new(&settings, connector);
    let watchdog = Watchdog::new(&settings, exit_on_selfheal);
    let dialer = Dialer::new(settings.clone(), pool.clone(), watchdog);

    // Hot-reload CONFIG_URL (supports both local JSON file and remote HTTP/HTTPS URL).
    let refresher_handle = {
        let pool_for_reload = pool.clone();
        spawn_config_refresher(settings.clone(), lines.clone(), move |line_list| {
            let p = pool_for_reload.clone();
            tokio::spawn(async move {
                p.sync_pools(&line_list).await;
            });
        })
    };

    // Periodic warm pool sweeper (every 20s).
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

    // Idle self-probe feeding the degrade watchdog.
    let probe_handle = dialer.spawn_self_probe(lines.clone());

    let bind_ip = if settings.allow_lan {
        [0, 0, 0, 0]
    } else {
        [127, 0, 0, 1]
    };

    let proxy_auth = ProxyAuth {
        user: settings.proxy_user.clone(),
        pass: settings.proxy_pass.clone(),
    };

    // Local HTTP/HTTPS proxy (e.g. 127.0.0.1:10809)
    let http_proxy_handle = if settings.local_http_port > 0 {
        let lines_c = lines.clone();
        let active_c = active_line_id.clone();
        let dialer_c = dialer.clone();
        let auth_c = proxy_auth.clone();
        let port = settings.local_http_port;
        Some(tokio::spawn(async move {
            if let Err(e) = run_http_proxy(bind_ip, port, lines_c, active_c, dialer_c, auth_c).await {
                eprintln!("{e}");
            }
        }))
    } else {
        None
    };

    // Local SOCKS5 proxy (e.g. 127.0.0.1:10808)
    let socks_proxy_handle = if settings.local_socks_port > 0 {
        let lines_c = lines.clone();
        let active_c = active_line_id.clone();
        let dialer_c = dialer.clone();
        let auth_c = proxy_auth;
        let port = settings.local_socks_port;
        Some(tokio::spawn(async move {
            if let Err(e) = run_socks5_proxy(bind_ip, port, lines_c, active_c, dialer_c, auth_c).await {
                eprintln!("{e}");
            }
        }))
    } else {
        None
    };

    let state = AppState { lines, dialer };
    let app = Router::new()
        .route("/", any(route_handler))
        .route("/{*path}", any(route_handler))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], settings.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Failed to bind port {}: {e}", settings.port))?;

    println!("listening on {}", settings.port);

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
    if let Some(h) = http_proxy_handle {
        h.abort();
    }
    if let Some(h) = socks_proxy_handle {
        h.abort();
    }

    res
}

mod config;
mod dial;
mod pool;
mod vless;
mod watchdog;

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
use tokio::sync::RwLock;

use crate::config::{load_dotenv, spawn_config_refresher, LineMap, Settings};
use crate::dial::Dialer;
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

#[tokio::main]
async fn main() {
    load_dotenv();
    let settings = Arc::new(Settings::from_env());
    let lines: LineMap = Arc::new(RwLock::new(HashMap::new()));
    let connector = build_tls_connector();
    let pool = WarmPool::new(&settings, connector);
    let watchdog = Watchdog::new(&settings);
    let dialer = Dialer::new(settings.clone(), pool.clone(), watchdog);

    // Hot-reload CONFIG_URL and sync warm TLS pools on every refresh.
    {
        let pool_for_reload = pool.clone();
        spawn_config_refresher(settings.clone(), lines.clone(), move |line_list| {
            let p = pool_for_reload.clone();
            tokio::spawn(async move {
                p.sync_pools(&line_list).await;
            });
        });
    }

    // Periodic warm pool sweeper (every 20s).
    {
        let pool_sweep = pool.clone();
        let lines_sweep = lines.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(20));
            loop {
                ticker.tick().await;
                let active: Vec<_> = lines_sweep.read().await.values().cloned().collect();
                pool_sweep.sync_pools(&active).await;
            }
        });
    }

    // Idle self-probe feeding the degrade watchdog.
    dialer.spawn_self_probe(lines.clone());

    let state = AppState { lines, dialer };
    let app = Router::new()
        .route("/", any(route_handler))
        .route("/{*path}", any(route_handler))
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], settings.port));
    println!("listening on {}", settings.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind TCP listener");
    axum::serve(listener, app).await.expect("server error");
}

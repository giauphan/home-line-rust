use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::RootCertStore;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::config::{Line, Settings};

#[allow(deprecated)]
pub fn build_tls_connector() -> Result<TlsConnector, String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("invalid TLS protocol versions: {e}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

pub async fn connect_tls(
    connector: &TlsConnector,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, String> {
    let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| "tcp connect timeout".to_string())?
        .map_err(|e| format!("tcp error: {e}"))?;
    let _ = tcp.set_nodelay(true);

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| format!("invalid server name {host}: {e}"))?;

    tokio::time::timeout(timeout, connector.connect(server_name, tcp))
        .await
        .map_err(|_| "tls handshake timeout".to_string())?
        .map_err(|e| format!("tls error: {e}"))
}

struct PoolEntry {
    stream: TlsStream<TcpStream>,
    born_at: Instant,
}

#[derive(Default)]
struct PoolState {
    pools: HashMap<String, Vec<PoolEntry>>,
    in_flight: HashMap<String, usize>,
}

pub struct WarmPool {
    enabled: bool,
    pool_size: usize,
    max_age: Duration,
    connector: TlsConnector,
    state: Mutex<PoolState>,
}

impl WarmPool {
    pub fn new(settings: &Settings, connector: TlsConnector) -> Arc<Self> {
        Arc::new(Self {
            enabled: settings.warm_pool && settings.warm_pool_size > 0,
            pool_size: settings.warm_pool_size,
            max_age: Duration::from_millis(settings.warm_max_age_ms),
            connector,
            state: Mutex::new(PoolState::default()),
        })
    }

    pub fn connector(&self) -> &TlsConnector {
        &self.connector
    }

    pub async fn acquire(self: &Arc<Self>, line: &Arc<Line>) -> Option<TlsStream<TcpStream>> {
        if !self.enabled {
            return None;
        }
        let key = line.warm_key();
        let now = Instant::now();
        let chosen = {
            let mut st = self.state.lock().await;
            let pool = st.pools.entry(key).or_default();
            let mut found = None;
            while let Some(entry) = pool.pop() {
                if now.duration_since(entry.born_at) <= self.max_age {
                    found = Some(entry.stream);
                    break;
                }
                drop(entry);
            }
            found
        };
        self.refill(line.clone()).await;
        chosen
    }

    pub async fn refill(self: &Arc<Self>, line: Arc<Line>) {
        if !self.enabled {
            return;
        }
        let key = line.warm_key();
        let to_spawn = {
            let mut st = self.state.lock().await;
            let pool_len = st.pools.entry(key.clone()).or_default().len();
            let inflight = st.in_flight.entry(key.clone()).or_insert(0);
            let total = pool_len + *inflight;
            if total >= self.pool_size {
                0
            } else {
                let need = self.pool_size - total;
                *inflight += need;
                need
            }
        };

        for _ in 0..to_spawn {
            let pool = self.clone();
            let line = line.clone();
            let key = key.clone();
            tokio::spawn(async move {
                let res = connect_tls(
                    &pool.connector,
                    &line.ur_host,
                    line.ur_port,
                    Duration::from_secs(15),
                )
                .await;
                let mut st = pool.state.lock().await;
                if let Some(cnt) = st.in_flight.get_mut(&key) {
                    *cnt = cnt.saturating_sub(1);
                }
                if let Ok(stream) = res {
                    if let Some(vec) = st.pools.get_mut(&key) {
                        if vec.len() < pool.pool_size {
                            vec.push(PoolEntry {
                                stream,
                                born_at: Instant::now(),
                            });
                        }
                    }
                }
            });
        }
    }

    pub async fn sync_pools(self: &Arc<Self>, lines: &[Arc<Line>]) {
        if !self.enabled {
            return;
        }
        let live: HashSet<String> = lines.iter().map(|l| l.warm_key()).collect();
        let now = Instant::now();
        {
            let mut st = self.state.lock().await;
            st.pools.retain(|k, _| live.contains(k));
            st.in_flight.retain(|k, _| live.contains(k));
            for vec in st.pools.values_mut() {
                vec.retain(|e| now.duration_since(e.born_at) <= self.max_age);
            }
        }
        for line in lines {
            self.refill(line.clone()).await;
        }
    }
}

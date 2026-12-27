use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as TungMsg;

use crate::config::Settings;
use crate::pool::connect_tls;
use crate::security::{safe_dial_direct, EgressError, EgressPolicy};
use crate::tunnel_proto::{
    TunnelFrame, ERR_CODE_FORBIDDEN, ERR_CODE_TIMEOUT, ERR_CODE_UNREACHABLE, MAX_FRAME_PAYLOAD,
};

const STREAM_CHAN_CAP: usize = 64;
const OUTBOUND_CHAN_CAP: usize = 256;
const PING_INTERVAL: Duration = Duration::from_secs(20);

type StreamSenderMap = Mutex<HashMap<u32, mpsc::Sender<Bytes>>>;

enum MaybeTls {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTls {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            MaybeTls::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTls {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            MaybeTls::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            MaybeTls::Plain(s) => Pin::new(s).poll_flush(cx),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            MaybeTls::Plain(s) => Pin::new(s).poll_shutdown(cx),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Spawns the resilient outbound Home Agent worker that connects from behind CGNAT
/// to a public VPS Hub (`ws://` or `wss://`) and executes egress dials safely.
pub fn spawn_tunnel_agent(
    settings: Arc<Settings>,
    egress_policy: Arc<EgressPolicy>,
    tls_connector: TlsConnector,
) -> Option<JoinHandle<()>> {
    let hub_url = settings.tunnel_hub_url.trim().to_string();
    if hub_url.is_empty() {
        return None;
    }
    let secret = settings.tunnel_secret.trim().to_string();
    let agent_id = if settings.tunnel_agent_id.trim().is_empty() {
        "home-default".to_string()
    } else {
        settings.tunnel_agent_id.trim().to_string()
    };
    let dial_timeout = Duration::from_millis(settings.dial_timeout_ms.max(1000));

    Some(tokio::spawn(async move {
        let mut backoff_ms: u64 = 500;
        loop {
            let started = Instant::now();
            match run_agent_session_once(
                &hub_url,
                &secret,
                &agent_id,
                dial_timeout,
                &egress_policy,
                &tls_connector,
            )
            .await
            {
                Ok(()) => {
                    println!("tunnel agent '{agent_id}': session ended cleanly");
                }
                Err(e) => {
                    eprintln!("tunnel agent '{agent_id}' disconnected: {e}");
                }
            }
            if started.elapsed() > Duration::from_secs(30) {
                backoff_ms = 500;
            } else {
                backoff_ms = (backoff_ms.saturating_mul(2)).min(15_000);
            }
            let jitter = now_epoch_ms() % 250;
            tokio::time::sleep(Duration::from_millis(backoff_ms + jitter)).await;
        }
    }))
}

async fn run_agent_session_once(
    hub_url: &str,
    secret: &str,
    agent_id: &str,
    dial_timeout: Duration,
    egress_policy: &Arc<EgressPolicy>,
    tls_connector: &TlsConnector,
) -> Result<(), String> {
    let parsed = Url::parse(hub_url).map_err(|e| format!("invalid TUNNEL_HUB_URL: {e}"))?;
    let is_tls = match parsed.scheme() {
        "wss" => true,
        "ws" => false,
        other => return Err(format!("unsupported scheme '{other}' (expected ws or wss)")),
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| "missing host in TUNNEL_HUB_URL".to_string())?;
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_tls { 443 } else { 80 });

    let transport = if is_tls {
        let tls = connect_tls(tls_connector, host, port, Duration::from_secs(15)).await?;
        MaybeTls::Tls(Box::new(tls))
    } else {
        let tcp = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect((host, port)))
            .await
            .map_err(|_| "hub TCP connect timeout".to_string())?
            .map_err(|e| format!("hub TCP connect error: {e}"))?;
        let _ = tcp.set_nodelay(true);
        MaybeTls::Plain(tcp)
    };

    let mut req = hub_url
        .into_client_request()
        .map_err(|e| format!("ws request build error: {e}"))?;
    if !secret.is_empty() {
        if let Ok(v) = HeaderValue::from_str(secret) {
            req.headers_mut().insert("x-tunnel-secret", v);
        }
    }
    if let Ok(v) = HeaderValue::from_str(agent_id) {
        req.headers_mut().insert("x-agent-id", v);
    }

    let (ws_stream, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::client_async(req, transport),
    )
    .await
    .map_err(|_| "ws handshake timeout".to_string())?
    .map_err(|e| format!("ws handshake failed: {e}"))?;

    println!("tunnel agent '{agent_id}': connected to hub {hub_url}");
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let (tx_hub, mut rx_hub) = mpsc::channel::<TunnelFrame>(OUTBOUND_CHAN_CAP);
    let streams: Arc<StreamSenderMap> = Arc::new(Mutex::new(HashMap::new()));

    let mut writer = tokio::spawn(async move {
        let mut ping_ticker = tokio::time::interval(PING_INTERVAL);
        ping_ticker.tick().await;
        loop {
            tokio::select! {
                maybe_f = rx_hub.recv() => {
                    let Some(frame) = maybe_f else { break };
                    let Ok(encoded) = frame.encode() else { continue };
                    if ws_tx.send(TungMsg::Binary(encoded.into())).await.is_err() {
                        break;
                    }
                }
                _ = ping_ticker.tick() => {
                    if let Ok(encoded) = (TunnelFrame::Ping { ts_ms: now_epoch_ms() }).encode() {
                        if ws_tx.send(TungMsg::Binary(encoded.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });

    let streams_r = streams.clone();
    let policy_r = egress_policy.clone();
    let tx_hub_r = tx_hub;
    let mut reader = tokio::spawn(async move {
        while let Some(msg) = ws_rx.next().await {
            match msg {
                Ok(TungMsg::Binary(raw)) => {
                    let Ok(frame) = TunnelFrame::decode(&raw) else {
                        continue;
                    };
                    match frame {
                        TunnelFrame::Open {
                            stream_id,
                            host,
                            port,
                        } => {
                            spawn_agent_outbound_stream(
                                stream_id,
                                host,
                                port,
                                dial_timeout,
                                policy_r.clone(),
                                tx_hub_r.clone(),
                                streams_r.clone(),
                            );
                        }
                        TunnelFrame::Data { stream_id, data } => {
                            let sender = streams_r
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&stream_id)
                                .cloned();
                            if let Some(s) = sender {
                                if s.send(data).await.is_err() {
                                    let _ = tx_hub_r.try_send(TunnelFrame::Close { stream_id });
                                }
                            }
                        }
                        TunnelFrame::Close { stream_id } => {
                            streams_r
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&stream_id);
                        }
                        TunnelFrame::Ping { ts_ms } => {
                            let _ = tx_hub_r.try_send(TunnelFrame::Pong { ts_ms });
                        }
                        _ => {}
                    }
                }
                Ok(TungMsg::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    });

    tokio::select! {
        _ = &mut writer => reader.abort(),
        _ = &mut reader => writer.abort(),
    }
    streams.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(())
}

fn spawn_agent_outbound_stream(
    stream_id: u32,
    host: String,
    port: u16,
    dial_timeout: Duration,
    policy: Arc<EgressPolicy>,
    tx_hub: mpsc::Sender<TunnelFrame>,
    streams: Arc<StreamSenderMap>,
) {
    tokio::spawn(async move {
        let tcp = match safe_dial_direct(&host, port, dial_timeout, &policy).await {
            Ok(s) => s,
            Err(err) => {
                let code = match err {
                    EgressError::InvalidTarget(_)
                    | EgressError::BlockedPort(_)
                    | EgressError::BlockedIp(_) => ERR_CODE_FORBIDDEN,
                    EgressError::ConnectTimeout => ERR_CODE_TIMEOUT,
                    EgressError::DnsFailed(_) | EgressError::ConnectFailed(_) => {
                        ERR_CODE_UNREACHABLE
                    }
                };
                let _ = tx_hub
                    .send(TunnelFrame::OpenErr {
                        stream_id,
                        code,
                        message: err.to_string(),
                    })
                    .await;
                return;
            }
        };

        let (data_tx, mut data_rx) = mpsc::channel::<Bytes>(STREAM_CHAN_CAP);
        streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(stream_id, data_tx);

        if tx_hub
            .send(TunnelFrame::OpenOk { stream_id })
            .await
            .is_err()
        {
            streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&stream_id);
            return;
        }

        let (mut r_half, mut w_half) = tcp.into_split();
        let mut h2t = tokio::spawn(async move {
            while let Some(chunk) = data_rx.recv().await {
                if w_half.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = w_half.shutdown().await;
        });

        let tx_hub_back = tx_hub;
        let mut t2h = tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_FRAME_PAYLOAD];
            loop {
                match r_half.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let frame = TunnelFrame::Data {
                            stream_id,
                            data: Bytes::copy_from_slice(&buf[..n]),
                        };
                        if tx_hub_back.send(frame).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = tx_hub_back.send(TunnelFrame::Close { stream_id }).await;
        });

        tokio::select! {
            _ = &mut h2t => t2h.abort(),
            _ = &mut t2h => h2t.abort(),
        }
        streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
    });
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

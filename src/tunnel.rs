use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message as AxumWsMsg, WebSocket as AxumWebSocket};
use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot, RwLock};

use crate::proxy_codec::fnv1a_hash;
use crate::security::constant_time_eq;
use crate::tunnel_agent::now_epoch_ms;
pub use crate::tunnel_agent::spawn_tunnel_agent;
use crate::tunnel_proto::{TunnelFrame, ERR_CODE_FORBIDDEN, MAX_FRAME_PAYLOAD};

const STREAM_CHAN_CAP: usize = 64;
const OUTBOUND_CHAN_CAP: usize = 256;
const PING_INTERVAL: Duration = Duration::from_secs(20);

type OpenWaiter = oneshot::Sender<Result<(), (u8, String)>>;
type PendingOpenMap = Mutex<HashMap<u32, OpenWaiter>>;
type StreamSenderMap = Mutex<HashMap<u32, mpsc::Sender<Bytes>>>;
type SendFrameFut = Pin<Box<dyn Future<Output = Result<(), ()>> + Send>>;

fn atomic_saturating_dec(counter: &AtomicUsize) {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(1);
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelDialError {
    NoAgentConnected,
    AgentNotFound(String),
    ForbiddenByAgent(String),
    RemoteConnectFailed(String),
    Timeout,
    ChannelClosed,
}

impl std::fmt::Display for TunnelDialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TunnelDialError::NoAgentConnected => write!(f, "no home tunnel agent connected"),
            TunnelDialError::AgentNotFound(id) => write!(f, "home agent '{id}' not connected"),
            TunnelDialError::ForbiddenByAgent(m) => write!(f, "blocked by home agent policy: {m}"),
            TunnelDialError::RemoteConnectFailed(m) => write!(f, "home agent dial failed: {m}"),
            TunnelDialError::Timeout => write!(f, "home tunnel dial timeout"),
            TunnelDialError::ChannelClosed => write!(f, "home tunnel channel closed"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentInfoView {
    pub agent_id: String,
    pub connected_secs: u64,
    pub active_streams: usize,
    pub total_streams: u64,
    pub last_rtt_ms: u64,
}

struct AgentSession {
    agent_id: String,
    connected_at: Instant,
    next_stream_id: AtomicU32,
    active_streams: AtomicUsize,
    total_streams: AtomicU64,
    last_rtt_ms: AtomicU64,
    tx_to_agent: mpsc::Sender<TunnelFrame>,
    pending_opens: PendingOpenMap,
    open_streams: StreamSenderMap,
}

impl AgentSession {
    fn alloc_stream_id(&self) -> u32 {
        loop {
            let id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }
}

pub struct TunnelStream {
    stream_id: u32,
    session: Arc<AgentSession>,
    rx: mpsc::Receiver<Bytes>,
    read_buf: BytesMut,
    tx_poll_fut: Option<SendFrameFut>,
    closed: bool,
}

impl TunnelStream {
    fn new(stream_id: u32, session: Arc<AgentSession>, rx: mpsc::Receiver<Bytes>) -> Self {
        session.active_streams.fetch_add(1, Ordering::Relaxed);
        session.total_streams.fetch_add(1, Ordering::Relaxed);
        Self {
            stream_id,
            session,
            rx,
            read_buf: BytesMut::new(),
            tx_poll_fut: None,
            closed: false,
        }
    }
}

impl Drop for TunnelStream {
    fn drop(&mut self) {
        {
            let mut map = self
                .session
                .open_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&self.stream_id);
        }
        atomic_saturating_dec(&self.session.active_streams);
        if !self.closed {
            let _ = self.session.tx_to_agent.try_send(TunnelFrame::Close {
                stream_id: self.stream_id,
            });
        }
    }
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.read_buf.is_empty() {
            let to_copy = self.read_buf.len().min(buf.remaining());
            let chunk = self.read_buf.split_to(to_copy);
            buf.put_slice(&chunk);
            return Poll::Ready(Ok(()));
        }

        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => {
                if bytes.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                let to_copy = bytes.len().min(buf.remaining());
                buf.put_slice(&bytes[..to_copy]);
                if to_copy < bytes.len() {
                    self.read_buf.extend_from_slice(&bytes[to_copy..]);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(None) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "tunnel stream closed",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        if let Some(mut fut) = self.tx_poll_fut.take() {
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(())) => {
                    self.closed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "home agent disconnected",
                    )));
                }
                Poll::Pending => {
                    self.tx_poll_fut = Some(fut);
                    return Poll::Pending;
                }
            }
        }

        let take_len = buf.len().min(MAX_FRAME_PAYLOAD);
        let frame = TunnelFrame::Data {
            stream_id: self.stream_id,
            data: Bytes::copy_from_slice(&buf[..take_len]),
        };

        match self.session.tx_to_agent.try_send(frame) {
            Ok(()) => Poll::Ready(Ok(take_len)),
            Err(mpsc::error::TrySendError::Full(frame)) => {
                let tx = self.session.tx_to_agent.clone();
                let mut fut: SendFrameFut =
                    Box::pin(async move { tx.send(frame).await.map_err(|_| ()) });
                match fut.as_mut().poll(cx) {
                    Poll::Ready(Ok(())) => Poll::Ready(Ok(take_len)),
                    Poll::Ready(Err(())) => {
                        self.closed = true;
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "home agent disconnected",
                        )))
                    }
                    Poll::Pending => {
                        self.tx_poll_fut = Some(fut);
                        Poll::Pending
                    }
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.closed = true;
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "home agent disconnected",
                )))
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(mut fut) = self.tx_poll_fut.take() {
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
                Poll::Ready(Err(())) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "home agent disconnected",
                ))),
                Poll::Pending => {
                    self.tx_poll_fut = Some(fut);
                    Poll::Pending
                }
            }
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.as_mut().poll_flush(cx).is_pending() {
            return Poll::Pending;
        }
        if !self.closed {
            self.closed = true;
            let _ = self.session.tx_to_agent.try_send(TunnelFrame::Close {
                stream_id: self.stream_id,
            });
        }
        Poll::Ready(Ok(()))
    }
}

pub struct TunnelHub {
    secret: String,
    agents: RwLock<HashMap<String, Arc<AgentSession>>>,
    rr_counter: AtomicUsize,
}

impl TunnelHub {
    pub fn new(secret: String) -> Arc<Self> {
        Arc::new(Self {
            secret,
            agents: RwLock::new(HashMap::new()),
            rr_counter: AtomicUsize::new(0),
        })
    }

    pub fn is_enabled(&self) -> bool {
        !self.secret.trim().is_empty()
    }

    pub fn verify_secret(&self, provided: &str) -> bool {
        if !self.is_enabled() {
            return false;
        }
        constant_time_eq(provided.trim().as_bytes(), self.secret.trim().as_bytes())
    }

    pub async fn agent_count(&self) -> usize {
        self.agents.read().await.len()
    }

    pub async fn list_agents(&self) -> Vec<AgentInfoView> {
        let map = self.agents.read().await;
        let mut list: Vec<AgentInfoView> = map
            .values()
            .map(|s| AgentInfoView {
                agent_id: s.agent_id.clone(),
                connected_secs: s.connected_at.elapsed().as_secs(),
                active_streams: s.active_streams.load(Ordering::Relaxed),
                total_streams: s.total_streams.load(Ordering::Relaxed),
                last_rtt_ms: s.last_rtt_ms.load(Ordering::Relaxed),
            })
            .collect();
        list.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        list
    }

    pub async fn handle_agent_ws(self: Arc<Self>, agent_id: String, ws: AxumWebSocket) {
        let (mut ws_tx, mut ws_rx) = ws.split();
        let (tx, mut rx) = mpsc::channel::<TunnelFrame>(OUTBOUND_CHAN_CAP);

        let session = Arc::new(AgentSession {
            agent_id: agent_id.clone(),
            connected_at: Instant::now(),
            next_stream_id: AtomicU32::new(1),
            active_streams: AtomicUsize::new(0),
            total_streams: AtomicU64::new(0),
            last_rtt_ms: AtomicU64::new(0),
            tx_to_agent: tx,
            pending_opens: Mutex::new(HashMap::new()),
            open_streams: Mutex::new(HashMap::new()),
        });

        self.agents
            .write()
            .await
            .insert(agent_id.clone(), session.clone());
        println!("tunnel hub: home agent '{agent_id}' connected");

        let mut writer = tokio::spawn(async move {
            let mut ping_ticker = tokio::time::interval(PING_INTERVAL);
            ping_ticker.tick().await;
            loop {
                tokio::select! {
                    maybe_frame = rx.recv() => {
                        let Some(frame) = maybe_frame else { break };
                        let Ok(encoded) = frame.encode() else { continue };
                        if ws_tx.send(AxumWsMsg::Binary(encoded.into())).await.is_err() {
                            break;
                        }
                    }
                    _ = ping_ticker.tick() => {
                        let ts_ms = now_epoch_ms();
                        if let Ok(encoded) = (TunnelFrame::Ping { ts_ms }).encode() {
                            if ws_tx.send(AxumWsMsg::Binary(encoded.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            let _ = ws_tx.close().await;
        });

        let session_reader = session.clone();
        let mut reader = tokio::spawn(async move {
            while let Some(msg) = ws_rx.next().await {
                match msg {
                    Ok(AxumWsMsg::Binary(raw)) => {
                        let Ok(frame) = TunnelFrame::decode(&raw) else {
                            continue;
                        };
                        match frame {
                            TunnelFrame::OpenOk { stream_id } => {
                                let waiter = session_reader
                                    .pending_opens
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&stream_id);
                                if let Some(w) = waiter {
                                    let _ = w.send(Ok(()));
                                }
                            }
                            TunnelFrame::OpenErr {
                                stream_id,
                                code,
                                message,
                            } => {
                                let waiter = session_reader
                                    .pending_opens
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&stream_id);
                                if let Some(w) = waiter {
                                    let _ = w.send(Err((code, message)));
                                }
                            }
                            TunnelFrame::Data { stream_id, data } => {
                                let sender = session_reader
                                    .open_streams
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get(&stream_id)
                                    .cloned();
                                if let Some(s) = sender {
                                    if s.send(data).await.is_err() {
                                        let _ = session_reader
                                            .tx_to_agent
                                            .try_send(TunnelFrame::Close { stream_id });
                                    }
                                }
                            }
                            TunnelFrame::Close { stream_id } => {
                                session_reader
                                    .open_streams
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&stream_id);
                            }
                            TunnelFrame::Ping { ts_ms } => {
                                let _ = session_reader
                                    .tx_to_agent
                                    .try_send(TunnelFrame::Pong { ts_ms });
                            }
                            TunnelFrame::Pong { ts_ms } => {
                                let rtt = now_epoch_ms().saturating_sub(ts_ms);
                                session_reader.last_rtt_ms.store(rtt, Ordering::Relaxed);
                            }
                            TunnelFrame::Open { .. } => {}
                        }
                    }
                    Ok(AxumWsMsg::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        });

        tokio::select! {
            _ = &mut writer => reader.abort(),
            _ = &mut reader => writer.abort(),
        }

        {
            let mut map = self.agents.write().await;
            if let Some(cur) = map.get(&agent_id) {
                if Arc::ptr_eq(cur, &session) {
                    map.remove(&agent_id);
                }
            }
        }
        session
            .pending_opens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        session
            .open_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        println!("tunnel hub: home agent '{agent_id}' disconnected");
    }

    async fn select_agent(
        &self,
        preferred_id: Option<&str>,
        sticky_sid: Option<&str>,
    ) -> Result<Arc<AgentSession>, TunnelDialError> {
        let map = self.agents.read().await;
        if map.is_empty() {
            return Err(TunnelDialError::NoAgentConnected);
        }
        if let Some(id) = preferred_id {
            if !id.is_empty() {
                return map
                    .get(id)
                    .cloned()
                    .ok_or_else(|| TunnelDialError::AgentNotFound(id.to_string()));
            }
        }
        let mut sorted: Vec<&Arc<AgentSession>> = map.values().collect();
        sorted.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        if let Some(sid) = sticky_sid {
            let idx = (fnv1a_hash(sid.as_bytes()) as usize) % sorted.len();
            return Ok(sorted[idx].clone());
        }
        let rr = self.rr_counter.fetch_add(1, Ordering::Relaxed);
        let mut best = sorted[rr % sorted.len()];
        let mut best_load = best.active_streams.load(Ordering::Relaxed);
        for i in 0..sorted.len() {
            let cand = sorted[(rr + i) % sorted.len()];
            let load = cand.active_streams.load(Ordering::Relaxed);
            if load < best_load {
                best = cand;
                best_load = load;
            }
        }
        Ok(best.clone())
    }

    pub async fn open_stream(
        &self,
        preferred_agent: Option<&str>,
        sticky_sid: Option<&str>,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<TunnelStream, TunnelDialError> {
        let session = self.select_agent(preferred_agent, sticky_sid).await?;
        let stream_id = session.alloc_stream_id();
        let (open_tx, open_rx) = oneshot::channel();
        let (data_tx, data_rx) = mpsc::channel::<Bytes>(STREAM_CHAN_CAP);

        {
            session
                .pending_opens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(stream_id, open_tx);
            session
                .open_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(stream_id, data_tx);
        }

        let open_frame = TunnelFrame::Open {
            stream_id,
            host: host.to_string(),
            port,
        };
        if session.tx_to_agent.send(open_frame).await.is_err() {
            cleanup_failed_open(&session, stream_id);
            return Err(TunnelDialError::ChannelClosed);
        }

        match tokio::time::timeout(timeout, open_rx).await {
            Ok(Ok(Ok(()))) => Ok(TunnelStream::new(stream_id, session, data_rx)),
            Ok(Ok(Err((code, msg)))) => {
                cleanup_failed_open(&session, stream_id);
                if code == ERR_CODE_FORBIDDEN {
                    Err(TunnelDialError::ForbiddenByAgent(msg))
                } else {
                    Err(TunnelDialError::RemoteConnectFailed(msg))
                }
            }
            Ok(Err(_)) => {
                cleanup_failed_open(&session, stream_id);
                Err(TunnelDialError::ChannelClosed)
            }
            Err(_) => {
                cleanup_failed_open(&session, stream_id);
                let _ = session
                    .tx_to_agent
                    .try_send(TunnelFrame::Close { stream_id });
                Err(TunnelDialError::Timeout)
            }
        }
    }
}

fn cleanup_failed_open(session: &AgentSession, stream_id: u32) {
    session
        .pending_opens
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&stream_id);
    session
        .open_streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&stream_id);
}

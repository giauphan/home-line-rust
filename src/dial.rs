use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_rustls::client::TlsStream;

use crate::config::{Line, LineMap, Settings};
use crate::pool::{connect_tls, WarmPool};
use crate::watchdog::Watchdog;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialErrKind {
    Refused,
    Error,
    Close,
    Timeout,
}

impl DialErrKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DialErrKind::Refused => "refused",
            DialErrKind::Error => "error",
            DialErrKind::Close => "close",
            DialErrKind::Timeout => "timeout",
        }
    }
}

pub struct DialOk {
    pub stream: TlsStream<TcpStream>,
    pub rest: Vec<u8>,
}

pub struct Dialer {
    settings: Arc<Settings>,
    pool: Arc<WarmPool>,
    watchdog: Arc<Watchdog>,
    last_real_dial: Mutex<HashMap<String, Instant>>,
    probe_in_flight: Mutex<HashSet<String>>,
}

impl Dialer {
    pub fn new(settings: Arc<Settings>, pool: Arc<WarmPool>, watchdog: Arc<Watchdog>) -> Arc<Self> {
        Arc::new(Self {
            settings,
            pool,
            watchdog,
            last_real_dial: Mutex::new(HashMap::new()),
            probe_in_flight: Mutex::new(HashSet::new()),
        })
    }

    async fn dial_attempt(
        &self,
        line: Arc<Line>,
        host: &str,
        port: u16,
    ) -> Result<DialOk, DialErrKind> {
        let timeout = Duration::from_millis(self.settings.dial_timeout_ms);
        let fut = async {
            let mut stream = match self.pool.acquire(&line).await {
                Some(s) => s,
                None => connect_tls(self.pool.connector(), &line.ur_host, line.ur_port, timeout)
                    .await
                    .map_err(|e| {
                        eprintln!("dial error: {e}");
                        DialErrKind::Error
                    })?,
            };

            let req = format!(
                "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.map_err(|e| {
                eprintln!("dial write error: {e}");
                DialErrKind::Error
            })?;

            let mut resp = Vec::with_capacity(512);
            let mut tmp = [0u8; 1024];
            loop {
                let n = stream.read(&mut tmp).await.map_err(|e| {
                    eprintln!("dial read error: {e}");
                    DialErrKind::Error
                })?;
                if n == 0 {
                    eprintln!("dial closed before CONNECT response from {}", line.ur_host);
                    return Err(DialErrKind::Close);
                }
                resp.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(&resp) {
                    let head = String::from_utf8_lossy(&resp[..pos]);
                    if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") {
                        let rest = resp[pos + 4..].to_vec();
                        return Ok(DialOk { stream, rest });
                    }
                    let first = head.lines().next().unwrap_or("");
                    println!("proxy refused: {first}");
                    return Err(DialErrKind::Refused);
                }
                if resp.len() > 8192 {
                    return Err(DialErrKind::Error);
                }
            }
        };

        tokio::time::timeout(timeout, fut)
            .await
            .unwrap_or_else(|_| {
                eprintln!("dial timeout to {}", line.ur_host);
                Err(DialErrKind::Timeout)
            })
    }

    pub async fn dial_via_proxy(
        self: &Arc<Self>,
        line: Arc<Line>,
        host: String,
        port: u16,
        is_probe: bool,
    ) -> Result<DialOk, DialErrKind> {
        let t0 = Instant::now();
        let max_attempts = if self.settings.dial_race {
            self.settings.dial_race_max
        } else {
            1
        };
        let hedge_delay = Duration::from_millis(self.settings.dial_hedge_ms);

        let mut set: JoinSet<Result<DialOk, DialErrKind>> = JoinSet::new();
        let mut launched = 0usize;
        let mut settled = 0usize;
        let mut reachable = false;
        let mut last_kind = DialErrKind::Error;

        let launch_one = |set: &mut JoinSet<Result<DialOk, DialErrKind>>| {
            let dialer = self.clone();
            let line = line.clone();
            let host = host.clone();
            set.spawn(async move { dialer.dial_attempt(line, &host, port).await });
        };

        launch_one(&mut set);
        launched += 1;

        let mut hedge_deadline = if launched < max_attempts {
            Some(Instant::now() + hedge_delay)
        } else {
            None
        };

        let result = loop {
            tokio::select! {
                Some(joined) = set.join_next() => {
                    settled += 1;
                    match joined {
                        Ok(Ok(ok)) => {
                            set.abort_all();
                            break Ok(ok);
                        }
                        Ok(Err(kind)) => {
                            if kind == DialErrKind::Refused {
                                reachable = true;
                            } else {
                                last_kind = kind;
                            }
                        }
                        Err(_) => {
                            last_kind = DialErrKind::Error;
                        }
                    }
                    if settled >= max_attempts {
                        break Err(if reachable { DialErrKind::Refused } else { last_kind });
                    }
                    if launched < max_attempts {
                        launch_one(&mut set);
                        launched += 1;
                        hedge_deadline = if launched < max_attempts {
                            Some(Instant::now() + hedge_delay)
                        } else {
                            None
                        };
                    }
                }
                _ = async {
                    match hedge_deadline {
                        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if hedge_deadline.is_some() => {
                    if launched < max_attempts {
                        launch_one(&mut set);
                        launched += 1;
                        hedge_deadline = if launched < max_attempts {
                            Some(Instant::now() + hedge_delay)
                        } else {
                            None
                        };
                    } else {
                        hedge_deadline = None;
                    }
                }
            }
        };

        if !is_probe {
            self.last_real_dial
                .lock()
                .await
                .insert(line.id.clone(), Instant::now());
        }

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        match result {
            Ok(ok) => {
                self.watchdog.note_success(elapsed_ms);
                Ok(ok)
            }
            Err(kind) => {
                if kind == DialErrKind::Refused {
                    self.watchdog.note_reachable();
                } else {
                    self.watchdog.note_failure(kind.as_str(), elapsed_ms);
                }
                Err(kind)
            }
        }
    }

    pub fn spawn_self_probe(
        self: &Arc<Self>,
        lines: LineMap,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if self.settings.selfprobe_ms == 0 {
            return None;
        }
        let interval_ms = self.settings.selfprobe_ms;
        let dialer = self.clone();
        Some(tokio::spawn(async move {
            // Initial probe shortly after boot.
            tokio::time::sleep(Duration::from_millis(interval_ms.min(5000))).await;
            let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                dialer.self_probe_once(&lines, interval_ms).await;
                ticker.tick().await;
            }
        }))
    }

    async fn self_probe_once(self: &Arc<Self>, lines: &LineMap, interval_ms: u64) {
        if self.watchdog.is_exiting() {
            return;
        }
        let active: Vec<Arc<Line>> = lines.read().await.values().cloned().collect();
        if active.is_empty() {
            return;
        }
        let (host, port) = parse_host_port(&self.settings.selfprobe_target);
        let idle_gate = Duration::from_millis(interval_ms);

        for line in active {
            {
                let last = self.last_real_dial.lock().await;
                if let Some(ts) = last.get(&line.id) {
                    if ts.elapsed() < idle_gate {
                        continue;
                    }
                }
            }
            {
                let mut inflight = self.probe_in_flight.lock().await;
                if !inflight.insert(line.id.clone()) {
                    continue;
                }
            }

            let dialer = self.clone();
            let host = host.clone();
            tokio::spawn(async move {
                let t0 = Instant::now();
                let res = dialer.dial_via_proxy(line.clone(), host, port, true).await;
                dialer.probe_in_flight.lock().await.remove(&line.id);
                let ms = t0.elapsed().as_millis();
                match res {
                    Ok(ok) => {
                        println!("selfprobe ok {} {}ms", line.id, ms);
                        drop(ok.stream);
                    }
                    Err(kind) => {
                        println!("selfprobe fail {} kind={} {}ms", line.id, kind.as_str(), ms);
                    }
                }
            });
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_host_port(target: &str) -> (String, u16) {
    match target.rfind(':') {
        Some(sep) => {
            let host = target[..sep].to_string();
            let port = target[sep + 1..].parse::<u16>().unwrap_or(443);
            (host, port)
        }
        None => (target.to_string(), 443),
    }
}

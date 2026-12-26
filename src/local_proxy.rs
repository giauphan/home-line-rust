use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

use crate::config::{Line, LineMap};
use crate::dial::Dialer;

pub const DIRECT_LINE_ID: &str = "direct";

#[derive(Debug, Clone, Default)]
pub struct ProxyAuth {
    pub user: String,
    pub pass: String,
}

impl ProxyAuth {
    pub fn is_enabled(&self) -> bool {
        !self.user.trim().is_empty()
    }

    /// Validates `user` and `pass`.
    /// Supports per-connection line override via `<proxy_user>-<line_id>:<proxy_pass>`
    /// (for example `user1-direct` or `user1-line-1`).
    /// Returns `Some(optional_line_override)` if valid, or `None` if unauthorized.
    pub fn verify(&self, provided_user: &str, provided_pass: &str) -> Option<Option<String>> {
        if !self.is_enabled() {
            return Some(None);
        }
        let expected_user = self.user.trim();
        let expected_pass = self.pass.as_str();
        if provided_pass != expected_pass {
            return None;
        }
        if provided_user == expected_user {
            return Some(None);
        }
        let prefix = format!("{expected_user}-");
        if let Some(line_override) = provided_user.strip_prefix(&prefix) {
            if !line_override.is_empty() {
                return Some(Some(line_override.to_string()));
            }
        }
        None
    }
}

enum TargetRoute {
    Direct,
    Upstream(Arc<Line>),
}

async fn resolve_route(
    lines: &LineMap,
    active_line_id: &Arc<RwLock<String>>,
    override_id: Option<&str>,
) -> Option<TargetRoute> {
    let preferred = match override_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => active_line_id.read().await.clone(),
    };

    if preferred.eq_ignore_ascii_case(DIRECT_LINE_ID) {
        return Some(TargetRoute::Direct);
    }

    let map = lines.read().await;
    if !preferred.is_empty() {
        if let Some(found) = map.values().find(|l| l.id == preferred) {
            return Some(TargetRoute::Upstream(found.clone()));
        }
    }
    // Deterministic fallback: lowest id alphabetically, or Direct if no upstream lines exist.
    if let Some(first) = map.values().min_by(|a, b| a.id.cmp(&b.id)).cloned() {
        Some(TargetRoute::Upstream(first))
    } else {
        Some(TargetRoute::Direct)
    }
}

async fn dial_direct(host: &str, port: u16) -> Result<TcpStream, ()> {
    let stream = tokio::time::timeout(Duration::from_secs(20), TcpStream::connect((host, port)))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

pub async fn run_http_proxy(
    bind_ip: [u8; 4],
    port: u16,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
    auth: ProxyAuth,
) -> Result<(), String> {
    let addr = SocketAddr::from((bind_ip, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("HTTP proxy bind {addr} failed: {e}"))?;
    println!(
        "local HTTP proxy listening on {addr} (auth={})",
        if auth.is_enabled() { "on" } else { "off" }
    );

    let auth = Arc::new(auth);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("http proxy accept error: {e}");
                continue;
            }
        };
        let lines = lines.clone();
        let active = active_line_id.clone();
        let dialer = dialer.clone();
        let auth = auth.clone();
        tokio::spawn(async move {
            let _ = handle_http_client(stream, lines, active, dialer, auth).await;
        });
    }
}

async fn handle_http_client(
    mut client: TcpStream,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
    auth: Arc<ProxyAuth>,
) -> Result<(), ()> {
    let _ = client.set_nodelay(true);
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];

    let header_end = loop {
        let n = client.read(&mut tmp).await.map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 16_384 {
            return Err(());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let first_line = head.lines().next().ok_or(())?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;

    // Authenticate if PROXY_USER is configured.
    let line_override = if auth.is_enabled() {
        let creds = extract_proxy_basic_auth(&head);
        match creds.and_then(|(u, p)| auth.verify(&u, &p)) {
            Some(ov) => ov,
            None => {
                let _ = client
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                          Proxy-Authenticate: Basic realm=\"FreeHomeLine\"\r\n\
                          Content-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    )
                    .await;
                return Err(());
            }
        }
    } else {
        None
    };

    let Some(route) = resolve_route(&lines, &active_line_id, line_override.as_deref()).await else {
        let _ = client
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 18\r\n\r\nNo active line set",
            )
            .await;
        return Err(());
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(target, 443).ok_or(())?;
        match route {
            TargetRoute::Direct => {
                let mut upstream = match dial_direct(&host, port).await {
                    Ok(s) => s,
                    Err(()) => {
                        let _ = client
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return Err(());
                    }
                };
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .map_err(|_| ())?;
                let client_rest = &buf[header_end + 4..];
                if !client_rest.is_empty() {
                    upstream.write_all(client_rest).await.map_err(|_| ())?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                Ok(())
            }
            TargetRoute::Upstream(line) => {
                let dial_ok = match dialer.dial_via_proxy(line, host, port, false).await {
                    Ok(ok) => ok,
                    Err(_) => {
                        let _ = client
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return Err(());
                    }
                };
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .map_err(|_| ())?;
                let mut upstream = dial_ok.stream;
                if !dial_ok.rest.is_empty() {
                    client.write_all(&dial_ok.rest).await.map_err(|_| ())?;
                }
                let client_rest = &buf[header_end + 4..];
                if !client_rest.is_empty() {
                    upstream.write_all(client_rest).await.map_err(|_| ())?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                Ok(())
            }
        }
    } else {
        // Plain HTTP proxy request (e.g. GET http://example.com/path HTTP/1.1)
        let (host, port, origin_path) = parse_http_url(target).ok_or(())?;
        let version = parts.next().unwrap_or("HTTP/1.1");
        let mut rebuilt = format!("{method} {origin_path} {version}\r\n");
        for hline in head.lines().skip(1) {
            let lower = hline.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:") || lower.starts_with("proxy-authorization:") {
                continue;
            }
            rebuilt.push_str(hline);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("\r\n");
        let body_rest = &buf[header_end + 4..];

        match route {
            TargetRoute::Direct => {
                let mut upstream = match dial_direct(&host, port).await {
                    Ok(s) => s,
                    Err(()) => {
                        let _ = client
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return Err(());
                    }
                };
                upstream.write_all(rebuilt.as_bytes()).await.map_err(|_| ())?;
                if !body_rest.is_empty() {
                    upstream.write_all(body_rest).await.map_err(|_| ())?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                Ok(())
            }
            TargetRoute::Upstream(line) => {
                let dial_ok = match dialer.dial_via_proxy(line, host, port, false).await {
                    Ok(ok) => ok,
                    Err(_) => {
                        let _ = client
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return Err(());
                    }
                };
                let mut upstream = dial_ok.stream;
                upstream.write_all(rebuilt.as_bytes()).await.map_err(|_| ())?;
                if !body_rest.is_empty() {
                    upstream.write_all(body_rest).await.map_err(|_| ())?;
                }
                if !dial_ok.rest.is_empty() {
                    client.write_all(&dial_ok.rest).await.map_err(|_| ())?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                Ok(())
            }
        }
    }
}

pub async fn run_socks5_proxy(
    bind_ip: [u8; 4],
    port: u16,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
    auth: ProxyAuth,
) -> Result<(), String> {
    let addr = SocketAddr::from((bind_ip, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("SOCKS5 proxy bind {addr} failed: {e}"))?;
    println!(
        "local SOCKS5 proxy listening on {addr} (auth={})",
        if auth.is_enabled() { "on" } else { "off" }
    );

    let auth = Arc::new(auth);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("socks5 accept error: {e}");
                continue;
            }
        };
        let lines = lines.clone();
        let active = active_line_id.clone();
        let dialer = dialer.clone();
        let auth = auth.clone();
        tokio::spawn(async move {
            let _ = handle_socks5_client(stream, lines, active, dialer, auth).await;
        });
    }
}

async fn handle_socks5_client(
    mut client: TcpStream,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
    auth: Arc<ProxyAuth>,
) -> Result<(), ()> {
    let _ = client.set_nodelay(true);

    // 1. Greeting: VER(1) NMETHODS(1) METHODS(1..255)
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await.map_err(|_| ())?;
    if head[0] != 0x05 {
        return Err(());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await.map_err(|_| ())?;

    let line_override = if auth.is_enabled() {
        // RFC 1929 Username/Password authentication (method 0x02)
        if !methods.contains(&0x02) {
            let _ = client.write_all(&[0x05, 0xFF]).await;
            return Err(());
        }
        client.write_all(&[0x05, 0x02]).await.map_err(|_| ())?;

        let mut ver_ulen = [0u8; 2];
        client.read_exact(&mut ver_ulen).await.map_err(|_| ())?;
        if ver_ulen[0] != 0x01 {
            let _ = client.write_all(&[0x01, 0x01]).await;
            return Err(());
        }
        let mut ubuf = vec![0u8; ver_ulen[1] as usize];
        client.read_exact(&mut ubuf).await.map_err(|_| ())?;
        let mut plen = [0u8; 1];
        client.read_exact(&mut plen).await.map_err(|_| ())?;
        let mut pbuf = vec![0u8; plen[0] as usize];
        client.read_exact(&mut pbuf).await.map_err(|_| ())?;

        let ustr = String::from_utf8(ubuf).map_err(|_| ())?;
        let pstr = String::from_utf8(pbuf).map_err(|_| ())?;
        match auth.verify(&ustr, &pstr) {
            Some(ov) => {
                client.write_all(&[0x01, 0x00]).await.map_err(|_| ())?;
                ov
            }
            None => {
                let _ = client.write_all(&[0x01, 0x01]).await;
                return Err(());
            }
        }
    } else {
        if !methods.contains(&0x00) {
            let _ = client.write_all(&[0x05, 0xFF]).await;
            return Err(());
        }
        client.write_all(&[0x05, 0x00]).await.map_err(|_| ())?;
        None
    };

    // 2. Request: VER(1) CMD(1) RSV(1) ATYP(1) DST.ADDR DST.PORT(2)
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await.map_err(|_| ())?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(());
    }

    let host = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await.map_err(|_| ())?;
            Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await.map_err(|_| ())?;
            let mut domain = vec![0u8; len[0] as usize];
            client.read_exact(&mut domain).await.map_err(|_| ())?;
            String::from_utf8(domain).map_err(|_| ())?
        }
        0x04 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip).await.map_err(|_| ())?;
            Ipv6Addr::from(ip).to_string()
        }
        _ => {
            let _ = client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(());
        }
    };

    let mut port_bytes = [0u8; 2];
    client.read_exact(&mut port_bytes).await.map_err(|_| ())?;
    let port = u16::from_be_bytes(port_bytes);

    let Some(route) = resolve_route(&lines, &active_line_id, line_override.as_deref()).await else {
        let _ = client
            .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(());
    };

    match route {
        TargetRoute::Direct => {
            let mut upstream = match dial_direct(&host, port).await {
                Ok(s) => s,
                Err(()) => {
                    let _ = client
                        .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(());
                }
            };
            client
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .map_err(|_| ())?;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            Ok(())
        }
        TargetRoute::Upstream(line) => {
            let dial_ok = match dialer.dial_via_proxy(line, host, port, false).await {
                Ok(ok) => ok,
                Err(_) => {
                    let _ = client
                        .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(());
                }
            };
            client
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .map_err(|_| ())?;
            let mut upstream = dial_ok.stream;
            if !dial_ok.rest.is_empty() {
                client.write_all(&dial_ok.rest).await.map_err(|_| ())?;
            }
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            Ok(())
        }
    }
}

fn extract_proxy_basic_auth(head: &str) -> Option<(String, String)> {
    for line in head.lines().skip(1) {
        let (k, v) = line.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("proxy-authorization") {
            let val = v.trim();
            let b64 = val
                .strip_prefix("Basic ")
                .or_else(|| val.strip_prefix("basic "))?;
            let decoded = decode_base64(b64.trim())?;
            let text = String::from_utf8(decoded).ok()?;
            let (u, p) = text.split_once(':')?;
            return Some((u.to_string(), p.to_string()));
        }
    }
    None
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn parse_host_port(target: &str, default_port: u16) -> Option<(String, u16)> {
    if target.starts_with('[') {
        let end = target.find(']')?;
        let host = target[1..end].to_string();
        let port = target[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return Some((host, port));
    }
    match target.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse::<u16>().ok()?)),
        None => Some((target.to_string(), default_port)),
    }
}

fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = parse_host_port(authority, 80)?;
    Some((host, port, path.to_string()))
}

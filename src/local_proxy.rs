use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

use crate::config::{Line, LineMap};
use crate::dial::Dialer;

async fn pick_active_line(lines: &LineMap, active_line_id: &Arc<RwLock<String>>) -> Option<Arc<Line>> {
    let preferred = active_line_id.read().await.clone();
    let map = lines.read().await;
    if !preferred.is_empty() {
        if let Some(found) = map.values().find(|l| l.id == preferred) {
            return Some(found.clone());
        }
    }
    // Deterministic fallback: lowest id alphabetically.
    map.values()
        .min_by(|a, b| a.id.cmp(&b.id))
        .cloned()
}

pub async fn run_http_proxy(
    bind_ip: [u8; 4],
    port: u16,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
) -> Result<(), String> {
    let addr = SocketAddr::from((bind_ip, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("HTTP proxy bind {addr} failed: {e}"))?;
    println!("local HTTP proxy listening on {addr}");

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
        tokio::spawn(async move {
            let _ = handle_http_client(stream, lines, active, dialer).await;
        });
    }
}

async fn handle_http_client(
    mut client: TcpStream,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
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

    let Some(line) = pick_active_line(&lines, &active_line_id).await else {
        let _ = client
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 18\r\n\r\nNo active line set")
            .await;
        return Err(());
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(target, 443).ok_or(())?;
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
    } else {
        // Plain HTTP proxy request (e.g. GET http://example.com/path HTTP/1.1)
        let (host, port, origin_path) = parse_http_url(target).ok_or(())?;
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
        let version = parts.next().unwrap_or("HTTP/1.1");
        let mut rebuilt = format!("{method} {origin_path} {version}\r\n");
        for hline in head.lines().skip(1) {
            if hline.to_ascii_lowercase().starts_with("proxy-connection:") {
                continue;
            }
            rebuilt.push_str(hline);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("\r\n");
        upstream.write_all(rebuilt.as_bytes()).await.map_err(|_| ())?;
        let body_rest = &buf[header_end + 4..];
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

pub async fn run_socks5_proxy(
    bind_ip: [u8; 4],
    port: u16,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
) -> Result<(), String> {
    let addr = SocketAddr::from((bind_ip, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("SOCKS5 proxy bind {addr} failed: {e}"))?;
    println!("local SOCKS5 proxy listening on {addr}");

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
        tokio::spawn(async move {
            let _ = handle_socks5_client(stream, lines, active, dialer).await;
        });
    }
}

async fn handle_socks5_client(
    mut client: TcpStream,
    lines: LineMap,
    active_line_id: Arc<RwLock<String>>,
    dialer: Arc<Dialer>,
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
    if !methods.contains(&0x00) {
        let _ = client.write_all(&[0x05, 0xFF]).await;
        return Err(());
    }
    client.write_all(&[0x05, 0x00]).await.map_err(|_| ())?;

    // 2. Request: VER(1) CMD(1) RSV(1) ATYP(1) DST.ADDR DST.PORT(2)
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await.map_err(|_| ())?;
    if req[0] != 0x05 || req[1] != 0x01 {
        // TCP CONNECT only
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

    let Some(line) = pick_active_line(&lines, &active_line_id).await else {
        let _ = client
            .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(());
    };

    let dial_ok = match dialer.dial_via_proxy(line, host, port, false).await {
        Ok(ok) => ok,
        Err(_) => {
            let _ = client
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(());
        }
    };

    // Success reply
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

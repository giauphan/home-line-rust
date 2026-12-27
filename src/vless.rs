use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::Line;
use crate::dial::Dialer;
use crate::security::constant_time_eq;

const MAX_HEADER_BUF: usize = 65_536;
const READ_BUF_SIZE: usize = 32 * 1024;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

#[derive(Debug)]
struct VlessRequest {
    host: String,
    port: u16,
    header_end: usize,
}

enum ParseState {
    NeedMore,
    Complete(VlessRequest),
    Invalid,
}

fn parse_vless_header(buf: &[u8], expected_uuid: &[u8; 16]) -> ParseState {
    if buf.len() > MAX_HEADER_BUF {
        return ParseState::Invalid;
    }
    if buf.len() < 18 {
        return ParseState::NeedMore;
    }
    if buf[0] != 0 {
        return ParseState::Invalid;
    }
    if !constant_time_eq(&buf[1..17], expected_uuid) {
        return ParseState::Invalid;
    }
    let addon_len = buf[17] as usize;
    let base = 18 + addon_len;
    if buf.len() < base + 4 {
        return ParseState::NeedMore;
    }
    let cmd = buf[base];
    if cmd != 1 {
        // TCP only
        return ParseState::Invalid;
    }
    let port = u16::from_be_bytes([buf[base + 1], buf[base + 2]]);
    if port == 0 {
        return ParseState::Invalid;
    }
    let addr_type = buf[base + 3];

    match addr_type {
        1 => {
            if buf.len() < base + 8 {
                return ParseState::NeedMore;
            }
            let host = format!(
                "{}.{}.{}.{}",
                buf[base + 4],
                buf[base + 5],
                buf[base + 6],
                buf[base + 7]
            );
            ParseState::Complete(VlessRequest {
                host,
                port,
                header_end: base + 8,
            })
        }
        2 => {
            if buf.len() < base + 5 {
                return ParseState::NeedMore;
            }
            let len = buf[base + 4] as usize;
            if len == 0 {
                return ParseState::Invalid;
            }
            if buf.len() < base + 5 + len {
                return ParseState::NeedMore;
            }
            let host = match std::str::from_utf8(&buf[base + 5..base + 5 + len]) {
                Ok(s) => s.to_string(),
                Err(_) => return ParseState::Invalid,
            };
            ParseState::Complete(VlessRequest {
                host,
                port,
                header_end: base + 5 + len,
            })
        }
        3 => {
            if buf.len() < base + 20 {
                return ParseState::NeedMore;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[base + 4..base + 20]);
            let host = Ipv6Addr::from(octets).to_string();
            ParseState::Complete(VlessRequest {
                host,
                port,
                header_end: base + 20,
            })
        }
        _ => ParseState::Invalid,
    }
}

pub async fn handle_socket(ws: WebSocket, line: Arc<Line>, dialer: Arc<Dialer>) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut header_buf = Vec::with_capacity(512);

    let req = loop {
        match ws_rx.next().await {
            Some(Ok(Message::Binary(data))) => {
                header_buf.extend_from_slice(&data);
                match parse_vless_header(&header_buf, &line.uuid_bytes) {
                    ParseState::NeedMore => continue,
                    ParseState::Complete(req) => break req,
                    ParseState::Invalid => {
                        let _ = ws_tx.close().await;
                        return;
                    }
                }
            }
            Some(Ok(Message::Ping(p))) => {
                let _ = ws_tx.send(Message::Pong(p)).await;
            }
            Some(Ok(Message::Pong(_))) => continue,
            _ => return,
        }
    };

    let initial_payload = &header_buf[req.header_end..];
    println!("vless conn {} -> {}:{}", line.id, req.host, req.port);

    let dial_ok = match dialer
        .dial_via_proxy(line.clone(), req.host, req.port, false)
        .await
    {
        Ok(ok) => ok,
        Err(_) => {
            let _ = ws_tx.close().await;
            return;
        }
    };

    println!("dial ok {}", line.id);

    // Send VLESS response header [version=0, addon_len=0]
    if ws_tx
        .send(Message::Binary(vec![0, 0].into()))
        .await
        .is_err()
    {
        return;
    }
    if !dial_ok.rest.is_empty()
        && ws_tx
            .send(Message::Binary(dial_ok.rest.into()))
            .await
            .is_err()
    {
        return;
    }

    let (mut remote_rx, mut remote_tx) = tokio::io::split(dial_ok.stream);

    if !initial_payload.is_empty() && remote_tx.write_all(initial_payload).await.is_err() {
        let _ = ws_tx.close().await;
        return;
    }

    // Bidirectional relay with natural async backpressure + 25s WS heartbeat.
    let mut c2r = tokio::spawn(async move {
        while let Some(msg) = ws_rx.next().await {
            match msg {
                Ok(Message::Binary(data)) => {
                    if remote_tx.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
        let _ = remote_tx.shutdown().await;
    });

    let mut r2c = tokio::spawn(async move {
        let mut buf = vec![0u8; READ_BUF_SIZE];
        let mut ping_ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
        ping_ticker.tick().await; // skip immediate first tick

        loop {
            tokio::select! {
                res = remote_rx.read(&mut buf) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if ws_tx.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                _ = ping_ticker.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });

    tokio::select! {
        _ = &mut c2r => r2c.abort(),
        _ = &mut r2c => c2r.abort(),
    }
}

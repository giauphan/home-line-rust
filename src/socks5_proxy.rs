use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::auth::{copy_bidirectional_metered, AuthReject};
use crate::local_proxy::{resolve_route, ProxyRuntimeDeps, TargetRoute};
use crate::security::safe_dial_direct;
use crate::tunnel::TunnelDialError;

pub async fn run_socks5_proxy(
    bind_ip: [u8; 4],
    port: u16,
    deps: ProxyRuntimeDeps,
) -> Result<(), String> {
    let addr = SocketAddr::from((bind_ip, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("SOCKS5 proxy bind {addr} failed: {e}"))?;
    run_socks5_proxy_on_listener(listener, deps).await
}

pub async fn run_socks5_proxy_on_listener(
    listener: TcpListener,
    deps: ProxyRuntimeDeps,
) -> Result<(), String> {
    if let Ok(addr) = listener.local_addr() {
        println!(
            "SOCKS5 proxy listening on {addr} (auth={}, lan_ssrf_guard={})",
            if deps.auth.is_auth_required() {
                "on"
            } else {
                "off"
            },
            if deps.egress_policy.block_private_egress {
                "on"
            } else {
                "off"
            }
        );
    }

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("socks5 accept error: {e}");
                continue;
            }
        };
        let Ok(global_permit) = deps.global_sem.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let deps_c = deps.clone();
        tokio::spawn(async move {
            let _hold = global_permit;
            let _ = handle_socks5_client(stream, peer.ip(), deps_c).await;
        });
    }
}

async fn handle_socks5_client(
    mut client: TcpStream,
    peer_ip: IpAddr,
    deps: ProxyRuntimeDeps,
) -> Result<(), ()> {
    let _ = client.set_nodelay(true);
    if deps.auth.check_ip_banned(peer_ip).is_err() {
        return Err(());
    }

    let hs_timeout = Duration::from_millis(deps.settings.handshake_timeout_ms);
    let (permit, host, port) = tokio::time::timeout(hs_timeout, async {
        let mut head = [0u8; 2];
        client.read_exact(&mut head).await.map_err(|_| ())?;
        if head[0] != 0x05 {
            return Err(());
        }
        let mut methods = vec![0u8; head[1] as usize];
        client.read_exact(&mut methods).await.map_err(|_| ())?;

        let auth_req = deps.auth.is_auth_required();
        let mut pre_reject: Option<AuthReject> = None;

        let permit_opt = if auth_req || (methods.contains(&0x02) && !methods.contains(&0x00)) {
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
            match deps.auth.authenticate(peer_ip, Some((&ustr, &pstr))) {
                Ok(p) => {
                    client.write_all(&[0x01, 0x00]).await.map_err(|_| ())?;
                    Some(p)
                }
                Err(
                    reject @ (AuthReject::QuotaExceeded
                    | AuthReject::MaxConnsExceeded
                    | AuthReject::RouteForbidden),
                ) => {
                    client.write_all(&[0x01, 0x00]).await.map_err(|_| ())?;
                    pre_reject = Some(reject);
                    None
                }
                Err(_) => {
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
            deps.auth.authenticate(peer_ip, None).ok()
        };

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

        if pre_reject.is_some() {
            let _ = client
                .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(());
        }

        let Some(permit) = permit_opt else {
            let _ = client
                .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(());
        };

        Ok((permit, host, port))
    })
    .await
    .map_err(|_| ())??;

    if deps.egress_policy.validate_port(port).is_err() {
        let _ = client
            .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(());
    }

    let Ok(route) = resolve_route(&deps, &permit).await else {
        let _ = client
            .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(());
    };

    let dial_timeout = Duration::from_millis(deps.settings.dial_timeout_ms);
    let idle_timeout = Duration::from_millis(deps.settings.relay_idle_timeout_ms);

    match route {
        TargetRoute::Direct => {
            let upstream =
                match safe_dial_direct(&host, port, dial_timeout, &deps.egress_policy).await {
                    Ok(s) => s,
                    Err(e) => {
                        let rep = if e.is_policy_block() { 0x02 } else { 0x04 };
                        let _ = client
                            .write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        return Err(());
                    }
                };
            client
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .map_err(|_| ())?;
            let _ = copy_bidirectional_metered(client, upstream, &permit, idle_timeout).await;
            Ok(())
        }
        TargetRoute::HomeTunnel {
            agent_id,
            sticky_sid,
        } => {
            let upstream = match deps
                .hub
                .open_stream(
                    agent_id.as_deref(),
                    sticky_sid.as_deref(),
                    &host,
                    port,
                    dial_timeout,
                )
                .await
            {
                Ok(s) => s,
                Err(TunnelDialError::ForbiddenByAgent(_)) => {
                    let _ = client
                        .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(());
                }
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
            let _ = copy_bidirectional_metered(client, upstream, &permit, idle_timeout).await;
            Ok(())
        }
        TargetRoute::Upstream(line) => {
            if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
                if deps.egress_policy.validate_ip(ip).is_err() {
                    let _ = client
                        .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return Err(());
                }
            }
            let dial_ok = match deps.dialer.dial_via_proxy(line, host, port, false).await {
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
            let upstream = dial_ok.stream;
            if !dial_ok.rest.is_empty() {
                if !permit.add_down(dial_ok.rest.len() as u64) {
                    return Err(());
                }
                client.write_all(&dial_ok.rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, &permit, idle_timeout).await;
            Ok(())
        }
    }
}

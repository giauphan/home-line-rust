use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore};

use crate::auth::{
    copy_bidirectional_metered, AuthManager, AuthReject, ConnPermit, RouteDirective,
};
use crate::config::{Line, LineMap, Settings};
use crate::dial::Dialer;
pub use crate::proxy_codec::{
    decode_base64, extract_proxy_basic_auth, fnv1a_hash, parse_host_port, parse_http_url,
    scrub_plain_http_request,
};
use crate::security::{safe_dial_direct, EgressPolicy};
pub use crate::socks5_proxy::{run_socks5_proxy, run_socks5_proxy_on_listener};
use crate::tunnel::{TunnelDialError, TunnelHub};

pub const DIRECT_LINE_ID: &str = "direct";
pub const HOME_LINE_ID: &str = "home";

#[derive(Clone)]
pub struct ProxyRuntimeDeps {
    pub settings: Arc<Settings>,
    pub lines: LineMap,
    pub active_line_id: Arc<RwLock<String>>,
    pub dialer: Arc<Dialer>,
    pub auth: Arc<AuthManager>,
    pub hub: Arc<TunnelHub>,
    pub egress_policy: Arc<EgressPolicy>,
    pub global_sem: Arc<Semaphore>,
}

pub(crate) enum TargetRoute {
    Direct,
    HomeTunnel {
        agent_id: Option<String>,
        sticky_sid: Option<String>,
    },
    Upstream(Arc<Line>),
}

impl TargetRoute {
    fn canonical_tag(&self) -> String {
        match self {
            TargetRoute::Direct => DIRECT_LINE_ID.to_string(),
            TargetRoute::HomeTunnel {
                agent_id: Some(id), ..
            } => format!("agent:{id}"),
            TargetRoute::HomeTunnel { agent_id: None, .. } => HOME_LINE_ID.to_string(),
            TargetRoute::Upstream(line) => line.id.clone(),
        }
    }
}

pub(crate) async fn resolve_route(
    deps: &ProxyRuntimeDeps,
    permit: &ConnPermit,
) -> Result<TargetRoute, ()> {
    let route = match &permit.directive {
        RouteDirective::Direct => TargetRoute::Direct,
        RouteDirective::HomeAny => TargetRoute::HomeTunnel {
            agent_id: None,
            sticky_sid: None,
        },
        RouteDirective::HomeAgent(id) => TargetRoute::HomeTunnel {
            agent_id: Some(id.clone()),
            sticky_sid: None,
        },
        RouteDirective::StickyOnly(sid) => {
            resolve_preferred_route(deps, permit, Some(sid.as_str())).await?
        }
        RouteDirective::LineOrSticky {
            selector,
            sticky_sid,
        } => resolve_named_selector(deps, selector, sticky_sid.as_deref()).await?,
        RouteDirective::Default => resolve_preferred_route(deps, permit, None).await?,
    };

    if !permit.is_route_allowed(&route.canonical_tag()) {
        return Err(());
    }
    Ok(route)
}

async fn resolve_preferred_route(
    deps: &ProxyRuntimeDeps,
    permit: &ConnPermit,
    sticky_sid: Option<&str>,
) -> Result<TargetRoute, ()> {
    let active = deps.active_line_id.read().await.trim().to_string();
    let candidate = if !permit.allowed_routes.is_empty()
        && (active.is_empty() || !permit.is_route_allowed(&active))
    {
        permit.allowed_routes[0].clone()
    } else {
        active
    };

    if !candidate.is_empty() {
        return resolve_named_selector(deps, &candidate, sticky_sid).await;
    }

    if deps.hub.agent_count().await > 0 {
        return Ok(TargetRoute::HomeTunnel {
            agent_id: None,
            sticky_sid: sticky_sid.map(|s| s.to_string()),
        });
    }

    let map = deps.lines.read().await;
    if !map.is_empty() {
        let mut sorted: Vec<Arc<Line>> = map.values().cloned().collect();
        sorted.sort_by(|a, b| a.id.cmp(&b.id));
        if let Some(sid) = sticky_sid {
            let idx = (fnv1a_hash(sid.as_bytes()) as usize) % sorted.len();
            return Ok(TargetRoute::Upstream(sorted[idx].clone()));
        }
        return Ok(TargetRoute::Upstream(sorted[0].clone()));
    }

    Ok(TargetRoute::Direct)
}

async fn resolve_named_selector(
    deps: &ProxyRuntimeDeps,
    selector: &str,
    sticky_sid: Option<&str>,
) -> Result<TargetRoute, ()> {
    let sel = selector.trim();
    if sel.eq_ignore_ascii_case(DIRECT_LINE_ID) {
        return Ok(TargetRoute::Direct);
    }
    if sel.eq_ignore_ascii_case(HOME_LINE_ID) {
        return Ok(TargetRoute::HomeTunnel {
            agent_id: None,
            sticky_sid: sticky_sid.map(|s| s.to_string()),
        });
    }
    if let Some(agent_id) = sel
        .strip_prefix("agent:")
        .or_else(|| sel.strip_prefix("agent-"))
    {
        if !agent_id.is_empty() {
            return Ok(TargetRoute::HomeTunnel {
                agent_id: Some(agent_id.to_string()),
                sticky_sid: sticky_sid.map(|s| s.to_string()),
            });
        }
    }

    let map = deps.lines.read().await;
    if let Some(found) = map.values().find(|l| {
        l.id == sel
            || sel
                .strip_prefix("line-")
                .map(|stripped| l.id == stripped || l.id == sel)
                .unwrap_or(false)
    }) {
        return Ok(TargetRoute::Upstream(found.clone()));
    }

    Err(())
}

pub async fn run_http_proxy(
    bind_ip: [u8; 4],
    port: u16,
    deps: ProxyRuntimeDeps,
) -> Result<(), String> {
    let addr = SocketAddr::from((bind_ip, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("HTTP proxy bind {addr} failed: {e}"))?;
    run_http_proxy_on_listener(listener, deps).await
}

pub async fn run_http_proxy_on_listener(
    listener: TcpListener,
    deps: ProxyRuntimeDeps,
) -> Result<(), String> {
    if let Ok(addr) = listener.local_addr() {
        println!(
            "HTTP proxy listening on {addr} (auth={}, lan_ssrf_guard={})",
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
                eprintln!("http proxy accept error: {e}");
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
            let _ = handle_http_client(stream, peer.ip(), deps_c).await;
        });
    }
}

async fn handle_http_client(
    mut client: TcpStream,
    peer_ip: IpAddr,
    deps: ProxyRuntimeDeps,
) -> Result<(), ()> {
    let _ = client.set_nodelay(true);

    if let Err(AuthReject::IpBanned { retry_after_secs }) = deps.auth.check_ip_banned(peer_ip) {
        let resp = format!(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry_after_secs}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = client.write_all(resp.as_bytes()).await;
        return Err(());
    }

    let hs_timeout = Duration::from_millis(deps.settings.handshake_timeout_ms);
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];

    let header_end = tokio::time::timeout(hs_timeout, async {
        loop {
            let n = client.read(&mut tmp).await.map_err(|_| ())?;
            if n == 0 {
                return Err(());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok(pos);
            }
            if buf.len() > 16_384 {
                return Err(());
            }
        }
    })
    .await
    .map_err(|_| ())??;

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let first_line = head.lines().next().ok_or(())?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    let version = parts.next().unwrap_or("HTTP/1.1");

    let creds = extract_proxy_basic_auth(&head);
    let permit = match deps.auth.authenticate(
        peer_ip,
        creds.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
    ) {
        Ok(p) => p,
        Err(AuthReject::InvalidCredentials) => {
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
        Err(AuthReject::IpBanned { retry_after_secs }) => {
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry_after_secs}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = client.write_all(resp.as_bytes()).await;
            return Err(());
        }
        Err(AuthReject::QuotaExceeded | AuthReject::MaxConnsExceeded) => {
            let _ = client
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return Err(());
        }
        Err(AuthReject::Disabled | AuthReject::Expired | AuthReject::RouteForbidden) => {
            let _ = client
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return Err(());
        }
    };

    let Ok(route) = resolve_route(&deps, &permit).await else {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return Err(());
    };

    let dial_timeout = Duration::from_millis(deps.settings.dial_timeout_ms);
    let idle_timeout = Duration::from_millis(deps.settings.relay_idle_timeout_ms);

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(target, 443).ok_or(())?;
        if deps.egress_policy.validate_port(port).is_err() {
            let _ = client
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
            return Err(());
        }
        let client_rest = &buf[header_end + 4..];
        relay_http_connect(
            client,
            route,
            host,
            port,
            client_rest,
            &permit,
            &deps,
            dial_timeout,
            idle_timeout,
        )
        .await
    } else {
        let (host, port, origin_path) = parse_http_url(target).ok_or(())?;
        if deps.egress_policy.validate_port(port).is_err() {
            let _ = client
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
            return Err(());
        }
        let rebuilt = scrub_plain_http_request(method, &origin_path, version, &head);
        let body_rest = &buf[header_end + 4..];
        relay_http_plain(
            client,
            route,
            host,
            port,
            &rebuilt,
            body_rest,
            &permit,
            &deps,
            dial_timeout,
            idle_timeout,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_http_connect(
    mut client: TcpStream,
    route: TargetRoute,
    host: String,
    port: u16,
    client_rest: &[u8],
    permit: &ConnPermit,
    deps: &ProxyRuntimeDeps,
    dial_timeout: Duration,
    idle_timeout: Duration,
) -> Result<(), ()> {
    match route {
        TargetRoute::Direct => {
            let mut upstream =
                match safe_dial_direct(&host, port, dial_timeout, &deps.egress_policy).await {
                    Ok(s) => s,
                    Err(e) => {
                        let code = if e.is_policy_block() {
                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".as_slice()
                        } else {
                            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".as_slice()
                        };
                        let _ = client.write_all(code).await;
                        return Err(());
                    }
                };
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .map_err(|_| ())?;
            if !client_rest.is_empty() {
                if !permit.add_up(client_rest.len() as u64) {
                    return Err(());
                }
                upstream.write_all(client_rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, permit, idle_timeout).await;
            Ok(())
        }
        TargetRoute::HomeTunnel {
            agent_id,
            sticky_sid,
        } => {
            let mut upstream = match deps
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
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
                Err(TunnelDialError::NoAgentConnected | TunnelDialError::AgentNotFound(_)) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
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
            if !client_rest.is_empty() {
                if !permit.add_up(client_rest.len() as u64) {
                    return Err(());
                }
                upstream.write_all(client_rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, permit, idle_timeout).await;
            Ok(())
        }
        TargetRoute::Upstream(line) => {
            if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
                if deps.egress_policy.validate_ip(ip).is_err() {
                    let _ = client
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
            }
            let dial_ok = match deps.dialer.dial_via_proxy(line, host, port, false).await {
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
                if !permit.add_down(dial_ok.rest.len() as u64) {
                    return Err(());
                }
                client.write_all(&dial_ok.rest).await.map_err(|_| ())?;
            }
            if !client_rest.is_empty() {
                if !permit.add_up(client_rest.len() as u64) {
                    return Err(());
                }
                upstream.write_all(client_rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, permit, idle_timeout).await;
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_http_plain(
    mut client: TcpStream,
    route: TargetRoute,
    host: String,
    port: u16,
    rebuilt: &str,
    body_rest: &[u8],
    permit: &ConnPermit,
    deps: &ProxyRuntimeDeps,
    dial_timeout: Duration,
    idle_timeout: Duration,
) -> Result<(), ()> {
    match route {
        TargetRoute::Direct => {
            let mut upstream =
                match safe_dial_direct(&host, port, dial_timeout, &deps.egress_policy).await {
                    Ok(s) => s,
                    Err(e) => {
                        let code = if e.is_policy_block() {
                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".as_slice()
                        } else {
                            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".as_slice()
                        };
                        let _ = client.write_all(code).await;
                        return Err(());
                    }
                };
            if !permit.add_up((rebuilt.len() + body_rest.len()) as u64) {
                return Err(());
            }
            upstream
                .write_all(rebuilt.as_bytes())
                .await
                .map_err(|_| ())?;
            if !body_rest.is_empty() {
                upstream.write_all(body_rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, permit, idle_timeout).await;
            Ok(())
        }
        TargetRoute::HomeTunnel {
            agent_id,
            sticky_sid,
        } => {
            let mut upstream = match deps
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
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
                Err(TunnelDialError::NoAgentConnected | TunnelDialError::AgentNotFound(_)) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
                Err(_) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
            };
            if !permit.add_up((rebuilt.len() + body_rest.len()) as u64) {
                return Err(());
            }
            upstream
                .write_all(rebuilt.as_bytes())
                .await
                .map_err(|_| ())?;
            if !body_rest.is_empty() {
                upstream.write_all(body_rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, permit, idle_timeout).await;
            Ok(())
        }
        TargetRoute::Upstream(line) => {
            if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
                if deps.egress_policy.validate_ip(ip).is_err() {
                    let _ = client
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
            }
            let dial_ok = match deps.dialer.dial_via_proxy(line, host, port, false).await {
                Ok(ok) => ok,
                Err(_) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return Err(());
                }
            };
            let mut upstream = dial_ok.stream;
            if !permit.add_up((rebuilt.len() + body_rest.len()) as u64) {
                return Err(());
            }
            upstream
                .write_all(rebuilt.as_bytes())
                .await
                .map_err(|_| ())?;
            if !body_rest.is_empty() {
                upstream.write_all(body_rest).await.map_err(|_| ())?;
            }
            if !dial_ok.rest.is_empty() {
                if !permit.add_down(dial_ok.rest.len() as u64) {
                    return Err(());
                }
                client.write_all(&dial_ok.rest).await.map_err(|_| ())?;
            }
            let _ = copy_bidirectional_metered(client, upstream, permit, idle_timeout).await;
            Ok(())
        }
    }
}

#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use relay_entry_rs::auth::{
    parse_directive_suffix, AuthManager, AuthReject, RouteDirective, TenantConfig,
    MAX_TRACKED_JAIL_IPS,
};
use relay_entry_rs::config::Settings;
use relay_entry_rs::proxy_codec::{
    decode_base64, extract_proxy_basic_auth, parse_host_port, parse_http_url,
    scrub_plain_http_request,
};
use relay_entry_rs::security::{
    constant_time_eq, is_forbidden_egress_ip, safe_dial_direct, validate_target_host_syntax,
    EgressError, EgressPolicy,
};
use relay_entry_rs::spawn_server_with_handle;
use relay_entry_rs::tunnel_proto::{
    truncate_utf8_bytes, TunnelFrame, ERR_CODE_FORBIDDEN, MAX_FRAME_PAYLOAD,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, RwLock};

async fn spawn_echo_http_target(tag: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
    let port = listener.local_addr().expect("target addr").port();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if req_str.starts_with("RAW-ECHO:") {
                    let _ = stream.write_all(&buf[..n]).await;
                    let _ = stream.shutdown().await;
                } else {
                    let body = format!("EXIT={tag}\nREQ={req_str}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    (port, handle)
}

fn encode_b64(input: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = input.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let b0 = b[i];
        let b1 = if i + 1 < b.len() { b[i + 1] } else { 0 };
        let b2 = if i + 2 < b.len() { b[i + 2] } else { 0 };
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < b.len() {
            out.push(T[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < b.len() {
            out.push(T[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

#[test]
fn test_ssrf_lan_cgnat_ipv6_mapped_and_fqdn_trailing_dot_guards() {
    let blocked_cases = [
        "127.0.0.1",
        "127.255.255.254",
        "10.0.0.1",
        "172.16.0.1",
        "172.31.255.254",
        "192.168.1.1",
        "192.168.100.1",
        "100.64.0.1",
        "100.127.255.254",
        "169.254.169.254",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "fe80::1",
        "fc00::1",
        "fd12:3456:789a::1",
        "::ffff:127.0.0.1",
        "::ffff:192.168.1.1",
        "::ffff:169.254.169.254",
        "::ffff:100.64.1.1",
        "64:ff9b::192.168.1.1",
        "2001:db8::1",
    ];
    for raw in blocked_cases {
        let ip: IpAddr = raw.parse().expect("valid ip");
        assert!(
            is_forbidden_egress_ip(ip, false),
            "expected {raw} to be blocked by LAN/SSRF guard"
        );
    }

    let public_cases = [
        "1.1.1.1",
        "8.8.8.8",
        "172.15.255.254",
        "172.32.0.1",
        "100.63.255.254",
        "100.128.0.1",
        "2606:4700:4700::1111",
        "::ffff:1.1.1.1",
    ];
    for raw in public_cases {
        let ip: IpAddr = raw.parse().expect("valid public ip");
        assert!(
            !is_forbidden_egress_ip(ip, false),
            "expected {raw} to be allowed public egress"
        );
    }

    // Regression (SA-06): FQDN trailing root dot bypass (`localhost.`, `router.local.`, `modem.home.arpa.`)
    let policy = EgressPolicy::default();
    for fqdn_lan in [
        "localhost",
        "localhost.",
        "admin.localhost.",
        "router.local.",
        "nas.lan.",
        "kube.internal.",
        "ont.home.arpa.",
        ".",
    ] {
        assert!(
            validate_target_host_syntax(fqdn_lan, &policy).is_err(),
            "expected FQDN LAN target '{fqdn_lan}' to be blocked"
        );
    }
    assert_eq!(
        validate_target_host_syntax("api.ipify.org.", &policy).ok(),
        Some("api.ipify.org")
    );
}

#[test]
fn test_constant_time_utf8_truncation_and_codec_invariants() {
    assert!(constant_time_eq(b"secret-123", b"secret-123"));
    assert!(!constant_time_eq(b"secret-123", b"secret-124"));
    assert!(!constant_time_eq(b"secret-123", b"secret-12"));
    assert!(!constant_time_eq(b"", b"a"));

    // Regression (SA-11): Multibyte UTF-8 straddling the 512-byte OpenErr message boundary
    let multibyte = format!("{}🏠🚫Lỗi", "a".repeat(510));
    assert_eq!(truncate_utf8_bytes(&multibyte, 512).len(), 510);
    let err_frame = TunnelFrame::OpenErr {
        stream_id: 7,
        code: ERR_CODE_FORBIDDEN,
        message: multibyte,
    };
    let encoded_err = err_frame.encode().expect("utf8 safe encode");
    let decoded_err = TunnelFrame::decode(&encoded_err).expect("utf8 safe decode");
    if let TunnelFrame::OpenErr { message, .. } = decoded_err {
        assert_eq!(message.len(), 510);
        assert!(!message.contains('\u{FFFD}'));
    } else {
        panic!("expected OpenErr");
    }

    let frames = vec![
        TunnelFrame::Open {
            stream_id: 42,
            host: "example.com".to_string(),
            port: 443,
        },
        TunnelFrame::OpenOk { stream_id: 42 },
        TunnelFrame::OpenErr {
            stream_id: 42,
            code: ERR_CODE_FORBIDDEN,
            message: "LAN blocked".to_string(),
        },
        TunnelFrame::Data {
            stream_id: 42,
            data: Bytes::from_static(b"hello residential tunnel"),
        },
        TunnelFrame::Close { stream_id: 42 },
        TunnelFrame::Ping {
            ts_ms: 1_700_000_000_123,
        },
        TunnelFrame::Pong {
            ts_ms: 1_700_000_000_123,
        },
    ];
    for f in frames {
        let bin = f.encode().expect("encode");
        let dec = TunnelFrame::decode(&bin).expect("decode");
        assert_eq!(f, dec);
    }

    assert!(TunnelFrame::Data {
        stream_id: 1,
        data: Bytes::from(vec![0u8; MAX_FRAME_PAYLOAD + 1]),
    }
    .encode()
    .is_err());

    // Regression (SA-29): Mixed-case `BaSiC ` accepted, duplicate `Proxy-Authorization` rejected
    let mixed_basic =
        "CONNECT a.com:443 HTTP/1.1\r\nProxy-Authorization:   BaSiC dXNlcjpwYXNz  \r\n\r\n";
    assert_eq!(
        extract_proxy_basic_auth(mixed_basic),
        Some(("user".to_string(), "pass".to_string()))
    );
    let dup_auth = "CONNECT a.com:443 HTTP/1.1\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n";
    assert_eq!(extract_proxy_basic_auth(dup_auth), None);

    let raw_req = "GET /ip HTTP/1.1\r\nHost: check.example.com\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\nProxy-Connection: keep-alive\r\nX-Forwarded-For: 10.0.0.2\r\nVia: 1.1 evil\r\nConnection: keep-alive, X-Custom-Hop\r\nX-Custom-Hop: leak\r\nUser-Agent: Mozilla/5.0\r\n\r\n";
    let creds = extract_proxy_basic_auth(raw_req).expect("creds");
    assert_eq!(creds, ("user".to_string(), "pass".to_string()));
    assert_eq!(decode_base64("dXNlcjpwYXNz").expect("b64"), b"user:pass");
    assert_eq!(decode_base64("dX=NlcjpwYXNz"), None);
    assert_eq!(
        parse_host_port("[2606:4700::1111]:8443", 443),
        Some(("2606:4700::1111".to_string(), 8443))
    );
    assert_eq!(parse_host_port("example.com:+80", 80), None);
    assert_eq!(parse_host_port("user@example.com:443", 443), None);
    assert_eq!(
        parse_http_url("HtTp://example.com:8080/test?q=1#frag"),
        Some(("example.com".to_string(), 8080, "/test?q=1".to_string()))
    );
    assert_eq!(
        parse_http_url("HTTP://example.com?a=1"),
        Some(("example.com".to_string(), 80, "/?a=1".to_string()))
    );

    let scrubbed = scrub_plain_http_request("GET", "/ip", "HTTP/1.1", raw_req);
    assert!(!scrubbed.to_ascii_lowercase().contains("proxy-"));
    assert!(!scrubbed.to_ascii_lowercase().contains("x-forwarded-for"));
    assert!(!scrubbed.to_ascii_lowercase().contains("via:"));
    assert!(!scrubbed.to_ascii_lowercase().contains("x-custom-hop"));
    assert!(scrubbed.contains("User-Agent: Mozilla/5.0"));
}

#[test]
fn test_multi_tenant_auth_quotas_conns_and_fail2ban_8192_cap() {
    let auth = AuthManager::new("", "", None, 3, 120);
    auth.upsert_user(
        TenantConfig {
            username: "friend_nam".to_string(),
            password: "nam_secret_99".to_string(),
            enabled: true,
            max_conns: 2,
            quota_bytes: 1000,
            rate_limit_kbps: 0,
            expires_at: None,
            allowed_routes: vec!["home".to_string()],
            note: "friend".to_string(),
        },
        false,
    )
    .expect("upsert");

    let ip_good = IpAddr::V4(Ipv4Addr::new(203, 113, 10, 5));
    let ip_scanner = IpAddr::V6(Ipv6Addr::LOCALHOST);

    // 3 bad attempts trigger Fail2Ban for ip_scanner
    for _ in 0..3 {
        assert_eq!(
            auth.authenticate(ip_scanner, Some(("friend_nam", "wrong")))
                .err(),
            Some(AuthReject::InvalidCredentials)
        );
    }
    assert!(matches!(
        auth.authenticate(ip_scanner, Some(("friend_nam", "nam_secret_99"))),
        Err(AuthReject::IpBanned { .. })
    ));

    // Regression (SA-28): 9,000-IP botnet spray must cap IpJail at <= 8,192 entries while keeping active bans!
    for i in 0..9_000u32 {
        let bot_ip = IpAddr::V4(Ipv4Addr::from(0x0B00_0000 | i));
        let _ = auth.authenticate(bot_ip, Some(("friend_nam", "bad")));
    }
    assert_eq!(auth.tracked_ip_count(), MAX_TRACKED_JAIL_IPS);
    assert!(matches!(
        auth.authenticate(ip_scanner, Some(("friend_nam", "nam_secret_99"))),
        Err(AuthReject::IpBanned { .. })
    ));

    // Route restriction check: `friend_nam-direct` rejected because only `home` is allowed
    assert_eq!(
        auth.authenticate(ip_good, Some(("friend_nam-direct", "nam_secret_99")))
            .err(),
        Some(AuthReject::RouteForbidden)
    );

    // `friend_nam-agent-hcm1` allowed under `home` umbrella!
    let p1 = auth
        .authenticate(ip_good, Some(("friend_nam-agent-hcm1", "nam_secret_99")))
        .expect("p1");
    assert_eq!(p1.directive, RouteDirective::HomeAgent("hcm1".to_string()));
    let p2 = auth
        .authenticate(ip_good, Some(("friend_nam", "nam_secret_99")))
        .expect("p2");

    // 3rd concurrent connection exceeds max_conns = 2
    assert_eq!(
        auth.authenticate(ip_good, Some(("friend_nam", "nam_secret_99")))
            .err(),
        Some(AuthReject::MaxConnsExceeded)
    );
    drop(p2);

    // After drop(p2), slot is freed immediately
    let p3 = auth
        .authenticate(ip_good, Some(("friend_nam-sid-browser7", "nam_secret_99")))
        .expect("p3");
    assert_eq!(parse_directive_suffix("sid-browser7"), p3.directive);

    // Exceed 1000-byte quota
    assert!(p1.add_up(600));
    assert!(!p3.add_down(500));
    drop(p1);
    drop(p3);

    assert_eq!(
        auth.authenticate(ip_good, Some(("friend_nam", "nam_secret_99")))
            .err(),
        Some(AuthReject::QuotaExceeded)
    );
    assert!(auth.reset_quota("friend_nam"));
    assert!(auth
        .authenticate(ip_good, Some(("friend_nam", "nam_secret_99")))
        .is_ok());
}

#[tokio::test]
async fn test_e2e_reverse_tunnel_cgnat_http_socks5_ssrf_and_admin() {
    let (target_port, target_task) = spawn_echo_http_target("HOME_FIBER_VN").await;

    let mut hub_settings = Settings {
        bind_ephemeral_for_test: true,
        active_line: "home".to_string(),
        tunnel_secret: "shared-cgnat-secret-2026".to_string(),
        admin_token: "admin-master-token-2026".to_string(),
        users_file: String::new(),
        config_url: String::new(),
        selfprobe_ms: 0,
        warm_pool: false,
        block_private_egress: true,
        allow_loopback_egress: false,
        ..Default::default()
    };
    hub_settings.proxy_user = "owner".to_string();
    hub_settings.proxy_pass = "ownerpass".to_string();

    let (hub_tx, hub_rx) = oneshot::channel::<()>();
    let hub_active = Arc::new(RwLock::new("home".to_string()));
    let (hub_handle, _hub_join) =
        spawn_server_with_handle(Arc::new(hub_settings), hub_active, false, hub_rx)
            .await
            .expect("start hub");

    let hub_ws_url = format!("ws://{}/_tunnel/ws", hub_handle.main_addr);
    let http_proxy = hub_handle.http_proxy_addr.expect("http proxy addr");
    let socks_proxy = hub_handle.socks_proxy_addr.expect("socks proxy addr");

    let client = reqwest::Client::new();
    let unauth_stats = client
        .get(format!("http://{}/_admin/stats", hub_handle.main_addr))
        .send()
        .await
        .expect("unauth stats");
    assert_eq!(unauth_stats.status().as_u16(), 401);

    let add_friend_resp = client
        .post(format!("http://{}/_admin/users", hub_handle.main_addr))
        .header("x-admin-token", "admin-master-token-2026")
        .json(&TenantConfig {
            username: "friend_minh".to_string(),
            password: "minh_token_777".to_string(),
            enabled: true,
            max_conns: 16,
            quota_bytes: 5 * 1024 * 1024,
            rate_limit_kbps: 0,
            expires_at: None,
            allowed_routes: vec!["home".to_string()],
            note: "Minh Chrome proxy".to_string(),
        })
        .send()
        .await
        .expect("add friend");
    assert_eq!(add_friend_resp.status().as_u16(), 200);

    let agent_settings = Settings {
        bind_ephemeral_for_test: true,
        local_http_port: 0,
        local_socks_port: 0,
        tunnel_hub_url: hub_ws_url,
        tunnel_secret: "shared-cgnat-secret-2026".to_string(),
        tunnel_agent_id: "home-viettel-hcm".to_string(),
        users_file: String::new(),
        config_url: String::new(),
        selfprobe_ms: 0,
        warm_pool: false,
        block_private_egress: true,
        allow_loopback_egress: true,
        ..Default::default()
    };
    let (agent_tx, agent_rx) = oneshot::channel::<()>();
    let (_agent_handle, _agent_join) = spawn_server_with_handle(
        Arc::new(agent_settings),
        Arc::new(RwLock::new("direct".to_string())),
        false,
        agent_rx,
    )
    .await
    .expect("start home agent");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if hub_handle.hub.agent_count().await == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for Home Agent to register on Hub"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Plain HTTP Proxy through VPS Hub -> Reverse Tunnel -> Home Agent -> Target
    {
        let mut s = TcpStream::connect(http_proxy)
            .await
            .expect("connect http proxy");
        let auth_b64 = encode_b64("friend_minh:minh_token_777");
        let req = format!(
            "GET http://127.0.0.1:{target_port}/check HTTP/1.1\r\n\
             Host: 127.0.0.1:{target_port}\r\n\
             Proxy-Authorization: Basic {auth_b64}\r\n\
             X-Forwarded-For: 1.2.3.4\r\n\
             User-Agent: ToolBot/1.0\r\n\
             Connection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.expect("write req");
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.expect("read resp");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "got: {text}");
        assert!(text.contains("EXIT=HOME_FIBER_VN"), "got: {text}");
        assert!(!text.to_ascii_lowercase().contains("proxy-authorization"));
        assert!(!text.to_ascii_lowercase().contains("x-forwarded-for"));
    }

    // HTTP CONNECT Tunnel + 12 Parallel Multiplexed Streams over single Reverse Tunnel
    let mut tasks = Vec::new();
    for idx in 0..12usize {
        let auth_b64 = encode_b64("friend_minh-agent-home-viettel-hcm:minh_token_777");
        tasks.push(tokio::spawn(async move {
            let mut s = TcpStream::connect(http_proxy).await.expect("connect");
            let connect_req = format!(
                "CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\n\
                 Host: 127.0.0.1:{target_port}\r\n\
                 Proxy-Authorization: Basic {auth_b64}\r\n\r\n"
            );
            s.write_all(connect_req.as_bytes())
                .await
                .expect("write connect");
            let mut head = [0u8; 39];
            s.read_exact(&mut head).await.expect("200 established");
            assert!(
                String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"),
                "unexpected connect reply"
            );
            let payload = format!("RAW-ECHO:stream-{idx}-payload-ok");
            s.write_all(payload.as_bytes())
                .await
                .expect("write payload");
            let mut echoed = Vec::new();
            s.read_to_end(&mut echoed).await.expect("read echoed");
            assert_eq!(echoed, payload.as_bytes());
        }));
    }
    for t in tasks {
        t.await.expect("parallel stream ok");
    }

    // SOCKS5 (RFC 1929 Username/Password Auth) through VPS Hub -> Home Agent
    {
        let mut s = TcpStream::connect(socks_proxy)
            .await
            .expect("socks5 connect");
        s.write_all(&[0x05, 0x01, 0x02]).await.expect("greeting");
        let mut method_rep = [0u8; 2];
        s.read_exact(&mut method_rep).await.expect("method rep");
        assert_eq!(method_rep, [0x05, 0x02]);

        let u = b"friend_minh";
        let p = b"minh_token_777";
        let mut auth_pkt = vec![0x01, u.len() as u8];
        auth_pkt.extend_from_slice(u);
        auth_pkt.push(p.len() as u8);
        auth_pkt.extend_from_slice(p);
        s.write_all(&auth_pkt).await.expect("socks auth");
        let mut auth_rep = [0u8; 2];
        s.read_exact(&mut auth_rep).await.expect("auth rep");
        assert_eq!(auth_rep, [0x01, 0x00]);

        let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        req.extend_from_slice(&target_port.to_be_bytes());
        s.write_all(&req).await.expect("socks req");
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await.expect("socks rep");
        assert_eq!(rep[1], 0x00, "expected SOCKS5 0x00 succeeded");

        s.write_all(b"RAW-ECHO:socks5-over-reverse-tunnel")
            .await
            .expect("socks write");
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.expect("socks read");
        assert_eq!(out, b"RAW-ECHO:socks5-over-reverse-tunnel");
    }

    // Home LAN Anti-SSRF Protection THROUGH the Reverse Tunnel (IP + FQDN trailing dot + SMTP port 25)
    for blocked_target in ["192.168.1.1:80", "router.local.:80", "1.1.1.1:25"] {
        let mut s = TcpStream::connect(http_proxy).await.expect("connect");
        let auth_b64 = encode_b64("friend_minh:minh_token_777");
        let req = format!(
            "CONNECT {blocked_target} HTTP/1.1\r\nHost: {blocked_target}\r\nProxy-Authorization: Basic {auth_b64}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.expect("write");
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.expect("read");
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 403"),
            "expected Home Agent to block {blocked_target} with 403, got: {text}"
        );
    }

    let strict_policy = EgressPolicy::default();
    assert_eq!(
        safe_dial_direct(
            "::ffff:192.168.1.1",
            80,
            Duration::from_secs(1),
            &strict_policy
        )
        .await
        .err(),
        Some(EgressError::BlockedIp(IpAddr::V4(Ipv4Addr::new(
            192, 168, 1, 1
        ))))
    );
    assert_eq!(
        safe_dial_direct("localhost.", 80, Duration::from_secs(1), &strict_policy)
            .await
            .err(),
        Some(EgressError::BlockedIp(IpAddr::V4(Ipv4Addr::LOCALHOST)))
    );

    let stats_json: serde_json::Value = client
        .get(format!("http://{}/_admin/stats", hub_handle.main_addr))
        .header("x-admin-token", "admin-master-token-2026")
        .send()
        .await
        .expect("stats")
        .json()
        .await
        .expect("json");

    assert_eq!(stats_json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        stats_json["tunnel_agents"][0]["agent_id"],
        "home-viettel-hcm"
    );
    let raw_stats_str = stats_json.to_string();
    assert!(
        !raw_stats_str.contains("minh_token_777"),
        "stats endpoint must never leak tenant password"
    );
    let tenants = stats_json["tenants"].as_array().expect("tenants array");
    let minh = tenants
        .iter()
        .find(|t| t["username"] == "friend_minh")
        .expect("friend_minh");
    assert!(minh["bytes_up"].as_u64().unwrap_or(0) > 200);
    assert!(minh["bytes_down"].as_u64().unwrap_or(0) > 200);

    let _ = agent_tx.send(());
    let _ = hub_tx.send(());
    target_task.abort();
}

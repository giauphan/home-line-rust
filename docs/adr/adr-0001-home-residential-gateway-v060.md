# ADR-0001: Zero-Trust Home Residential Proxy & Built-in CGNAT Reverse-Tunnel Architecture (v0.6.0)

## Context
Exposing a home residential fiber network (e.g., Viettel, VNPT, FPT in Vietnam) for external automation tools (Google Colab, Camoufox/anti-detect browsers, Playwright) and friends faces four real-world operational & security challenges:
1. **Carrier-Grade NAT (CGNAT `100.64.0.0/10`) & Dynamic PPPoE WAN IPs**: Port forwarding on the ISP ONT router is frequently impossible or unstable, and managing external `frps`/`frpc` binaries introduces configuration drift.
2. **Home LAN SSRF & Lateral Movement Risk**: Naive `TcpStream::connect` proxies allow any authenticated friend or leaked credential to hit `http://192.168.1.1` (router admin), NAS/SMB shares (`:445`), IP cameras, local services (`127.0.0.1`), or abuse DNS rebinding and IPv4-mapped IPv6 (`::ffff:192.168.1.1`).
3. **Bandwidth Starvation & IP Reputation Poisoning**: A single friend or runaway scraper can saturate residential upload bandwidth, or send outbound SMTP spam (`:25/:465/:587`) blacklisting the home IP.
4. **Credential Sharing & Brute-Force Scanning**: Public proxy ports are scanned within minutes on Shodan/Censys; a single shared password prevents per-friend revocation, traffic accounting, or speed limits.

## Decision
Upgrade `home-line-rust` (`relay-entry-rs` + `FreeHomeLine-Windows-x64.exe`) in **v0.6.0** into a self-contained **Zero-Trust Home Residential Proxy & Reverse-Tunnel Gateway**:

1. **Built-in Multiplexed CGNAT Reverse Tunnel (`src/tunnel_proto.rs`, `src/tunnel.rs`)**:
   - The exact same binary runs on a cheap public VPS as **Tunnel Hub** (`/_tunnel/ws`, authenticated via constant-time `TUNNEL_SECRET`) and on the Home PC/Mini-PC as **Home Agent** (`TUNNEL_HUB_URL=ws://...` or `wss://...`).
   - Multiplexes concurrent TCP streams over a single outbound WebSocket connection using a 9-byte binary frame header (`OPEN`, `OPEN_OK`, `OPEN_ERR`, `DATA`, `CLOSE`, `PING`, `PONG`) with per-stream bounded channels (`64` frames x `32 KiB` backpressure) and exponential-backoff auto-reconnect.
2. **DNS-Pinning Anti-SSRF & LAN Firewall (`src/security.rs`)**:
   - Enabled by default (`BLOCK_PRIVATE_EGRESS=1`). Normalizes IPv4-mapped/compatible IPv6 and NAT64 prefixes, resolves DNS once, validates **every** returned `IpAddr` against loopback, RFC1918 (`10/8`, `172.16/12`, `192.168/16`), CGNAT (`100.64/10`), link-local/metadata (`169.254/16`, `fe80::/10`), and ULA (`fc00::/7`), and dials the pinned `SocketAddr` directly (eliminating DNS-rebinding TOCTOU).
   - Blocks SMTP spam & SMB ports (`25, 135, 137, 138, 139, 445, 465, 587, 2525`) by default.
3. **Multi-Tenant Identity, Quotas, Token-Bucket QoS & Fail2Ban (`src/auth.rs`)**:
   - Supports isolated per-friend/per-tool accounts (`users.json` + runtime Admin API + GUI tab) with constant-time password verification, `max_conns`, `quota_bytes` (enforced mid-stream), `rate_limit_kbps` bandwidth shaping, `expires_at`, `allowed_routes`, and sliding-window per-IP Fail2Ban (`AUTH_MAX_FAILURES` / `AUTH_BAN_SECS`).
4. **Elite Proxy Header Scrubbing & Control-Plane Admin API (`src/proxy_codec.rs`, `src/admin.rs`)**:
   - Strips `Proxy-*`, `Via`, `Forwarded`, `X-Forwarded-For`, `X-Real-IP`, and custom `Connection:` hop-by-hop headers.
   - Exposes `X-Admin-Token`-guarded `/_admin/stats`, `/_admin/users`, and `/_admin/switch-line` endpoints alongside `/healthz`.

## Alternatives Rejected
- **ALT-1: Rely solely on external `frp` (`frps` + `frpc`)**: Rejected as primary path because users had to download, configure, and supervise two separate Go binaries and expose raw internal ports without per-agent health/routing integration. (`packaging/frp/` templates remain supported as an optional alternative.)
- **ALT-2: Unfiltered `TcpStream::connect((host, port))` in Direct/Home mode**: Rejected due to critical LAN SSRF and DNS-rebinding exposure of home routers and NAS devices.

## Consequences
- **POS-1**: Works 100% behind Viettel/VNPT/FPT CGNAT with zero router port-forwarding and zero third-party tunnel daemons.
- **POS-2**: Friends and external tools cannot touch `192.168.x.x` home devices or saturate family bandwidth when `rate_limit_kbps` and `quota_bytes` are set.
- **NEG-1**: Local loopback targets (`127.0.0.1`) are blocked by default in production when `BLOCK_PRIVATE_EGRESS=1` unless explicitly disabled for trusted local debugging.

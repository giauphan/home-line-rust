# Free Home Line v0.7.1 — Home Residential Proxy & CGNAT Reverse-Tunnel Gateway

Zero-trust Rust residential/home proxy & multiplexed CGNAT reverse-tunnel gateway packaged as a **single self-contained Windows desktop app (`FreeHomeLine-Windows-x64.exe`)** and **static Linux binaries (`relay-entry-rs` amd64 & arm64)**.

Safely expose your **home fiber IP (Viettel / VNPT / FPT / global ISPs)** to external automation tools (**Google Colab, Camoufox, Playwright, scrapers**) and **friends** as standard **HTTP (`10809`)** and **SOCKS5 (`10808`)** proxies — **without router port forwarding, without `frp`, without Docker, and without exposing your `192.168.x.x` Home LAN**.

## What's New in v0.7.1
- **Native Windows Single-Instance Desktop Lock & Instant Tray Wakeup:**
  - Enforces a Win32 Named Mutex (`Local\FreeHomeLine.SingleInstance.Mutex.v1`) + Named Auto-Reset Wakeup Event + `AllowSetForegroundWindow` focus handoff + explicit `AppUserModelID` (`FreeHomeLine.Desktop.App`).
  - Clicking the **Start Menu**, **Taskbar**, **Desktop shortcut**, or `.exe` while Free Home Line is already running (including hidden in the System Tray) **never spawns a duplicate window or port conflict** — it restores and focuses the existing window immediately.
  - Automatically retires leftover pre-`v0.7.1` background `FreeHomeLine` instances occupying the gateway port on upgrade, and seamlessly hands off execution when installing into `%LOCALAPPDATA%\FreeHomeLine`.
- **Native Windows System Tray Background Mode (`CLOSE_TO_TRAY=1`):**
  - Clicking `[X]` or **Hide to Tray (`Ẩn Xuống Khay`)** removes the window from the Windows Taskbar completely while keeping the embedded Tokio Gateway & CGNAT Reverse Tunnel running silently in the System Tray.
  - Left-click / double-click the System Tray icon to restore & focus the dashboard instantly, or right-click for **Open / Start Gateway / Stop Gateway / Quit**.
- **Auto-Start Gateway on Launch, Silent Boot (`--minimized` / `--headless`) & Start Menu Pinning:**
  - `AUTO_START_RELAY=1` (on by default), 1-click **Run with Windows (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` -> `--minimized`)**, **Install to Local PC (`%LOCALAPPDATA%\FreeHomeLine`) & Add to Start Menu**, and embedded `64x64` 32-bit RGBA `.ico` resource.

## Core Capabilities (v0.6.0+)
- **Built-in CGNAT Reverse Tunnel (`VPS Hub` <-> `Home Agent`, Zero-Router / Zero-FRP):**
  - Run the exact same binary on a public VPS (`TUNNEL_SECRET=...`) and on your Home PC (`TUNNEL_HUB_URL=ws://YOUR_VPS_IP:3000/_tunnel/ws` or `wss://...`).
  - Multiplexes concurrent TCP streams over an outbound WebSocket connection with bounded backpressure, RTT heartbeat telemetry, auto-reconnect, and multi-home agent routing (`home`, `agent:home-viettel`, `agent:home-fpt`).
- **Zero-Trust Home LAN Anti-SSRF Firewall (`BLOCK_PRIVATE_EGRESS=1` On by Default):**
  - DNS-pinning outbound dialer blocks loopback (`127.0.0.0/8`, `::1`), Home LAN RFC1918 (`192.168.0.0/16`, `10.0.0.0/8`, `172.16.0.0/12`), ISP CGNAT (`100.64.0.0/10`), Link-Local/Cloud Metadata (`169.254.0.0/16`, `fe80::/10`), IPv4-mapped IPv6 (`::ffff:192.168.1.1`), NAT64, and DNS-rebinding attacks.
  - Blocks SMTP spam & SMB ports (`25, 135, 137, 138, 139, 445, 465, 587, 2525`) by default to protect your residential IP reputation.
- **Multi-Friend & Tool Accounts (`users.json` + GUI Tab + Admin API):**
  - Isolate every friend and automation tool with dedicated `username:password` (constant-time verified), `max_conns`, `quota_bytes` (live mid-stream cutoff), `rate_limit_kbps` (bandwidth shaping so home gaming/streaming never lags), `expires_at`, and `allowed_routes`.
  - Built-in sliding-window **Per-IP Fail2Ban Jail** (`AUTH_MAX_FAILURES=8`, `AUTH_BAN_SECS=300`) stops internet password scanners automatically.
- **Elite Anonymity & Flexible Username Routing Suffixes:**
  - Strips `Proxy-*`, `Via`, `Forwarded`, `X-Forwarded-For`, `X-Real-IP`, and custom hop-by-hop headers.
  - Per-request routing via username suffixes: `user:pass`, `user-home:pass`, `user-agent-hcm1:pass`, `user-direct:pass`, `user-sid-browser42:pass`.

## Topology Quick Start (Bypassing CGNAT for Tools & Friends)

### 1. On Your Public Linux VPS (Hub)
```bash
export PORT=3000
export LOCAL_HTTP_PORT=10809
export LOCAL_SOCKS_PORT=10808
export ALLOW_LAN=1
export ACTIVE_LINE=home
export TUNNEL_SECRET="replace-with-strong-32char-secret"
export ADMIN_TOKEN="replace-with-strong-admin-token"
export USERS_FILE="./users.json"
./relay-entry-rs
```

### 2. On Your Home Windows PC or Linux Mini-PC (Behind CGNAT)
Open **`FreeHomeLine-Windows-x64.exe`** -> **Settings (`Cài Đặt & Tunnel`)** (or set in `relay.env`):
- **VPS Hub WS URL (`TUNNEL_HUB_URL`)**: `ws://YOUR_VPS_IP:3000/_tunnel/ws` (or `wss://tunnel.yourdomain.com/_tunnel/ws` behind TLS/Cloudflare)
- **Tunnel Shared Secret (`TUNNEL_SECRET`)**: same secret as VPS
- **Home Agent ID (`TUNNEL_AGENT_ID`)**: `home-main`
- **Protect Home LAN (`BLOCK_PRIVATE_EGRESS`)**: Enabled (`1`)
- Enable **Run with Windows (`Tự chạy ngầm cùng Windows`)** and click **Add to Start Menu (`Thêm Vào Start Menu`)** — your home fiber IP stays online silently in the Windows System Tray!

### 3. Test from Colab, Automation Tools, or Friend's Browser
```bash
# HTTP / HTTPS Proxy
curl -x http://friend_nam:TOKEN@YOUR_VPS_IP:10809 https://api.ipify.org?format=json

# SOCKS5 with Remote DNS (zero local DNS leak)
curl -x socks5h://tool_colab:TOKEN@YOUR_VPS_IP:10808 https://api.ipify.org?format=json

# Live Admin Telemetry & Dynamic Friend Account Provisioning
curl -H "X-Admin-Token: $ADMIN_TOKEN" http://127.0.0.1:3000/_admin/stats
```

## Local Build & Test
```bash
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release -p relay-entry-rs
cargo build --release -p relay-manager
```

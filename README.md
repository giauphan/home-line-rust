# Free Home Line v0.7.2 — Home Residential Proxy & CGNAT Reverse-Tunnel Gateway

Zero-trust Rust residential/home proxy & multiplexed CGNAT reverse-tunnel gateway packaged as a **single self-contained Windows desktop app (`FreeHomeLine-Windows-x64.exe`)** and **static Linux binaries (`relay-entry-rs` amd64 & arm64)**.

Safely expose your **home fiber IP (Viettel / VNPT / FPT / global ISPs)** to external automation tools (**Google Colab, Camoufox, Playwright, scrapers**) and **friends** as standard **HTTP (`10809` / `20809`)** and **SOCKS5 (`10808` / `20808`)** proxies — **without router port forwarding, without `frp`, without Docker, and without exposing your `192.168.x.x` Home LAN**.

## What's New in v0.7.2
- **1-Click Friend Link Sharing & Live Cloud VPS Hub Sync (`Chia Sẻ Bạn Bè` Tab):**
  - Automatically derives your public VPS host & Admin URL directly from `TUNNEL_HUB_URL` (e.g. `ws://137.131.29.170:23000/_tunnel/ws`) with dedicated `PUBLIC_HTTP_PORT` (`20809`) and `PUBLIC_SOCKS_PORT` (`20808`) separate from local PC ports (`10809`/`10808`), plus optional custom DNS domain (`PUBLIC_HOST`).
  - **1-Click Copy HTTP / SOCKS5 / Share Message Card** right on **Dashboard** and per friend — ready to paste into Zalo, Telegram, or Messenger.
  - **Live VPS Hub Account Sync (`X-Admin-Token`)**: create, disable, delete, or rotate any friend's password (`Đổi Pass Mới` -> `Lưu & Đồng Bộ Lên VPS`), inspect live active connections & MB/GB consumed on the VPS Hub, and reset GB quotas in 1 click without restarting the VPS or disturbing other friends.
- **Native Windows Single-Instance Desktop Lock & Instant Tray Wakeup (v0.7.1+):**
  - Win32 Named Mutex + Auto-Reset Wakeup Event + `AllowSetForegroundWindow` + explicit `AppUserModelID` (`FreeHomeLine.Desktop.App`): clicking Start Menu, Taskbar, or `.exe` while running in the System Tray restores the existing window immediately without spawning duplicates.
- **Native Windows System Tray Background Mode, Auto-Start & Start Menu Pinning (v0.7.0+):**
  - Clicking `[X]` hides to System Tray (`CLOSE_TO_TRAY=1`), auto-starts Gateway on launch (`AUTO_START_RELAY=1`), supports `--minimized` / `--headless`, 1-click Windows Startup (`HKCU\...\Run`), and `%LOCALAPPDATA%\FreeHomeLine` install + Start Menu shortcut.

## Core Capabilities (v0.6.0+)
- **Built-in CGNAT Reverse Tunnel (`VPS Hub` <-> `Home Agent`, Zero-Router / Zero-FRP):**
  - Multiplexes concurrent TCP streams over an outbound WebSocket connection with bounded backpressure, RTT heartbeat telemetry, auto-reconnect, and multi-home agent routing (`home`, `agent:home-viettel`, `agent:home-fpt`).
- **Zero-Trust Home LAN Anti-SSRF Firewall (`BLOCK_PRIVATE_EGRESS=1` On by Default):**
  - DNS-pinning outbound dialer blocks loopback, RFC1918 Home LAN (`192.168.0.0/16`, `10.0.0.0/8`, `172.16.0.0/12`), ISP CGNAT (`100.64.0.0/10`), Cloud Metadata (`169.254.0.0/16`), IPv4-mapped IPv6, NAT64, DNS-rebinding, and SMTP spam/SMB ports.
- **Multi-Friend & Tool Accounts (`users.json` + GUI Tab + Admin API):**
  - Per-friend `username:password` (constant-time verified), `max_conns`, `quota_bytes`, `rate_limit_kbps`, `allowed_routes`, and built-in sliding-window **Per-IP Fail2Ban Jail**.

## Local Build & Test
```bash
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release -p relay-entry-rs
cargo build --release -p relay-manager
```

# Free Home Line (Single Windows EXE + Direct Home IP / URnetwork HTTP & SOCKS5 Proxy + Auth + In-App Updater)

Rust residential/home proxy & VLESS-over-WebSocket relay packaged as a **single self-contained Windows desktop app (`FreeHomeLine-Windows-x64.exe`)** and **static Linux server binary (`relay-entry-rs`)**.

Turn your own **home fiber IP (`Direct` mode)** or **URnetwork residential exits** into standard commercial-style **HTTP (`10809`)** and **SOCKS5 (`10808`)** proxies with `user:pass` authentication — ready for `curl -x`, Chrome, anti-detect browsers, and automation tools without Docker, v2rayN, or FlClash.

## Highlights (v0.5.0)
- **Direct (Home IP) Mode + 1-Click Exit Switching:**
  - Switch live between **`direct` (your own home fiber IP)** and any **URnetwork residential line** on the Dashboard without restarting.
- **Commercial-Grade Proxy Authentication (`PROXY_USER` & `PROXY_PASS`):**
  - Full **HTTP Basic Auth (`407 Proxy Authentication Required`)** and **SOCKS5 RFC 1929 Username/Password Auth** for safe public exposure via Router Port Forwarding + Cloudflare DNS (`DNS Only` grey cloud) or `frp` VPS reverse tunnel.
  - **Per-Connection Line Override:** Authenticate as `<user>-<line_id>:<pass>` (e.g., `user1-direct:pass` or `user1-line-1:pass`) to target a specific exit through the same port.
- **Public Host / Domain Copy Links:**
  - Set `PUBLIC_HOST` (e.g., `proxy.yourdomain.com` or your VPS IP) in Settings to copy ready-to-share `http://user:pass@proxy.yourdomain.com:10809` and `curl.exe -x ...` commands in 1 click.
- **Ready-to-Use `frp` Reverse Tunnel Templates (for CGNAT):**
  - Includes `packaging/frp/frps.toml.example` (Linux VPS) and `packaging/frp/frpc.toml.example` (Home Windows PC) to expose your home IP behind CGNAT with zero router configuration.
- **1-Click In-App Upgrade (Zero Data Loss):**
  - Auto-checks GitHub Releases and swaps only `FreeHomeLine-Windows-x64.exe` in place while preserving `lines.json` and `relay.env` 100%.
- **Bilingual EN / VI Desktop UI & Clean Portable Storage:**
  - Zero Docker, zero Registry keys, zero AppData files. Only `relay.env` and `lines.json` are stored next to the EXE.

## Quick Test with `curl`
```bash
# HTTP proxy (with auth)
curl -x http://user1:pass123@proxy.yourdomain.com:10809 https://api.bringyour.com/my-ip-info

# SOCKS5 proxy with remote DNS (with auth)
curl -x socks5h://user1:pass123@proxy.yourdomain.com:10808 https://api.bringyour.com/my-ip-info

# Override exit line per request via username
curl -x http://user1-direct:pass123@proxy.yourdomain.com:10809 https://api.bringyour.com/my-ip-info
```

## Build & Auto-Publish via GitHub Actions CD
Push a version tag (e.g. `v0.5.0`) to automatically build and publish a GitHub Release with:
- **`FreeHomeLine-Windows-x64.exe`** (single-EXE Windows desktop app — existing v0.4.0+ users can click **Upgrade** in-app)
- **`relay-entry-rs-linux-amd64.tar.gz`** (static headless Linux binary for VPS)

## Local Build
```bash
cargo build --release -p relay-entry-rs
cargo build --release -p relay-manager
```

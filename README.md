# Free Home Line (Single Windows EXE + Built-in HTTP/SOCKS5 Proxy + Linux Static Relay)

Rust port of `Jonnyhlkw/free-home-line/relay-entry` (VLESS-over-WebSocket, TCP only) packaged as a **single self-contained Windows desktop app (`FreeHomeLine-Windows-x64.exe`)** with an embedded **local HTTP proxy (`127.0.0.1:10809`)**, **local SOCKS5 proxy (`127.0.0.1:10808`)**, and VLESS-over-WS relay server — configure everything in the UI, zero Docker, zero v2rayN/FlClash required, zero Registry/AppData footprint.

## Highlights
- **Direct Local HTTP & SOCKS5 Proxy (No External Client Needed):**
  - Exposes ready-to-use **HTTP/HTTPS proxy** (`http://127.0.0.1:10809`) and **SOCKS5 proxy** (`socks5h://127.0.0.1:10808`) directly inside the EXE, routing all traffic through your active upstream residential proxy (`ur_host:ur_port`) with hedged dialing and warm TLS pool.
  - Works out of the box with `curl -x`, Python `requests`, Playwright, Chrome, anti-detect browsers, and automation tools.
  - Optional **Allow LAN (`0.0.0.0`)** toggle in Settings so other devices on your local network can connect to the proxy.
  - **1-Click Active Line Switching:** Click **Use** on any configured line to switch the exit IP live without restarting the relay.
  - **Built-in `Test Proxy IP` & `Copy curl`:** Verify your live exit IP via `https://api.bringyour.com/my-ip-info` right from the Dashboard.
- **Single EXE on Windows:** `relay-manager.exe` (`FreeHomeLine-Windows-x64.exe`) embeds the full Tokio + Axum + Rustls proxy & relay engine (hedged dialing, warm TLS pool, self-heal watchdog, idle self-probe).
- **100% UI Configuration:**
  - **Lines tab:** Add, edit, delete upstream residential proxy exits (`id`, `ws path`, `uuid` with 1-click **Gen UUID**, `ur_host`, `ur_port`). Automatically saves to `lines.json` next to the EXE and hot-reloads every 3 seconds.
  - **Quick VLESS Client Links:** Still includes 1-click **Copy VLESS** URI (`vless://...`) if you also want to connect from FlClash / v2rayN / Shadowrocket.
  - **Settings tab:** Configure local HTTP/SOCKS5 ports, **Allow LAN**, **Local UI (`lines.json`)** vs. **Remote `CONFIG_URL`**, hedged dialing, warm pool, and watchdog.
  - **EN / VI switcher:** Toggle English and Vietnamese live in the top bar (loads Windows `Segoe UI` for crisp Vietnamese rendering).
- **Clean Portable Storage:** Only `relay.env` and `lines.json` are created next to the EXE. Delete the folder to uninstall completely.

## Quick Test with `curl`
```bash
# HTTP proxy (default port 10809)
curl -x http://127.0.0.1:10809 https://api.bringyour.com/my-ip-info

# SOCKS5 proxy with remote DNS (default port 10808)
curl -x socks5h://127.0.0.1:10808 https://api.bringyour.com/my-ip-info
```

## Build via GitHub Actions (Recommended - 0 MB toolchain on Windows)
Push to GitHub and push a tag `v0.3.0` (or trigger **Actions -> Build Portable Releases**):
- **Windows artifact (`FreeHomeLine-Windows`):** single standalone **`FreeHomeLine-Windows-x64.exe`** — double-click to run, configure Lines & Settings in UI, click **Start Relay**.
- **Linux artifact (`FreeHomeLine-Linux`):** static headless `relay-entry-rs` bundle (`relay-entry-rs-linux-amd64.tar.gz`) for VPS / PaaS.

## Local Build
```bash
# Headless Linux server
cargo build --release -p relay-entry-rs

# Single-EXE Desktop App (Windows/Linux)
cargo build --release -p relay-manager
```

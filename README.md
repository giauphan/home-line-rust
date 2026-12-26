# Free Home Line (Single Windows EXE + Linux Static Relay)

Rust port of `Jonnyhlkw/free-home-line/relay-entry` (VLESS-over-WebSocket, TCP only) packaged as a **single self-contained Windows desktop app (`FreeHomeLine-Windows-x64.exe`)** with the relay server embedded directly inside the EXE — configure everything in the UI, zero Docker, zero Python HTTP server, zero Registry/AppData footprint.

## Highlights
- **Single EXE on Windows:** `relay-manager.exe` (`FreeHomeLine-Windows-x64.exe`) embeds the full Tokio + Axum + Rustls VLESS-over-WS relay server (hedged dialing, warm TLS pool, self-heal watchdog, idle self-probe).
- **100% UI Configuration:**
  - **Lines tab:** Add, edit, delete residential proxy exits (`id`, `ws path`, `uuid` with 1-click **Gen UUID**, `ur_host`, `ur_port`). Automatically saves to `lines.json` next to the EXE and hot-reloads every 3 seconds.
  - **Quick VLESS Client Links:** 1-click **Copy VLESS** URI (`vless://...`) for FlClash / v2rayN / Shadowrocket.
  - **Settings tab:** Switch between **Local UI (`lines.json`)** and **Remote `CONFIG_URL`**, tune port, hedged dialing, warm pool, and watchdog right in the UI.
  - **EN / VI switcher:** Toggle English and Vietnamese live in the top bar (loads Windows `Segoe UI` for crisp Vietnamese rendering).
- **Clean Portable Storage:** Only `relay.env` and `lines.json` are created next to the EXE. Delete the folder to uninstall completely.

## Build via GitHub Actions (Recommended — 0 MB toolchain on Windows)
Push to GitHub and push a tag `v0.2.0` (or trigger **Actions → Build Portable Releases**):
- **Windows artifact (`FreeHomeLine-Windows`):** single standalone **`FreeHomeLine-Windows-x64.exe`** — double-click to run, configure Lines & Settings in UI, click **Start Relay**.
- **Linux artifact (`FreeHomeLine-Linux`):** static headless `relay-entry-rs` bundle (`relay-entry-rs-linux-amd64.tar.gz`) for VPS / PaaS.

## Local Build
```bash
# Headless Linux server
cargo build --release -p relay-entry-rs

# Single-EXE Desktop App (Windows/Linux)
cargo build --release -p relay-manager
```

# relay-entry-rs + Windows Desktop Manager (Portable, No-Docker)

Rust port of `Jonnyhlkw/free-home-line/relay-entry` (VLESS-over-WebSocket, TCP only) bundled with a native **Windows Desktop Manager (`relay-manager.exe`)** built with `egui` (~5 MB, no Electron, no Docker, zero Registry/AppData footprint, live **EN / VI** UI switcher).

## Project Structure
```text
relay-entry-rs/
├── src/                         # Headless relay-entry-rs server (~3 MB)
├── gui/                         # Native Windows Desktop GUI (relay-manager.exe, EN/VI)
├── bin/                         # Compiled binaries + downloaded sing-box(.exe)
├── relay.env                    # Auto-loaded environment config
├── scripts/
│   ├── setup-linux.sh           # Linux/WSL setup + systemd --user service
│   ├── uninstall-linux.sh       # Clean Linux uninstall (--purge removes entire folder)
│   ├── setup-windows.ps1        # Native Windows setup + GUI build + Desktop shortcut + Task Scheduler
│   ├── uninstall-windows.ps1    # Clean Windows uninstall (-Purge removes entire folder)
│   └── pack-release.sh          # Portable Linux .tar.gz release packer
└── packaging/
    ├── systemd-system.service   # Container-grade sandboxed systemd system unit
    ├── podman/                  # Rootless, daemonless Podman Quadlet
    └── scoop/                   # Windows Scoop manifest (scoop uninstall --purge)
```

## 1. Windows Desktop App (`relay-manager.exe`)
Run once in PowerShell to download `sing-box.exe`, compile both `relay-entry-rs.exe` and `relay-manager.exe`, and create a Desktop shortcut:
```powershell
.\scripts\setup-windows.ps1 -CreateShortcut
```
Launch **Free Home Line Manager** from your Desktop (or `.\bin\relay-manager.exe`):
- **Top Bar:** Live status indicator + instant **EN / VI** language toggle.
- **Dashboard:** Start / Stop / Restart relay, test local endpoint (`GET /`), fetch & inspect active lines from `CONFIG_URL`, and 1-click download `sing-box.exe`.
- **Config (`relay.env`):** Visual form for `PORT`, `CONFIG_URL`, `CONFIG_TOKEN` (masked), hedged dialing, warm TLS pool, and self-heal watchdog settings.
- **Live Logs:** Real-time console output (no CMD popup window), with Clear and Copy All.
- **System & Uninstall:** Install/remove background Windows Scheduled Task (`FreeHomeLineRelay`) or run Clean Uninstall.

Clean uninstall from PowerShell:
```powershell
.\scripts\uninstall-windows.ps1 -Purge
```

## 2. Linux / WSL2 (Headless, Zero Overhead)
```bash
chmod +x scripts/*.sh
./scripts/setup-linux.sh --install-service
# Clean uninstall:
./scripts/uninstall-linux.sh --purge
```
*(For rootless container isolation without `dockerd`, use `packaging/podman/install-quadlet.sh`.)*

## 3. Prebuilt Releases via GitHub Actions
Push to GitHub and trigger `.github/workflows/release.yml` (or push a tag `v0.1.0`) to produce portable archives (`relay-entry-rs-windows-amd64.zip` with both `.exe` binaries, and `relay-entry-rs-linux-amd64.tar.gz`) that run on target machines without Rust or Docker.

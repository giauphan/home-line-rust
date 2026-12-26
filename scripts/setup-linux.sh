#!/usr/bin/env bash
# Native Linux / WSL2 setup & lightweight packaging for free-home-line + relay-entry-rs (NO Docker)
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="$ROOT_DIR/bin"
mkdir -p "$BIN_DIR"

echo "== [1/4] Checking prerequisites =="
command -v curl >/dev/null || { echo "MISSING: curl"; exit 1; }
command -v python3 >/dev/null && python3 -c 'import sys; assert sys.version_info >= (3,10)' \
  && echo "python3 (3.10+): ok" \
  || echo "NOTE: python3 3.10+ not found (only needed for free-home-line screening scripts)"

echo "== [2/4] Ensuring sing-box binary =="
if [ -x "$BIN_DIR/sing-box" ]; then
  echo "sing-box: ok ($("$BIN_DIR/sing-box" version | head -1))"
elif command -v sing-box >/dev/null; then
  echo "sing-box: found in PATH ($(sing-box version | head -1))"
else
  case "$(uname -m)" in
    x86_64) ARCH=amd64 ;;
    aarch64|arm64) ARCH=arm64 ;;
    *) echo "Unsupported arch: $(uname -m)"; exit 1 ;;
  esac
  VER=$(curl -sL https://api.github.com/repos/SagerNet/sing-box/releases/latest | grep -o '"tag_name": *"[^"]*"' | head -1 | cut -d'"' -f4)
  NUM=${VER#v}
  URL="https://github.com/SagerNet/sing-box/releases/download/${VER}/sing-box-${NUM}-linux-${ARCH}.tar.gz"
  echo "Downloading $URL"
  TMP=$(mktemp -d)
  curl -sL "$URL" -o "$TMP/sb.tar.gz"
  tar -xzf "$TMP/sb.tar.gz" -C "$TMP"
  cp "$TMP"/sing-box-*/sing-box "$BIN_DIR/sing-box"
  chmod +x "$BIN_DIR/sing-box"
  rm -rf "$TMP"
  echo "Installed $BIN_DIR/sing-box"
fi

echo "== [3/4] Building relay-entry-rs (if cargo is available) =="
if [ -x "$BIN_DIR/relay-entry-rs" ]; then
  echo "relay-entry-rs: already in $BIN_DIR/relay-entry-rs"
elif command -v cargo >/dev/null; then
  (cd "$ROOT_DIR" && cargo build --release)
  cp "$ROOT_DIR/target/release/relay-entry-rs" "$BIN_DIR/relay-entry-rs"
  chmod +x "$BIN_DIR/relay-entry-rs"
  echo "Built $BIN_DIR/relay-entry-rs"
else
  echo "NOTE: cargo not found — install Rust (https://rustup.rs) or drop prebuilt relay-entry-rs into $BIN_DIR/"
fi

echo "== [4/4] Preparing relay.env =="
if [ ! -f "$ROOT_DIR/relay.env" ]; then
  cp "$ROOT_DIR/relay.env.example" "$ROOT_DIR/relay.env"
  chmod 600 "$ROOT_DIR/relay.env"
  echo "Created $ROOT_DIR/relay.env (chmod 600) — edit CONFIG_URL before starting."
else
  echo "relay.env already exists."
fi

if [ "${1:-}" = "--install-service" ]; then
  UNIT_DIR="$HOME/.config/systemd/user"
  mkdir -p "$UNIT_DIR"
  cat > "$UNIT_DIR/relay-entry-rs.service" <<EOF
[Unit]
Description=free-home-line relay-entry-rs (VLESS-over-WS)
After=network-online.target

[Service]
Type=simple
WorkingDirectory=$ROOT_DIR
EnvironmentFile=$ROOT_DIR/relay.env
ExecStart=$BIN_DIR/relay-entry-rs
Restart=always
RestartSec=2
# Lightweight user-level hardening (works without root)
NoNewPrivileges=yes
UMask=0077
MemoryMax=64M

[Install]
WantedBy=default.target
EOF
  systemctl --user daemon-reload
  systemctl --user enable --now relay-entry-rs.service
  echo "Installed & started systemd user service: relay-entry-rs.service"
  echo "Check logs: journalctl --user -u relay-entry-rs -f"
  echo "Uninstall cleanly: $ROOT_DIR/scripts/uninstall-linux.sh [--purge]"
else
  echo
  echo "Done! Next:"
  echo "  1. Edit $ROOT_DIR/relay.env (set CONFIG_URL)"
  echo "  2. Run directly: $BIN_DIR/relay-entry-rs"
  echo "  3. Or install background auto-restart service (no Docker, no root):"
  echo "     $0 --install-service"
fi

#!/usr/bin/env bash
# Build & install rootless Podman Quadlet (zero dockerd overhead).
# Uninstall cleanly:
#   systemctl --user stop relay-entry-rs 2>/dev/null || true
#   rm -f ~/.config/containers/systemd/relay-entry-rs.container
#   systemctl --user daemon-reload
#   podman rmi localhost/relay-entry-rs:latest
#   rm -rf ~/.config/relay-entry-rs
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
CFG_DIR="$HOME/.config/relay-entry-rs"
QUAD_DIR="$HOME/.config/containers/systemd"

command -v podman >/dev/null || { echo "Install podman first (e.g. sudo apt install -y podman)"; exit 1; }

mkdir -p "$CFG_DIR" "$QUAD_DIR"
if [ ! -f "$CFG_DIR/relay.env" ]; then
  cp "$ROOT_DIR/relay.env.example" "$CFG_DIR/relay.env"
  chmod 600 "$CFG_DIR/relay.env"
  echo "Created $CFG_DIR/relay.env — edit CONFIG_URL before starting."
fi

echo "Building tiny scratch image with podman..."
podman build -t localhost/relay-entry-rs:latest "$ROOT_DIR"

cp "$ROOT_DIR/packaging/podman/relay-entry-rs.container" "$QUAD_DIR/relay-entry-rs.container"
systemctl --user daemon-reload
systemctl --user restart relay-entry-rs
echo "Running via Podman Quadlet! Logs: journalctl --user -u relay-entry-rs -f"

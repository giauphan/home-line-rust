#!/usr/bin/env bash
# Clean uninstall for relay-entry-rs on Linux / WSL2.
# Usage:
#   ./scripts/uninstall-linux.sh          # stop/remove service + generated binaries/cache (keeps source & relay.env)
#   ./scripts/uninstall-linux.sh --purge  # stop/remove service + delete the entire project folder
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
UNIT_FILE="$HOME/.config/systemd/user/relay-entry-rs.service"
PURGE=0
[ "${1:-}" = "--purge" ] && PURGE=1

echo "== Stopping & removing systemd user service (if installed) =="
if command -v systemctl >/dev/null 2>&1; then
  systemctl --user disable --now relay-entry-rs.service 2>/dev/null || true
  if [ -f "$UNIT_FILE" ]; then
    rm -f "$UNIT_FILE"
    echo "Removed $UNIT_FILE"
  fi
  systemctl --user daemon-reload 2>/dev/null || true
  systemctl --user reset-failed relay-entry-rs.service 2>/dev/null || true
fi

if [ "$PURGE" -eq 1 ]; then
  echo "== Purging entire directory: $ROOT_DIR =="
  cd /
  rm -rf "$ROOT_DIR"
  echo "Done. Zero leftover files."
else
  echo "== Removing binaries and build artifacts =="
  rm -rf "$ROOT_DIR/bin" "$ROOT_DIR/target" "$ROOT_DIR/dist"
  echo "Done. Kept source & relay.env. Run with --purge to delete $ROOT_DIR completely."
fi

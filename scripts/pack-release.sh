#!/usr/bin/env bash
# Pack a portable, no-Docker release archive (~5-15 MB) containing binaries + env template + setup scripts.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
ARCH="$(uname -m)"
OUT_NAME="free-home-line-linux-${ARCH}"
DIST_DIR="$ROOT_DIR/dist/$OUT_NAME"

rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR/bin" "$DIST_DIR/scripts"

if [ ! -x "$ROOT_DIR/bin/relay-entry-rs" ]; then
  echo "Building relay-entry-rs..."
  (cd "$ROOT_DIR" && cargo build --release)
  cp "$ROOT_DIR/target/release/relay-entry-rs" "$ROOT_DIR/bin/relay-entry-rs"
fi

cp "$ROOT_DIR/bin/relay-entry-rs" "$DIST_DIR/bin/"
[ -x "$ROOT_DIR/bin/sing-box" ] && cp "$ROOT_DIR/bin/sing-box" "$DIST_DIR/bin/"
cp "$ROOT_DIR/relay.env.example" "$DIST_DIR/"
cp "$ROOT_DIR/scripts/setup-linux.sh" "$DIST_DIR/scripts/"
cp "$ROOT_DIR/README.md" "$DIST_DIR/"

mkdir -p "$ROOT_DIR/dist"
tar -czf "$ROOT_DIR/dist/${OUT_NAME}.tar.gz" -C "$ROOT_DIR/dist" "$OUT_NAME"
echo "Packed: $ROOT_DIR/dist/${OUT_NAME}.tar.gz"
ls -lh "$ROOT_DIR/dist/${OUT_NAME}.tar.gz"

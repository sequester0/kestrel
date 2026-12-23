#!/usr/bin/env bash
# Capture a PNG screenshot of Kestrel in demo mode (KESTREL_DEMO=1) on Linux
# using an isolated Xvfb virtual display + openbox + scrot.
#
# Usage:
#   ./scripts/visual_verify.sh [output_png_path] [wait_seconds]
#
# Environment overrides:
#   KESTREL_BIN     Path to prebuilt binary (default: target/debug/kestrel)
#   SCREEN_GEOMETRY Xvfb geometry (default: 1366x900x24)
#   SKIP_BUILD      Set to 1 to skip `cargo build -p kestrel` when binary exists

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_PATH="${1:-$ROOT_DIR/target/kestrel_demo.png}"
WAIT_SECS="${2:-8}"
SCREEN_GEOMETRY="${SCREEN_GEOMETRY:-1366x900x24}"
BIN_PATH="${KESTREL_BIN:-$ROOT_DIR/target/debug/kestrel}"

for cmd in xvfb-run openbox scrot; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "Error: required tool '$cmd' is not installed." >&2
    echo "Install with: sudo apt-get install -y xvfb openbox scrot" >&2
    exit 1
  fi
done

if [[ "${SKIP_BUILD:-0}" != "1" || ! -x "$BIN_PATH" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
  (cd "$ROOT_DIR" && cargo build -p kestrel)
fi

mkdir -p "$(dirname "$OUT_PATH")"
LOG_FILE="$(mktemp -t kestrel-visual-XXXXXX.log)"
trap 'rm -f "$LOG_FILE"' EXIT

xvfb-run -a -s "-screen 0 ${SCREEN_GEOMETRY}" bash -c '
  openbox >/dev/null 2>&1 &
  WM_PID=$!
  sleep 0.5

  KESTREL_DEMO=1 "$1" >"$2" 2>&1 &
  APP_PID=$!

  sleep "$3"
  scrot -u -o "$4" || scrot -o "$4"

  kill "$APP_PID" "$WM_PID" 2>/dev/null || true
  wait "$APP_PID" 2>/dev/null || true
' _ "$BIN_PATH" "$LOG_FILE" "$WAIT_SECS" "$OUT_PATH"

if [[ ! -s "$OUT_PATH" ]]; then
  echo "Error: screenshot was not produced at $OUT_PATH" >&2
  cat "$LOG_FILE" >&2
  exit 1
fi

echo "Saved screenshot: $OUT_PATH"

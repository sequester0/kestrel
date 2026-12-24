#!/usr/bin/env bash
# Verifies that no banned TLS crate is reachable from the workspace dependency graph.
#
# Kestrel standardizes on rustls with the ring backend. Linking OpenSSL, native-tls or AWS-LC
# would pull a second TLS implementation (and a system dependency) into the binary, so this guard
# runs in CI and before releases.
#
# The check uses `cargo tree -i`, which prints a reverse dependency tree when the crate is present
# (exit 0) and fails with "package ID specification ... did not match any packages" when it is
# absent. `--target all` covers Windows/macOS-only dependencies too.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

BANNED_CRATES=(
  openssl-sys
  openssl
  native-tls
  aws-lc-sys
  aws-lc-rs
)

failed=0

for crate in "${BANNED_CRATES[@]}"; do
  if output="$(cargo tree --workspace --target all -e normal -i "$crate" 2>&1)"; then
    echo "error: banned TLS crate '$crate' is in the dependency graph:" >&2
    printf '%s\n' "$output" >&2
    failed=1
  elif grep -qiE "did not (match|find)" <<<"$output"; then
    echo "ok: '$crate' is absent"
  else
    echo "error: 'cargo tree -i $crate' failed for an unexpected reason:" >&2
    printf '%s\n' "$output" >&2
    failed=1
  fi
done

if [[ "$failed" -ne 0 ]]; then
  echo "TLS dependency guard failed." >&2
  exit 1
fi

echo "TLS dependency guard passed: no banned TLS crates in the workspace graph."

#!/usr/bin/env bash
#
# Build a password-protected source/binary distribution archive.
#
# The AES-256 password is read from the RELEASE_PASSWORD environment variable
# and is NEVER written to disk, echoed, or committed. Output is intentionally
# placed in dist-locked/ (gitignored) so it can never be staged by accident.
#
# Usage:
#   RELEASE_PASSWORD='correct horse battery staple' ./scripts/package_locked.sh
#
set -euo pipefail

if [[ -z "${RELEASE_PASSWORD:-}" ]]; then
  echo "error: RELEASE_PASSWORD is not set" >&2
  echo "usage: RELEASE_PASSWORD='<strong password>' $0" >&2
  exit 1
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$ROOT/dist-locked"
OUT="$OUT_DIR/aegis-release.tar.gz.enc"

mkdir -p "$OUT_DIR"

# Exclude VCS metadata, build outputs, dependencies, local secrets, and any
# previously produced archives. The plaintext tarball is streamed straight into
# openssl, so it never touches the filesystem.
tar \
  --exclude-vcs \
  --exclude='./target' \
  --exclude='./dist-locked' \
  --exclude='./web/node_modules' \
  --exclude='./web/dist' \
  --exclude='./web/.vite' \
  --exclude='./.env' \
  --exclude='./.env.*' \
  --exclude='*.zip' \
  --exclude='*.7z' \
  --exclude='*.tar.gz.enc' \
  --exclude='*.pem' \
  --exclude='*.key' \
  -czf - -C "$ROOT" . \
  | openssl enc -aes-256-cbc -salt -pbkdf2 -iter 200000 \
      -pass env:RELEASE_PASSWORD -out "$OUT"

if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$OUT" | awk '{print $1}' > "$OUT.sha256"
elif command -v shasum >/dev/null 2>&1; then
  shasum -a 256 "$OUT" | awk '{print $1}' > "$OUT.sha256"
fi

echo "wrote $OUT (AES-256-CBC/PBKDF2)"
[[ -f "$OUT.sha256" ]] && echo "checksum: $OUT.sha256"

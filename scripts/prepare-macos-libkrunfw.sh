#!/usr/bin/env bash
# Fetch and build the prebuilt libkrunfw kernel payload for Linux guests on macOS.
# Does not install anything globally.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/host-env.sh
[[ "$host_os" == macos ]] || { echo 'Apple silicon only' >&2; exit 2; }
out="$PWD/.local/lib"
mkdir -p "$out" .local/downloads
work=$(mktemp -d /tmp/krunfw.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
fw=.local/downloads/libkrunfw-6.1.1-prebuilt-aarch64.tgz
digest=5fcb9f1c9f988644cf75e5e0f631245119b842fb60eee3b2378742a6bc620e8b
if [[ ! -f "$fw" ]]; then
  curl --fail --location --retry 2 \
    https://github.com/libkrun/libkrunfw/releases/download/v6.1.1/libkrunfw-prebuilt-aarch64.tgz \
    -o "$work/download"
  printf '%s  %s\n' "$digest" "$work/download" | verify_sha256
  mv "$work/download" "$fw"
fi
printf '%s  %s\n' "$digest" "$fw" | verify_sha256
tar -xzf "$fw" -C "$work"
make -C "$work/libkrunfw" libkrunfw.6.dylib
install -m 0644 "$work/libkrunfw/libkrunfw.6.dylib" "$out/"

#!/usr/bin/env bash
# Called by scripts/prepare-linux-host.sh on a Linux host and by scripts/build-linux-release.sh
# inside the release build container: builds the patched libkrun, fetches libkrunfw and writes
# .local/linux-host.env pointing at both. Needs Rust 1.99.0 and the tools
# scripts/build-libkrun-closefix.sh lists.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/host-env.sh
[[ "$host_os" == linux ]] || { echo 'Linux only' >&2; exit 2; }
bash scripts/build-libkrun-closefix.sh patched
case "$image_arch" in
  x86_64) fw_asset=libkrunfw-x86_64.tgz; fw_digest=bbe49a97488feeda3fbec9fed5cac2193ee022e352ab2745f709ed64d5d622db; fw_dir=x86_64-linux-gnu ;;
  arm64) fw_asset=libkrunfw-aarch64.tgz; fw_digest=025c0b6459acaa2d737193e075dbab98f33051b3e269168dc689560904439e17; fw_dir=aarch64-linux-gnu ;;
esac
fw_version=6.1.1
fw_archive=".local/downloads/libkrunfw-$fw_version-${fw_asset#libkrunfw-}"
mkdir -p .local/downloads .local/libkrunfw
[[ -f "$fw_archive" ]] || curl --fail --location --retry 2 "https://github.com/libkrun/libkrunfw/releases/download/v$fw_version/$fw_asset" -o "$fw_archive"
printf '%s  %s\n' "$fw_digest" "$fw_archive" | verify_sha256
tar -xzf "$fw_archive" -C .local/libkrunfw
printf 'export KUMOBAD_LIBKRUN=%s\nexport KUMOBAD_LIBKRUNFW=%s\n' \
  "$PWD/.local/libkrun-closefix/patched/libkrun.so.2" \
  "$PWD/.local/libkrunfw/lib/$fw_dir/libkrunfw.so.6" > .local/linux-host.env

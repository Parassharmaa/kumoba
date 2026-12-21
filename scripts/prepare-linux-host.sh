#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/host-env.sh
[[ "$host_os" == linux ]] || { echo 'Linux only' >&2; exit 2; }
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l apt-get install -y -qq --no-install-recommends e2fsprogs patch curl build-essential zstd >/dev/null
# The libkrun init bindings run rustfmt while generating their Rust client.
rustup toolchain install 1.99.0 --profile minimal --component rustfmt >/dev/null
rustup target add --toolchain 1.99.0 "$guest_target" >/dev/null
bash scripts/prepare-libkrun.sh

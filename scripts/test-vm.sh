#!/usr/bin/env bash
set -euo pipefail
if [[ -r /proc/cpuinfo ]]; then
  printf 'host cpu: %s; %s\n' "$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | head -1)" "$(grep -o -w -E 'amx_tile|avx512f' /proc/cpuinfo | sort -u | tr '\n' ' ')"
fi
cd "$(dirname "$0")/.."
source scripts/host-env.sh
# The test executable lives under Cargo's target directory. Prefer the
# same adjacent libraries as the staged worker unless paths were supplied.
if [[ "$host_os" == macos && -z "${KUMOBAD_LIBKRUN:-}" && -z "${KUMOBAD_LIBKRUNFW:-}" && -f .local/lib/libkrun.2.dylib ]]; then
  export KUMOBAD_LIBKRUN="$PWD/.local/lib/libkrun.2.dylib"
  export KUMOBAD_LIBKRUNFW="$PWD/.local/lib/libkrunfw.6.dylib"
fi
image=$(bash scripts/build-test-image.sh | tail -1)
KUMOBA_TEST_WORKER="$PWD/.local/bin/kumoba-worker" KUMOBA_TEST_IMAGE="$image" \
  cargo test --release --locked -p kumoba --test agent_vm -- --ignored --nocapture "$@"

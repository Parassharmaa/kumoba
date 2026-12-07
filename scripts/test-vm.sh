#!/usr/bin/env bash
set -euo pipefail
if [[ -r /proc/cpuinfo ]]; then
  printf 'host cpu: %s; %s\n' "$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | head -1)" "$(grep -o -w -E 'amx_tile|avx512f' /proc/cpuinfo | sort -u | tr '\n' ' ')"
fi
cd "$(dirname "$0")/.."
source scripts/host-env.sh
image=$(bash scripts/build-test-image.sh | tail -1)
KUMOBA_TEST_WORKER="$PWD/.local/bin/kumoba-worker" KUMOBA_TEST_IMAGE="$image" \
  cargo test --release --locked -p kumoba --test agent_vm -- --ignored --nocapture "$@"

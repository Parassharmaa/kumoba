#!/usr/bin/env bash
# Called by .github/workflows/ci.yml on a KVM-capable Linux runner. Builds the default
# image, checks its size, boots it under kumobad and drives the desktop through the TypeScript
# SDK, leaving a screenshot at .local/ci-image/desktop.png.
set -euo pipefail
if [[ -r /proc/cpuinfo ]]; then
  printf 'host cpu: %s; %s\n' "$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | head -1)" "$(grep -o -w -E 'amx_tile|avx512f' /proc/cpuinfo | sort -u | tr '\n' ' ')"
fi
cd "$(dirname "$0")/.."
source scripts/host-env.sh
[[ "$host_os" == linux && -e /dev/kvm ]] || { echo 'needs Linux with /dev/kvm' >&2; exit 2; }
bash scripts/prepare-linux-host.sh
sudo chmod 0666 /dev/kvm
source .local/linux-host.env
image=$(bash scripts/build-image.sh default | tail -1)
bash scripts/check-image-size.sh "$image"
docker image prune -af >/dev/null 2>&1 || true
work=$PWD/.local/ci-image
rm -rf "$work"
mkdir -p "$work"
KUMOBAD_WORK="$work" bash scripts/serve.sh 2> "$work/kumobad.log" &
daemon=$!
trap 'kill $daemon 2>/dev/null; wait $daemon 2>/dev/null' EXIT
for _ in $(seq 100); do [[ -S "$work/kumobad.sock" ]] && break; sleep 0.1; done
[[ -S "$work/kumobad.sock" ]] || { cat "$work/kumobad.log" >&2; exit 1; }
set -a; source "$work/env"; set +a
export KUMOBA_SCREENSHOT="$work/desktop.png"
export KUMOBA_SMOKE_STATE="$work/state"
# Run the exact Bash examples published on the solution pages.
for example in site/examples/{self-hosted,private-agent,browser-qa}.sh; do
  PATH="$PWD/.local/bin:$PATH" bash "$example"
done
bash scripts/desktop-smoke.sh .local/bin/kumoba
cd sdk/typescript
npm ci --no-fund --no-audit
KUMOBA_DESKTOP_LIVE=1 npx vitest run test/desktop.live.test.ts
npm run build
bash ../../scripts/desktop-smoke.sh node dist/cli.js

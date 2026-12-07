#!/usr/bin/env bash
# Called by .github/workflows/release.yml on a KVM runner before anything is published: installs
# the release files with scripts/install.sh exactly as a user would, starts kumobad with no
# configuration and boots both images through the TypeScript SDK with no options. When given a
# third argument, runs scripts/bench.py against the release daemon and writes JSON and Markdown
# benchmark artifacts there.
#   scripts/release-smoke.sh <version> <assets-dir> [bench-dir]
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
version=${1:?usage: release-smoke.sh <version> <assets-dir> [bench-dir]}
assets=$(cd "${2:?usage: release-smoke.sh <version> <assets-dir> [bench-dir]}" && pwd)
bench_dir=${3:-}
if [[ -n "$bench_dir" ]]; then
  mkdir -p "$bench_dir"
  bench_dir=$(cd "$bench_dir" && pwd)
fi
[[ -e /dev/kvm ]] || { echo 'needs /dev/kvm' >&2; exit 2; }
sudo chmod 0666 /dev/kvm
(cd "$assets" && sha256sum kumoba-* > SHA256SUMS)
home=$(mktemp -d /tmp/kh.XXXXXX)
for image in default test; do
  KUMOBA_HOME="$home" KUMOBA_VERSION="$version" KUMOBA_IMAGE="$image" KUMOBA_INSTALL_FROM="$assets" bash scripts/install.sh
done
env -i HOME="$HOME" PATH="/usr/bin:/bin" KUMOBA_HOME="$home" "$home/bin/kumobad" 2> "$home/kumobad.log" &
daemon=$!
trap 'kill $daemon 2>/dev/null; wait $daemon 2>/dev/null; rm -rf "$home"' EXIT
for _ in $(seq 100); do [[ -S "$home/kumobad.sock" ]] && break; sleep 0.1; done
[[ -S "$home/kumobad.sock" ]] || { cat "$home/kumobad.log" >&2; exit 1; }
cat "$home/kumobad.log"
cd sdk/typescript
npm ci --no-fund --no-audit
npm run build
KUMOBA_HOME="$home" node --input-type=module -e '
  import { Kumoba } from "./dist/index.js";
  const kumoba = new Kumoba();
  for (const image of ["default", "test"]) {
    const sandbox = await kumoba.create({ image, user: "kumoba" });
    try {
      const result = await sandbox.run(image === "default" ? "python3 --version && node --version" : "uname -m");
      if (!result.ok) throw new Error(`${image}: ${result.stderr}`);
      console.log(`ok   ${image}: ${result.stdout.trim().replaceAll("\n", ", ")}`);
    } finally {
      await sandbox.delete();
    }
  }
'
cli="$home/bin/kumoba"
[[ "$(KUMOBA_HOME="$home" "$cli" run --image test -- echo from-cli)" == from-cli ]] || { echo 'FAIL cli run' >&2; exit 1; }
echo "ok   cli run"
id=$(KUMOBA_HOME="$home" "$cli" create --image default -q)
KUMOBA_HOME="$home" "$cli" start "$id" -q > /dev/null
view=$(KUMOBA_HOME="$home" "$cli" desktop "$id" --user kumoba --json)
url=$(printf '%s' "$view" | python3 -c 'import json,sys; print(json.load(sys.stdin)["url"])')
page=$(curl -fsS -D - "$url")
grep -qi '^content-type: text/html' <<<"$page" || { echo "FAIL desktop live view is not a page: $view" >&2; exit 1; }
grep -q viewer.js <<<"$page" || { echo "FAIL desktop live view is not the stream viewer: $view" >&2; exit 1; }
script=$(curl -fsS "${url}view.js")
grep -q CODEC <<<"$script" || { echo "FAIL desktop live view has no decoder: $view" >&2; exit 1; }
echo "ok   desktop live view"
view=$(KUMOBA_HOME="$home" "$cli" desktop "$id" --user kumoba --viewer vnc --json)
url=$(printf '%s' "$view" | python3 -c 'import json,sys; print(json.load(sys.stdin)["url"])')
page=$(curl -fsS "$url")
grep -qi novnc <<<"$page" || { echo "FAIL the vnc live view is not noVNC: $view" >&2; exit 1; }
echo "ok   desktop live view (vnc)"
KUMOBA_HOME="$home" "$cli" delete "$id" -q > /dev/null
echo RELEASE_SMOKE_PASS
if [[ -n "$bench_dir" ]]; then
  source "$root/scripts/host-env.sh"
  KUMOBA_HOME="$home" python3 -I "$root/scripts/bench.py" \
    --cli "$cli" \
    --image default \
    --out-json "$bench_dir/kumoba-bench-linux-$image_arch.json" \
    --out-md "$bench_dir/kumoba-bench-linux-$image_arch.md"
fi

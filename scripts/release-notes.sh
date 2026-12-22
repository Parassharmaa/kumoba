#!/usr/bin/env bash
# Called by scripts/publish-release.sh, scripts/ci-release.sh, scripts/prepare-release.sh and
# scripts/release-pr.sh: prints the changelog section for one version, which becomes the body
# of the GitHub release.
#   scripts/release-notes.sh <version>      e.g. scripts/release-notes.sh 0.1.0
set -euo pipefail
cd "$(dirname "$0")/.."
version=${1:?usage: release-notes.sh <version>}
notes=$(awk -v v="$version" '
  $0 ~ "^## \\[" v "\\]" { on = 1; next }
  on && /^## \[/ { exit }
  on && /^\[.*\]: http/ { exit }
  on && !started && /^$/ { next }
  on { started = 1; print }
' CHANGELOG.md | sed -e :a -e '/^\n*$/{$d;N;ba' -e '}')
[[ -n "$notes" ]] || { echo "CHANGELOG.md has no section for $version" >&2; exit 1; }
printf '%s\n' "$notes"
printf '\n## Install\n\n'
printf '```sh\ncurl -fsSL https://kumoba.dev/install.sh | KUMOBA_VERSION=%s bash\nnpm install kumoba@%s\n```\n\n' "$version" "$version"
printf 'The installer puts the `kumobad` daemon, the `kumoba` CLI, `kumoba-worker` and the `default` image into `~/.kumoba`. On macOS, install `zstd` first. The Linux and macOS host archives include the built-in VMM in `kumoba-worker` and the `libkrunfw` guest kernel. Keep the worker and kernel from the same release together.\n\n'
printf 'Use `npx kumoba` for the npm CLI. To build from crates.io, use `cargo install kumobad@%s` for the daemon and worker or `cargo add kumoba@%s` for the Rust library. For VM libraries and build requirements, see [Building from source](https://github.com/Parassharmaa/kumoba/blob/v%s/CONTRIBUTING.md#build-from-source).\n\n' "$version" "$version" "$version"
printf 'The downloads include host archives, the `default` and `test` guest images for each architecture and `SHA256SUMS`. Replace guest images when the guest protocol changes. Before replacing a host runtime, read the [upgrade guide](https://kumoba.dev/guide/upgrade) to protect saved memory.\n'

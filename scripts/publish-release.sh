#!/usr/bin/env bash
# Called by .github/workflows/release.yml last: writes SHA256SUMS next to the tarballs and
# images, and creates the GitHub release with the changelog section followed by the
# generated notes. scripts/install.sh verifies every download against SHA256SUMS.
#   scripts/publish-release.sh <tag> <assets-dir>
set -euo pipefail
cd "$(dirname "$0")/.."
tag=${1:?usage: publish-release.sh <tag> <assets-dir>}
assets=${2:?usage: publish-release.sh <tag> <assets-dir>}
version=${tag#v}
bash scripts/release-notes.sh "$version" > "$assets/notes.md"
(cd "$assets" && sha256sum kumoba-*.tar.zst kumoba-image-*.raw.zst kumoba-view-linux-* > SHA256SUMS)
files=("$assets"/kumoba-*.tar.zst "$assets"/kumoba-image-*.raw.zst "$assets"/kumoba-view-linux-* "$assets/SHA256SUMS")
shopt -s nullglob
files+=("$assets"/kumoba-bench-*.json "$assets"/kumoba-bench-*.md)
shopt -u nullglob
if gh release view "$tag" >/dev/null 2>&1; then
  printf 'release %s exists; uploading assets\n' "$tag"
  gh release upload "$tag" --clobber "${files[@]}"
  exit 0
fi
gh release create "$tag" --verify-tag --title "kumoba $tag" --notes-file "$assets/notes.md" --generate-notes \
  "${files[@]}"

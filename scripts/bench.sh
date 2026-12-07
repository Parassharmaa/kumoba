#!/usr/bin/env bash
# Runs the kumoba VM performance benchmark suite against a running kumobad.
# Use locally during development (after `scripts/serve.sh` or with `kumobad` running)
# or from release CI to produce JSON and Markdown benchmark artifacts.
#   scripts/bench.sh [--image default] [--iterations 5] [--out-json FILE] [--out-md FILE]
set -euo pipefail
cd "$(dirname "$0")/.."
exec python3 -I scripts/bench.py "$@"

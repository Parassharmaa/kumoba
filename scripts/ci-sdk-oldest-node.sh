#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../sdk/typescript"
node --version
npm ci --no-fund --no-audit
npm run typecheck
npm run build
npm test
node dist/cli.js --help > /dev/null

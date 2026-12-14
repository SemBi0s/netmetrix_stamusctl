#!/usr/bin/env bash
# Runs the smoke tests in the pinned official Playwright image against a
# running netmap container (bound to 127.0.0.1, so --network host).
#   BASE_URL=http://127.0.0.1:18080 TOP_IP=10.0.0.1 [REPLAY=name] [SHOTS=/abs/dir] ./run.sh
set -euo pipefail
# Pinned by digest (recorded in LOADTEST.md); the tag is for readers.
IMAGE=mcr.microsoft.com/playwright:v1.65.2-noble@sha256:d25b33f3d4d72b7cdc149823ebe8ced8df5d9cd2ceb543cfc92e1bfac071d2e5
here=$(cd "$(dirname "$0")" && pwd)
# Not under test-results/: Playwright empties that folder when it starts, which
# would delete the bind-mounted screenshot folder under the container.
shots=${SHOTS:-$here/screenshots}
mkdir -p "$shots"
exec docker run --rm --network host --ipc=host \
  --user "$(id -u):$(id -g)" -e HOME=/tmp -e npm_config_cache=/tmp/.npm \
  -e BASE_URL="${BASE_URL:-http://127.0.0.1:18080}" -e TOP_IP="${TOP_IP:-}" \
  -e REPLAY="${REPLAY:-}" -e SHOTS=/shots \
  -v "$here:/e2e" -v "$shots:/shots" -w /e2e \
  "$IMAGE" bash -c 'npm ci --no-audit --no-fund >/dev/null && npx playwright test'

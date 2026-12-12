#!/bin/bash
# Hikmalayer block production loop.
# Calls POST /mine on a fixed interval so the bootnode actually advances.
# Same mechanism as ops/devnet.sh, wrapped for systemd instead of a shell subshell.

set -u

# Overridable so the SAME unit runs on a validator host, not just the
# bootnode. A validator that does not run this sits in the staker set, gets
# selected as leader on schedule, and produces nothing — `POST /mine` signs
# with the local validator key and nothing calls it on a timer by itself.
ENV_FILE="${ENV_FILE:-/home/hikmalayer/hikmalayer-core/.env}"
ADMIN_TOKEN="$(grep '^ADMIN_TOKEN=' "$ENV_FILE" | cut -d= -f2-)"
# How often to ASK the node to produce. This is a poll interval, not a block
# interval: the node produces only when leader rotation has opened a round
# that selects this validator, so polling must be well UNDER the 15s target
# or it becomes the block time itself.
#
# This was 117, which is how mainnet came to run at ~117.6s per block — 7.8x
# the target — with difficulty pinned at the floor because retargeting kept
# trying to speed blocks up and could not. Measured on mainnet: gaps were
# exact multiples of 117.6s, and the one active validator was round-0
# eligible for ~50% of heights, i.e. consensus was never the constraint.
BLOCK_SECONDS=5
# The bootnode publishes 3000; ops/docker-compose.validator.yml publishes 3001.
PORT="${MINER_PORT:-$(grep '^MINER_PORT=' "$ENV_FILE" 2>/dev/null | cut -d= -f2-)}"
PORT="${PORT:-3000}"

if [ -z "$ADMIN_TOKEN" ]; then
  echo "ADMIN_TOKEN not found in $ENV_FILE — refusing to start" >&2
  exit 1
fi

while sleep "$BLOCK_SECONDS"; do
  curl -fsS -X POST "http://127.0.0.1:${PORT}/mine" \
    -H "x-admin-token: ${ADMIN_TOKEN}" >/dev/null 2>&1 || \
    echo "$(date -Is) mine attempt failed" >&2
done

#!/bin/bash
# Pre-flight safety check: before deploying a new binary to any node
# holding real chain state, confirm it can genuinely replay a COPY of
# that state without triggering a "failed replay -> fresh genesis" or
# "reward transaction must pay..." style rejection.
#
# This exists because of two real incidents on 16 September 2026: a
# change to ChainState's fields invalidated the genesis state root for
# every already-running chain, and a stricter validation rule rejected
# blocks that were valid under the code that originally produced them.
# Both were only discovered by deploying directly to the live bootnode.
#
# It passes only when the new binary is SERVING the replayed chain. The first
# version killed the node after 8 seconds and passed if no failure had been
# printed yet; replaying mainnet takes longer than that, so it passed chains
# that could not replay at all.
set -euo pipefail

REAL_STATE="${REAL_STATE:-/home/hikmalayer/hikmalayer-core/data/state.json}"
NEW_BINARY="${NEW_BINARY:-./target/release/hikmalayer}"
PORT="${PREFLIGHT_PORT:-3999}"
TIMEOUT="${PREFLIGHT_TIMEOUT:-600}"

[ -s "$REAL_STATE" ] || { echo "No state.json at $REAL_STATE — nothing to test against." >&2; exit 1; }
[ -x "$NEW_BINARY" ] || { echo "Build the new binary first (cargo build --release)." >&2; exit 1; }

TEST_DIR="$(mktemp -d)"
trap 'kill "${PID:-}" 2>/dev/null || true; rm -rf "$TEST_DIR"' EXIT
cp "$REAL_STATE" "$TEST_DIR/state.json"

echo "Replaying a copy of the real chain with the new binary (up to ${TIMEOUT}s)..."
# No keys, no peers: this node must not sign or gossip anything.
env -u VALIDATOR_PRIVATE_KEY -u NODE_PRIVATE_KEY -u TREASURY_PRIVATE_KEY -u BOOTNODES \
  P2P_SYNC_DISABLED=1 HIKMALAYER_STATE_PATH="$TEST_DIR/state.json" PORT="$PORT" \
  "$NEW_BINARY" > "$TEST_DIR/output.log" 2>&1 &
PID=$!

for _ in $(seq "$TIMEOUT"); do
  STATS="$(curl -sf "http://127.0.0.1:$PORT/blockchain/stats" || true)"
  [ -n "$STATS" ] && break
  kill -0 "$PID" 2>/dev/null || break
  sleep 1
done

# A rejected or unreadable state file falls back to a fresh genesis: 1 block.
BLOCKS="$(grep -o '"total_blocks":[0-9]*' <<<"${STATS:-}" | cut -d: -f2 || true)"
if [ "${BLOCKS:-0}" -gt 1 ]; then
  echo "✅ Pre-flight passed — the new binary is serving $BLOCKS replayed blocks."
else
  echo "❌ PRE-FLIGHT FAILED — do not deploy: the new binary did not replay this chain." >&2
  grep -i "replay\|fresh genesis\|panick\|❌" "$TEST_DIR/output.log" >&2 || tail -5 "$TEST_DIR/output.log" >&2
  exit 1
fi

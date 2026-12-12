#!/usr/bin/env bash
#
# Assert that a quantum-ready network refuses to run in a weaker posture than
# it advertises.
#
#   cargo build --release && ops/posture_check.sh
#
# These refusals live in `main.rs` and in genesis resolution, and each one is a
# case where NOT starting is better than starting: a network that rejects every
# classical transaction while its own blocks are sealed with ECDSA alone, or
# whose gossip any quantum adversary can impersonate, is not the network its
# configuration claims. "It exits non-zero" is only checkable by starting the
# binary, which is why this is a script and not a unit test.
set -uo pipefail

ROOT="${HIKMA_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
WALLET="$ROOT/target/release/hikma-wallet"
NODE="$ROOT/target/release/hikmalayer"
PORT="${PORT:-8599}"

for binary in "$WALLET" "$NODE"; do
    [ -x "$binary" ] || { echo "missing $binary — run: cargo build --release"; exit 1; }
done

SEED="$("$WALLET" keygen | awk '/^master_seed:/ {print $2}')"
eval "$("$WALLET" identity "$SEED" | awk '
  /^hybrid_address:/        {print "HQ_ADDR=" $2}
  /^hybrid_public_key:/     {print "HQ_PUB="  $2}
  /^hybrid_vrf_public_key:/ {print "HQ_VRF="  $2}
  /^pq_public_key:/         {print "HQ_PQ="   $2}
  /^address:/               {print "HM_ADDR=" $2}')"
[ -n "${HQ_ADDR:-}" ] && [ -n "${HQ_PQ:-}" ] && [ -n "${HM_ADDR:-}" ] \
    || { echo "could not derive keys from the wallet"; exit 1; }

QNET=(GENESIS_REQUIRE_HYBRID=1 GENESIS_CHAIN_ID=posture-check)
failures=0

# Start the node in a throwaway directory so it cannot touch real state, and
# report whether it refused with the message a reader is meant to act on.
#
# Exit 124 is `timeout` killing a node that was still serving, which is a
# FAILURE here, not a refusal — the first version of this script treated it as
# a pass and matched a needle that also appeared in the startup banner, so it
# reported a configuration as refused while the node was happily running. Both
# halves are checked: a non-zero exit that is not the timeout, AND the specific
# message. Nothing here may match text the banner prints on a healthy start.
expect_refusal() {
    local name="$1" needle="$2"; shift 2
    local dir out rc
    dir="$(mktemp -d)"
    out="$(cd "$dir" && env "$@" PORT="$PORT" timeout 30 "$NODE" 2>&1)"
    rc=$?
    rm -rf "$dir"
    if [ "$rc" -eq 0 ]; then
        echo "FAIL [$name]: the node exited 0; it must refuse"
        failures=$((failures + 1))
    elif [ "$rc" -eq 124 ]; then
        echo "FAIL [$name]: the node started and kept serving until the timeout"
        failures=$((failures + 1))
    elif ! printf '%s' "$out" | grep -qF "$needle"; then
        echo "FAIL [$name]: exited $rc, but without the expected message"
        printf '%s\n' "$out" | tail -5
        failures=$((failures + 1))
    else
        echo "ok   [$name]: refused with exit $rc"
    fi
}

# A classical P2P identity authenticates every envelope this node gossips with
# secp256k1 alone — impersonation, not theft, but not something to accept.
expect_refusal "classical node identity" "the node identity is classical" \
    "${QNET[@]}" \
    GENESIS_TREASURY_ADDRESS="$HQ_ADDR" \
    GENESIS_VALIDATOR_PUBLIC_KEY="$HQ_PUB" \
    GENESIS_VALIDATOR_VRF_PUBLIC_KEY="$HQ_VRF" \
    GENESIS_VALIDATOR_PQ_PUBLIC_KEY="$HQ_PQ" \
    NODE_PRIVATE_KEY="$(printf '33%.0s' $(seq 32))"

# A classical genesis treasury would be the one account producing every block.
expect_refusal "classical genesis treasury" "is a classical (hkm" \
    "${QNET[@]}" \
    GENESIS_TREASURY_ADDRESS="$HM_ADDR" \
    GENESIS_VALIDATOR_PUBLIC_KEY="$HQ_PUB" \
    GENESIS_VALIDATOR_VRF_PUBLIC_KEY="$HQ_VRF"

# The Ecosystem/Protocol treasury takes half of every block reward for the life
# of the chain and can never migrate, because nothing can sign for a
# protocol-owned address. A classical one is the genesis-validator gap reopened
# at the second-largest holder.
expect_refusal "classical protocol treasury" "GENESIS_PROTOCOL_TREASURY" \
    "${QNET[@]}" \
    GENESIS_TREASURY_ADDRESS="$HQ_ADDR" \
    GENESIS_VALIDATOR_PUBLIC_KEY="$HQ_PUB" \
    GENESIS_VALIDATOR_VRF_PUBLIC_KEY="$HQ_VRF" \
    GENESIS_VALIDATOR_PQ_PUBLIC_KEY="$HQ_PQ" \
    GENESIS_PROTOCOL_TREASURY="$HM_ADDR"

# A hybrid genesis validator with no registered ML-DSA key is correctly NOT
# seated — but that leaves a chain with no validator, which can never produce a
# block and can never be repaired by staking, because a stake transaction needs
# a producer to include it. This is the case the first run of this script
# reported as refused while the node was in fact running.
expect_refusal "hybrid genesis validator without an ML-DSA key" "has no validator" \
    "${QNET[@]}" \
    GENESIS_TREASURY_ADDRESS="$HQ_ADDR" \
    GENESIS_VALIDATOR_PUBLIC_KEY="$HQ_PUB" \
    GENESIS_VALIDATOR_VRF_PUBLIC_KEY="$HQ_VRF"

if [ "$failures" -ne 0 ]; then
    echo "$failures posture refusal(s) did not happen"
    exit 1
fi
echo "all posture refusals hold"

# Validator Lifecycle

**Status:** Current. Describes behaviour as implemented.

---

## 1. Choose an account type first

This decision is made **before** staking and cannot be changed afterwards: the
address *is* the key material, so switching means unbonding and staking again.

| | Classical (`hkm…`) | Quantum-ready (`hkq…`) |
|---|---|---|
| Block signature | ECDSA | ECDSA **+ ML-DSA-65** |
| Unbonding | ECDSA | Both, against the keys registered on chain |
| Per-block signature overhead | 64 bytes | 3,373 bytes |
| Remote signer / HSM | Widely supported | **Most cannot produce ML-DSA-65 today** |
| Survives a quantum break of secp256k1 | No | Yes |

A validator's key is the longest-lived key on the chain: it sits in the staker
set, in public, for as long as its stake does. There is no "spend once and
rotate" for it, which is the argument for hybrid. The argument against is the
signer constraint in the last row — until HSMs support ML-DSA, a hybrid
validator's key is a software key. Weigh both.

**On a network launched with `GENESIS_REQUIRE_HYBRID=1` the choice is already
made: only `hkq…` is possible.** A `Stake` is a transaction and the state
machine refuses a classical sender, a block from a producer with no registered
ML-DSA key is refused as slashable, and the node refuses to start with a
classical P2P identity. Check which kind of network you are joining before
generating keys — `GET /version` names the `chain_id`, and a classical stake on
such a network is simply rejected.

## 2. Onboarding

```bash
# 1. Generate secrets offline. Prints a classical private key and a SEPARATE
#    hybrid master seed, each with its own account. Keep whichever you use —
#    and never use one value as both (see docs/key_management.md).
hikma-wallet keygen

# 2. Fund the address you intend to validate with (needs the minimum stake plus fees)

# 3. Bond. The VRF public key is part of what is signed, binding the
#    leader-election identity to the stake.
#    With HIKMALAYER_HYBRID=1 the secret is read as a master seed, and the VRF
#    key signed into the message is the derived one — the only key this
#    validator can actually produce proofs for.
HIKMALAYER_HYBRID=1 \   # omit for a classical validator
  hikma-wallet sign-stake <address> <amount> <nonce> <secret>

# 4. Submit to a node
curl -X POST "$NODE/staking/deposit" -H 'content-type: application/json' -d @stake.json
```

Bonding registers, in the on-chain staker set: the stake, the secp256k1 public
key, the sr25519 VRF public key, and — for a `hkq…` validator — the ML-DSA-65
public key. That last key is taken from a transaction whose signature has
already been bound to the sender's address, so it is the key the address commits
to, not merely one the sender claimed.

**Constraints:** the resulting stake must meet the minimum (10,000 HKM). When a
genesis allowlist is configured, only listed addresses may *join* — existing
validators may always top up.

## 3. Active validation

The node needs the validator's key to produce blocks, and one peer address to
find the network:

```bash
VALIDATOR_PRIVATE_KEY=<hex> \
VALIDATOR_HYBRID=1 \        # for a hkq… validator: read the secret as a master seed
BOOTNODES=http://bootnode:3000 \
P2P_PUBLIC_URL=http://this-node:3000 \
  ./hikmalayer
```

**Syncing is automatic.** A new validator pulls the entire history from
genesis on its own, validating every block, and then follows the tip. There is
no state file to copy and no checkpoint to import by hand; a node that falls
behind recovers the same way. See [`node_sync.md`](node_sync.md).

The node's **P2P identity** defaults to the validator's own keys, so a hybrid
validator gets a quantum-ready node identity with no extra configuration: its
gossip envelopes carry both signatures. Set `NODE_HYBRID=1` only when
overriding it with a separate `NODE_PRIVATE_KEY` (which is then read as a
master seed). On a quantum-ready network a classical node identity makes the
node exit 1 rather than start.

It then: waits to be selected, proves the VRF for its slot, mines the block to
the consensus difficulty, and signs — with both schemes automatically if its
registered ML-DSA key is set. Nothing else is required; there is no separate
miner infrastructure.

**Liveness:** missing a slot costs one timeout (30s), after which the next
round's leader may produce. Being offline delays the chain; it does not stall
it, and it is not slashable.

## 4. Slashing

Slashable: provable misbehaviour — equivocation (two blocks for one slot), a bad
signature, invalid Proof-of-Work, a tampered payload or state root, or producing
outside the open rounds.

Not slashable: being offline, being slow, or structural problems like a stale
tip.

Equivocation proofs are permissionless — anyone may submit one — and burn the
offender's stake on chain. Double-slashing for one offence is prevented.

## 5. Exit

```bash
HIKMALAYER_HYBRID=1 \   # required for a hkq validator
  hikma-wallet sign-withdraw <address> <amount> <nonce> <private_key>
```

- Verified against the keys **registered on chain**, not against keys supplied
  with the transaction. For a hybrid validator that means both signatures; a
  classical signature alone is refused, which is the point — otherwise a broken
  secp256k1 would take the whole stake even though it could not touch the
  balance.
- A withdrawal must either **exit fully** or leave at least the minimum bonded.
  No half-exits below the floor.
- Withdrawn stake stays **locked and slashable** for the unbonding period, and
  the slashing window equals it, so misbehaving stake cannot exit ahead of its
  punishment.
- Exit completes only when nothing remains bonded or unbonding.

## 6. Key rotation

There is none in place: the address *is* the key. Rotating means unbonding the
old validator and staking a new one — a governance-visible action by design,
because a key that could be swapped silently would be a key an attacker could
swap silently.

## 7. Upgrading a classical validator to quantum-ready

Same shape as rotation, because it *is* a rotation — a `hkm…` and a `hkq…`
account are different accounts:

1. **Exit** the classical validator (§5) and wait out the unbonding period.
2. **Move the balance** with `hikma-wallet migrate <amount> <nonce>
   <classical_private_key>`, which generates an independent master seed and
   emits the signed transfer. It refuses to reuse the classical private key as
   the seed — that single mistake would make the new account derivable from the
   old account's already-published public key.
3. **Re-stake** under the new `hkq…` address (§2). A stake entry belongs to the
   account that made it and is **not** carried across; there is deliberately no
   mechanism by which a classical signature can claim a hybrid account's stake,
   because that mechanism would be the downgrade attack offered as a feature.

The window is worth naming: between steps 1 and 3 the funds sit in a classical
account protected by secp256k1 alone, and the validator is not earning. Nothing
on-chain forces this upgrade on a network that does not require the posture.

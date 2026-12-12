# Consensus Flow — Hybrid PoS → PoW

**Status:** Current. Describes the flow as implemented.

Neither stake alone nor hashpower alone produces a block. Stake decides *who*
may produce; work is what producing one **costs**. The two are not equal
partners, and §4 states the asymmetry rather than leaving it to be found: the
work is a bounded production cost and a tie-breaker, not what makes a block
final and not a defence against an adversary that already holds the right to
produce.

---

## 1. The flow

```
   parent block
        │
        ├─► randomness beacon ──► slot input for height N, round R
        │                              │
        │                              ▼
        │                    stake-weighted VRF selection
        │                    over the ON-CHAIN validator set
        │                    at the PARENT state
        │                              │
        │                              ▼
        │                     the selected leader:
        │                       1. builds the block
        │                       2. proves the VRF for this slot
        │                       3. mines it to the current difficulty  ◄── PoW
        │                       4. signs the block hash (ECDSA)
        │                       5. …and with ML-DSA-65 if it is a hkq account
        │                              │
        ▼                              ▼
   every node re-checks:  selection · VRF proof · PoW · signature(s)
                          · timestamp bounds · state root by RE-EXECUTION
```

## 2. Step by step

**1 — Validators register.** `Stake` bonds HKM and registers the validator's
secp256k1 key, its sr25519 VRF key, and — for a `hkq…` validator — its
ML-DSA-65 key, all in the on-chain staker set. A minimum stake applies. When a
genesis allowlist is configured, only listed addresses may join.

On a network launched with `GENESIS_REQUIRE_HYBRID=1` the whole validator set
is necessarily `hkq…`: a `Stake` is a transaction, and the state machine
refuses a classical sender. The genesis validator is the one account seated
directly rather than by transaction, so it is checked at genesis instead — a
classical genesis treasury is refused, and so is a genesis that would seat **no**
validator, because that chain could never produce a block and could never be
repaired by staking later (there would be no leader to include the stake).

**2 — Leader selection.** The slot input comes from the randomness beacon at the
parent state, salted with the height so one parent hash can never be reused to
claim a different slot. Selection is stake-weighted over the validator set **as
of the parent state**, not as of the producer's local view.

**3 — Liveness rotation.** Round 0's leader is the primary. Each elapsed slot
timeout (30s) opens the next round's leader as a fallback, so an offline
validator delays the chain by at most one timeout rather than stalling it. A
block must come from the **smallest open round** that selects its producer, and
its VRF must verify against exactly that round's slot input.

**4 — Proof of Work (a bounded seal).** The selected leader mines the block
itself, to a difficulty derived deterministically by the retargeting schedule
and clamped to 1–5. There is no external miner and none is needed; hashrate
without stake produces nothing.

The work is **small by design and that is the honest description**: the hardest
block the protocol can ask for costs an expected 16⁵ ≈ 1.05 million SHA-256
attempts, **measured at ~0.9 seconds of one CPU core** in the release profile.
So it buys three things — a non-zero production cost that rate-limits a leader
flooding its slot with candidates, a deterministic tie-breaker in fork choice
(§3), and a seal any node checks in one hash. It is **not** finality (that is
§3's validator-progress rule), and it is **not** a deterrent to an adversary
that already holds the production right: a second of CPU deters nobody.
Everything that actually stops a hostile block is in §6, and none of it is the
work. Raising the clamp would not change that — a cost high enough to deter a
staked adversary is one honest validators pay every block, and the 15-second
target would not survive it.

**5 — Signing.** The leader signs the block hash with its registered key. A
`hkq…` validator signs with **both** schemes; the block carries
`validator_pq_signature`, and the key registered on chain — not anything in the
block — decides whether one is required.

**6 — Validation.** Every node independently checks:

- the producer is selected for the smallest open round at the parent state;
- the VRF proof verifies against that round's slot input and the registered
  VRF key;
- the Proof-of-Work meets the consensus-derived difficulty;
- the block signer's key **equals** the key registered on chain;
- the classical signature verifies, and the post-quantum one too whenever the
  validator's registered ML-DSA key is set (and is **absent** when it is not);
- on a network that requires the quantum-ready posture, the producer **has** a
  registered ML-DSA key at all — a block from a producer without one is refused
  as slashable, which is what stops a chain rejecting every classical
  transaction while sealing its own blocks with ECDSA alone;
- timestamps are bounded in both directions — never before the parent, and
  within the clock-skew bound — which closes retarget manipulation;
- the Merkle root matches the payload, and the **state root matches
  re-execution**.

Failures are classified: provable misbehaviour (wrong slot, bad signature, bad
PoW, tampered payload or state) is **slashable**; structural problems (missing
fields, stale tip) are not.

## 3. Fork choice

**Validator-progress first.** Finalized blocks are irreversible. A fork must
carry *more validator-sealed blocks* to displace the local chain; cumulative
Proof-of-Work only breaks exact ties. Fork tips future-dated beyond the
clock-skew bound are rejected outright.

An adopted chain is **re-executed under local network parameters** and its state
rebuilt from genesis. A candidate's claims about its own genesis are never
trusted — that is what stops a peer presenting a chain from a different network
with a plausible-looking history.

## 4. Slashing and unbonding

Equivocation proofs are permissionless: anyone can submit one, and it burns the
offender's stake on chain. Double-slashing is prevented. Withdrawn stake stays
locked and slashable for the unbonding period, and the slashing window equals
it — so misbehaving stake can never exit ahead of its punishment.

## 5. Joining the network

A node given one peer address reconstructs the whole chain by itself:

1. It announces itself to its peers, so their gossip reaches it.
2. It polls each peer's head — a small summary, not a chain download — and
   discards any peer whose chain id, root hash or base height differ from its
   own, since those are different networks.
3. If a peer is ahead, it downloads blocks in bounded batches and appends them
   through **the same full validation** a gossiped block gets.
4. If the peer's history diverges rather than merely extending ours, the fast
   path stops and fork choice (§3) decides.

That last point is the boundary worth remembering: **sync can only make a node
longer; only fork choice can make it different.** Full detail, configuration
and verification steps are in [`node_sync.md`](node_sync.md).

## 6. Transport

Inter-node propagation uses a versioned protocol envelope
(`POST /p2p/protocol`, `hikmalayer-p2p/1`) with typed payloads (`Ping`,
`PeerAnnounce`, `Block`, `BlockBatch`). Every envelope is signed by the sender's
node key and bound to its derived `node_id`; `P2P_REQUIRE_IDENTITY=true` rejects
unsigned envelopes. A bounded message-id cache provides replay protection, and
peer reputation scoring auto-bans repeat offenders.

The node identity can itself be quantum-ready, and **must** be on a network
that requires the posture — the identity public key rides on every envelope,
so it is published continuously, which made it the last Shor-exposed key in the
system once accounts and block signing went hybrid. A `hkq…` node stamps both a
secp256k1 and an ML-DSA-65 signature over the same envelope digest; a `hkm…`
node must carry **neither** extra field. As everywhere else, the **address**
decides which scheme is required, never the fields the envelope happens to
carry — otherwise stripping two fields would downgrade a quantum-ready node.
Set with `NODE_HYBRID=1`, or inherited automatically from a hybrid validator
key. A node identity authorizes no value: blocks and transactions arriving over
gossip are re-verified on their own merits, so forging one buys impersonation —
a selective view, peers banned in your name, an eclipse — not theft.

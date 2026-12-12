# Hikmalayer — Quantum Readiness

**Status:** implemented and enforced. Hybrid accounts are available on every
network, opt-in per account, and a network can require them at genesis.

---

## 1. The problem, stated honestly

Hikmalayer's original cryptography is:

| Where | Primitive | Quantum status |
|---|---|---|
| Account signatures | secp256k1 ECDSA | **Broken by Shor's algorithm** |
| Block signatures | secp256k1 ECDSA | **Broken by Shor's algorithm** |
| Leader election | sr25519 VRF (Ristretto255) | **Broken by Shor's algorithm** |
| Hashing, addresses, Merkle, PoW | SHA-256 | Sound — Grover halves it, 128-bit is still out of reach |
| Node transport | AES-256-GCM | Sound — 128-bit post-Grover |

So the hashing is fine and the signatures are not. That is the ordinary
position for every chain built on elliptic curves.

**Hikmalayer's exposure is worse than Bitcoin's, and it is worth being blunt
about why.** Bitcoin's P2PKH addresses publish only a hash of the public key;
the key itself appears when a coin is first spent, so an unspent, never-spent
output is not exposed. Hikmalayer publishes the public key with *every*
transaction, because verification takes it from the request. And a validator's
key sits in `StakeInfo` in the open for as long as its stake does — there is no
"spend once and rotate" for it. The longest-lived, most valuable key on the
chain is also the most exposed one.

"Harvest now, decrypt later" applies directly: an adversary can archive the
chain today and derive private keys the day the hardware exists.

---

## 2. What was built

A **hybrid** scheme: classical *and* post-quantum, both required.

```
hkm…   classical    address = SHA256(secp_pub)[..20]
                    authorized by:  ECDSA

hkq…   quantum-ready  address = SHA256(domain ‖ secp_pub ‖ mldsa_pub)[..20]
                    authorized by:  ECDSA  AND  ML-DSA-65
```

An attacker must break **both** schemes to forge one transaction. The account
stays safe as long as **either** holds.

### That claim depends entirely on the two keys being independent

It is worth being blunt about this, because Hikmalayer got it wrong once and
the mistake is invisible unless you look for it.

"Break both schemes" is a statement about the **keys**, not about the
signature checks. If the ML-DSA key can be computed from the secp256k1 key,
then an adversary who breaks secp256k1 holds both keys, produces both
signatures, and the address — which commits to both public keys — matches,
because they are the victim's own keys. Every check passes. The post-quantum
half protects nothing against the only adversary it was added for.

The first implementation used an account's 32-byte secret directly as its
secp256k1 private key and derived the ML-DSA seed from the same secret by
hashing it with a domain separator. The separator prevented the two keys
being identical bytes. It did not, and could not, prevent one being
*derivable* from the other — and since every transaction publishes the
secp256k1 public key, Shor's algorithm handed the adversary the input to the
post-quantum derivation. See finding 14 in
[`security_assessment.md`](./security_assessment.md).

So the keys are now derived independently. A hybrid account's backup is a
**master seed** that is not any scheme's private key:

```
master seed ─┬── HKDF-SHA256 info="hikmalayer-hybrid-v2/secp256k1"   ──> secp256k1 key
             ├── HKDF-SHA256 info="hikmalayer-hybrid-v2/ml-dsa-65"   ──> ML-DSA seed ξ
             └── HKDF-SHA256 info="hikmalayer-hybrid-v2/sr25519-vrf" ──> VRF key
                 salt = "hikmalayer-hybrid-kdf-v2"
```

HKDF-Expand (RFC 5869) is a PRF: each output is independent of the others, and
recovering one tells an adversary nothing about the seed. Working backwards
means inverting HMAC-SHA256 — Grover halves the search, which against a
256-bit preimage is not a threat.

Two consequences follow, and both are enforced rather than advised:

* **The secp256k1 key is still breakable.** Nothing here protects it; it is
  still ECDSA. The claim is only that breaking it does not reach the other
  half. That is what hybrid needs and all it needs.
* **A single 32-byte value must never be both a classical private key and a
  master seed.** A classical account publishes that value's public key, so
  recovering it would hand over the master seed and the whole problem returns.
  `hikma-wallet keygen` therefore emits two independent secrets, and a wallet
  vault records which kind it holds — a vault with an imported private key has
  no quantum-ready account at all. See finding 15.

### Why hybrid rather than a replacement

That is not hedging for its own sake. Nobody can honestly say when a
cryptographically relevant quantum computer arrives — and equally, ML-DSA is
young enough that a classical break of it would not be shocking. Requiring both
means neither surprise is fatal. It is also why replacing secp256k1 outright
would have been the *worse* choice.

### The parameter set

**ML-DSA-65** (FIPS 204, NIST security category 3), via the pure-Rust
`fips204` crate on the node and `@noble/post-quantum` in JavaScript.

ML-DSA-44 is category 2 — a thinner margin than a chain holding value for
decades should accept. ML-DSA-87 is category 5 and costs another ~1.3 KB per
signature to defend against an adversary nobody can presently describe. 65 is
the balance, and it is what most deploying systems have chosen.

### The address commits to both keys

This is the part that is easy to get wrong, and getting it wrong makes the
whole exercise decorative.

If a hybrid address were derived from the classical key alone, an attacker who
broke secp256k1 could present the victim's classical key alongside an ML-DSA
key **of their own** — and the "hybrid" account would fall to a single break.
Hashing both keys into the address means substituting either one names a
different account. `tests/security.rs::substituting_a_post_quantum_key_does_not_reach_the_victims_account`
is that attack, executed, and refused.

### Determinism

Both key generation and signing are deterministic:

* **Keys** from a 32-byte seed ξ — FIPS 204's own keygen input (Algorithm 1) —
  derived from the account's existing private key with a domain separator. One
  backup still covers both schemes; there is no second secret to lose.
* **Signatures** from a seed derived from (key, message) rather than fresh
  randomness. This is the hedged variant with `rnd` pinned: standards-
  conforming, reproducible across implementations, and it means a broken RNG on
  a user's machine cannot leak a key through a signature.

Determinism is also what makes the Rust node and the browser wallet
interoperable. `sdk/test/hybrid.test.mjs` asserts byte-identical output against
the `hikma-wallet` CLI for both key derivation and signatures.

---

## 3. What is protected

| Surface | Classical account | Hybrid account |
|---|---|---|
| Transfers, tokens, vesting, DEX | ECDSA | ECDSA **+ ML-DSA-65** |
| Staking (bonding) | ECDSA | ECDSA **+ ML-DSA-65**, and the ML-DSA key is registered on chain |
| Unbonding stake | ECDSA vs. the on-chain key | **Both**, vs. the on-chain keys |
| Block production | ECDSA over the block hash | **Both** over the block hash |
| P2P node identity | ECDSA over the envelope digest | **Both** over the envelope digest |
| Protocol-owned treasuries | ECDSA (and cannot migrate) | **Required `hkq…`** at genesis |

The validator paths matter as much as the account paths. A hybrid account whose
*balance* needed two signatures but whose *stake* needed one would hand an
attacker with a broken secp256k1 the entire bonded amount —
`a_broken_secp256k1_alone_cannot_unbond_a_hybrid_validators_stake` pins that
shut. Likewise a hybrid validator's blocks carry a second signature, checked
against the ML-DSA key registered with the stake, because a validator's key is
the longest-lived key on the chain.

In every case **the address decides**, never the transaction. Reading the
scheme off the request would let an attacker downgrade a hybrid account by
simply omitting the post-quantum half.

On a network launched with `GENESIS_REQUIRE_HYBRID=1` every row above is
`hkq…` and there is no classical path left: the genesis treasury and the
Ecosystem/Protocol treasury must both be hybrid, every validator must hold a
registered ML-DSA key or its blocks are refused as slashable, every sender is
rejected if classical, and the node refuses to start with a classical P2P
identity or with a genesis that would seat no validator.

The protocol treasury matters for a reason specific to it: a user can migrate,
but **nothing can sign for a protocol-owned address**, so it can never migrate.
A classical one would hold the second-largest balance on the chain
permanently, behind ECDSA alone (finding 26).

Verified end to end on such a network: blocks carry a 64-byte ECDSA signature
and a **3,309-byte ML-DSA-65** signature from a `hkq…` validator, gossip
envelopes carry both, every account and both treasuries are `hkq…`, a transfer
with both signatures is accepted, and a correctly signed classical one is
refused.

---

## 3a. "Completely quantum resistant" — what that would take

Worth stating directly, because it is the question that gets asked and the
honest answer has two parts.

**What is fully covered today.** Every path where a key authorizes anything:
transfers, HTS tokens, the AMM, vesting, credentials, staking, unbonding,
block production, and the P2P node identity — plus both protocol treasuries at
genesis. On a `GENESIS_REQUIRE_HYBRID=1` network nothing classical can
transact, produce, or even start a node. An adversary holding every secp256k1
and sr25519 private key the chain has ever published cannot move a balance,
take a stake, forge a block, or impersonate a node.

**What is not, and cannot be made so by configuration.**

1. **Leader election is classical, and there is no standardised replacement.**
   See §4. The adversary gains slot *prediction*, not seizure.
2. **Addresses are 160-bit.** Grover reduces a second-preimage search to ~2⁸⁰
   *sequential* queries — not practical, but thinner than the 2¹²⁸ the
   signatures target.

**And an existing chain cannot be upgraded into one.** Both
`require_hybrid_signatures` and the address width are fixed at genesis:
the first is baked into the genesis state root, the second is the address
format itself. A fully quantum-resistant Hikmalayer is therefore a **new
network with a new genesis**, not a migration of an existing one. Holders move
across by transferring to addresses on the new chain, which is a governance and
communications exercise rather than a protocol feature. This is precisely why
widening addresses to 256 bits belongs *before* a genesis and is listed as a
pre-launch decision in [`mainnet_readiness.md`](mainnet_readiness.md).

So the defensible claim is: **every authorization path is post-quantum, leader
election is not, and addresses carry a 2⁸⁰ margin.** Not "completely quantum
resistant" — that sentence cannot be said truthfully about this or any
production chain today, and finding 14 is what saying it carelessly costs.

---

## 4. What is *not* protected, and why

Stated plainly rather than buried:

* **The VRF (sr25519) is still classical.** Leader election uses it, and a
  quantum adversary that recovers a validator's VRF key could predict — not
  forge — that validator's slots in advance, which is useful for timing a
  denial-of-service against it. It cannot mint, spend, or produce a block,
  because on a quantum-ready network the block must also carry a valid
  ML-DSA-65 signature from the registered producer: the blast radius is
  prediction, not forgery. There is **no standardised post-quantum VRF
  today**, and the obvious substitute does not work — hashing an ML-DSA
  signature is not a VRF, because ML-DSA admits many valid signatures per
  message, so a producer could grind its own output until it liked the result.
  The real options are a hash-based VRF construction once one is standardised,
  or replacing VRF election with a committee scheme. This is the one place
  where the current answer is "classical, deliberately, and documented."
* **The randomness beacon can be biased by withholding.** A leader sees the
  beacon value its block would produce before publishing, and may decline to
  publish — forfeiting the reward — when it dislikes that value. The bias is
  one bit of choice per slot that leader controls, and a coalition with a
  fraction *f* of stake gets about *f* such choices per *n* slots. It tilts the
  distribution; it does not choose leaders. This is unrelated to quantum
  attacks and is the standard Praos/RANDAO bound.
* **Addresses are 160-bit.** Grover's algorithm takes a second-preimage search
  on a 20-byte address from 2¹⁶⁰ to about 2⁸⁰ *sequential* queries. Grover does
  not parallelise usefully, so 2⁸⁰ sequential steps is not a practical attack —
  but it is a 2⁸⁰ margin underneath signature schemes targeting 2¹²⁸.
  **The recommendation is 256-bit addresses.** It is not done here because it
  rewrites every address in the system, which is cheap before launch and
  expensive after, and so belongs to a deliberate decision rather than a quiet
  patch.
* **Classical accounts stay classical.** `hkm…` accounts behave exactly as
  before. Hybrid is opt-in per account, because forcing a 40× signature-size
  increase on every user from day one is not a defensible default.
* **Migration is a transfer, not an upgrade.** A classical and a hybrid
  account are *different accounts with separate balances*. Moving to hybrid
  means sending funds from one to the other — `hikma-wallet migrate` builds and
  signs exactly that, and the chain needs no migration machinery because it
  checks an address against the keys a transaction carries, so a `hkq…` address
  is just an address. There is no in-place conversion, and deliberately no
  mechanism by which a classical signature can claim a hybrid account's funds —
  that mechanism would be the downgrade attack, offered as a feature. Note the
  window: until the migrating transfer is final the balance is still protected
  by secp256k1 alone, and a validator must re-stake under the new address,
  because a stake entry belongs to the account that made it.
* **Nothing here helps if the key is stolen conventionally.** Malware on the
  device, a phished seed, an unlocked wallet — hybrid changes none of that.

---

## 5. The cost

| | Classical | Hybrid |
|---|---|---|
| Public key | 65 bytes | 65 + 1,952 = 2,017 bytes |
| Signature | 64 bytes | 64 + 3,309 = 3,373 bytes |
| Per transaction, on the wire | ~130 bytes | ~5.4 KB (~40×) |
| Signing time (browser) | < 1 ms | ~11 ms |
| Key derivation | < 1 ms | ~3 ms |

This is the real, unavoidable price of post-quantum signatures today. It is why
hybrid is opt-in per account rather than mandatory, and why a network that
wants it universally must decide so at genesis with its eyes open.

---

## 6. Using it

### CLI

```bash
# One secret, two identities — the hybrid one is derived, not separate.
hikma-wallet keygen
hikma-wallet identity <private_key_hex>

# Sign for the hkq account: both signatures are emitted.
HIKMALAYER_HYBRID=1 hikma-wallet sign-transfer <hkq_from> <to> <amount> <nonce> <key>

# A hybrid validator signs blocks under both schemes too.
HIKMALAYER_HYBRID=1 hikma-wallet sign-block <block_hash> <key>

# Move a legacy hkm… balance into a new hkq… account. The transfer is signed
# by the OLD key; the master seed is generated independently and printed once.
hikma-wallet migrate <amount> <nonce> <classical_private_key> [<master_seed>]
```

### SDK

```js
import { HikmalayerClient, HybridSigner } from "@hikmalayer/sdk";

const client = HikmalayerClient.withMasterSeed(process.env.HIKMALAYER_SEED, {
  url: "http://127.0.0.1:3000",
});

// Identical API. Every write now carries pq_public_key and pq_signature.
await client.transfer({ to: "hkq…", amount: parseUnits("1.5") });
```

### Browser wallet and extension

Both derive the hybrid identity on unlock and expose a **Classical /
Quantum-ready** switch. Selecting quantum-ready changes which account the UI —
and any connected site — is operating as; connected sites are notified as they
would be for any account change.

### Running a network that requires it

```bash
GENESIS_REQUIRE_HYBRID=1 \
GENESIS_TREASURY_ADDRESS=hkq… \
GENESIS_PROTOCOL_TREASURY=hkq… \
GENESIS_VALIDATOR_PUBLIC_KEY=… \
GENESIS_VALIDATOR_VRF_PUBLIC_KEY=… \
GENESIS_VALIDATOR_PQ_PUBLIC_KEY=… \
VALIDATOR_PRIVATE_KEY=<master_seed> VALIDATOR_HYBRID=1 \
NODE_HYBRID=1 \
./hikmalayer
```

The flag is baked into the genesis state root, so it is a property of the
network rather than a local setting nodes could quietly differ on. On such a
network the node **refuses to start** rather than run in a weaker posture than
it advertises: a classical genesis treasury, a genesis validator missing its
ML-DSA key, and a classical P2P node identity each exit 1 with the remedy.
Every sender must be a `hkq…` account, and a block from a producer with no
registered post-quantum key is refused as slashable by every node.

---

## 7. Verification

```bash
cargo test                             # 180 unit tests
cargo test --release --test security   # 43 adversarial tests
cd sdk && npm test                     # 60 offline, incl. Rust↔JS parity
cd dashboard && npm test               # 26 wallet-crypto tests
cd python-sdk && pytest -q             # 173 (needs cryptography>=46 for ML-DSA)
ops/posture_check.sh                   # a quantum-ready network refuses weaker
                                       # participants (needs --release)
ops/devnet.sh &                        # live chain
cd sdk && HIKMALAYER_ADMIN_TOKEN=devadmin npm run test:integration
```

The tests that specifically establish the quantum claims:

| Test | What it proves |
|---|---|
| `a_broken_secp256k1_alone_cannot_spend_a_hybrid_account` | A genuine ECDSA signature — everything a broken secp256k1 gives an attacker — does not move a hybrid account |
| `substituting_a_post_quantum_key_does_not_reach_the_victims_account` | Pairing the victim's classical key with the attacker's ML-DSA key names a different account |
| `a_broken_ml_dsa_alone_cannot_spend_a_hybrid_account` | The converse: the account survives an ML-DSA break too |
| `a_broken_secp256k1_alone_cannot_unbond_a_hybrid_validators_stake` | Stake is protected as well as balance |
| `a_block_from_a_hybrid_validator_without_the_post_quantum_signature_is_rejected` | Block production cannot be downgraded |
| `a_classical_transaction_carrying_post_quantum_fields_is_refused` | One authorized transaction has exactly one valid encoding |
| `the_two_signatures_must_cover_the_same_message` | Signing different messages under the two schemes authorizes neither |
| `a_hybrid_signature_does_not_replay_across_networks` | Network scoping covers the post-quantum half |
| `sdk/test/hybrid.test.mjs` parity cases | The browser and the node produce identical bytes |

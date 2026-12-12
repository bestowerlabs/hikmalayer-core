# Audit Readiness Pack

What an external reviewer needs, and where it is. **No independent audit has
been performed** — everything in this repository was found by the people who
wrote it. This pack exists to make an external review cheap to start, not to
substitute for one.

## Start here

| Document | What it covers |
|---|---|
| [`security_assessment.md`](security_assessment.md) | 27 findings, each with a regression test that fails on the pre-fix code (23 was closed by deleting the subsystem; 25 is open until deployed). Read this first — it is the honest record of what went wrong, and finding 25 is that the fixes never reached the running chain |
| [`threat_model.md`](threat_model.md) | Adversaries, assets, mitigations, and what is explicitly out of scope — including the quantum adversary |
| [`quantum_readiness.md`](quantum_readiness.md) | The dual-hybrid signature scheme in full, including what it does **not** cover |
| [`Whitepaper.md`](Whitepaper.md) §7 | Cryptographic architecture as implemented |
| [`consensus_flow.md`](consensus_flow.md) | Block lifecycle |
| [`key_management.md`](key_management.md) | Every key, where it lives, rotation and loss |
| [`validator_lifecycle.md`](validator_lifecycle.md) | Join, produce, misbehave, exit |
| [`wallet_security.md`](wallet_security.md) | Browser wallet and extension security model |
| [`bridge_design.md`](bridge_design.md) | Why there is no bridge |
| [`mainnet_readiness.md`](mainnet_readiness.md) | What is built, what remains, what blocks launch |
| [`openapi.yaml`](openapi.yaml) | OpenAPI 3.1, lints clean |

## Highest-value review targets

Ranked by what a bug there would cost:

1. **`src/blockchain/state.rs`** — the state machine. Every balance, supply and
   AMM computation. Finding 1 (a supply-minting integer overflow) lived here.
2. **`src/consensus/hybrid.rs` and `src/consensus/pq.rs`** — the dual-hybrid
   scheme. In particular: the address must commit to both keys, and the
   *address* must decide which scheme authorizes it.
3. **`src/blockchain/transaction.rs::verify_sender_signature`** — the single
   authorization choke point.
4. **`src/blockchain/chain.rs::validate_block_at`** — selection, VRF, PoW, both
   signatures, state root.
5. **`src/consensus/pos.rs::canonical_public_key`** — encoding canonicality;
   finding 10 was a malleability bug closed here.
6. **`src/consensus/kdf.rs`** — the HKDF key separation that the whole hybrid
   claim rests on. Finding 14 (the most serious issue in the project's history)
   was the absence of this: the ML-DSA key was computable from the published
   secp256k1 key, so the second signature bought nothing against the threat it
   was built for. Review that each label is distinct, that the master seed is
   never usable as a key, and that no code path reintroduces a shared secret.
7. **`src/blockchain/genesis.rs`** — single-construction genesis resolution and
   the launch-posture refusals. Findings 20, 21 and 24 lived here or were fixed
   here. A genesis is unrecoverable once published, so a bug here is permanent.
8. **`src/p2p/protocol.rs::verify_identity`** — envelope identity, dispatching
   on the address scheme. The property to attack is downgrade: stripping the
   post-quantum fields from a `hkq…` envelope, or adding them to a `hkm…` one.

## Reproducing everything

```bash
cargo test                             # 180 unit tests
cargo test --release                   # and in the profile validators run
cargo test --release --test security   # 43 adversarial tests
cargo clippy --all-targets -- -D warnings

cd sdk && npm test                     # 60 offline, incl. Rust↔JS byte parity
cd dashboard && npm test               # 26 wallet-crypto tests
cd python-sdk && pytest -q             # 173 — needs cryptography>=46, or the
                                       # ML-DSA half silently skips (CI asserts it)

ops/posture_check.sh                   # quantum-posture startup refusals
ops/devnet.sh &                        # a live chain
node examples/token-launch/launch.mjs  # 16-check end-to-end application
cd sdk && HIKMALAYER_ADMIN_TOKEN=devadmin npm run test:integration   # 21 live
```

`tests/security.rs` is the right entry point for an adversarial reviewer: each
test plays an attacker with a specific goal — mint supply, spend someone else's
funds, replay a signature, drain a pool, downgrade a hybrid account — and
asserts the chain refuses. The quantum tests assume the attacker **already
holds the victim's secp256k1 private key**.

## Known gaps a reviewer should not have to discover

- No independent audit; no formal verification.
- **The sr25519 VRF is classical, and this is not currently fixable.** No
  standardised post-quantum VRF exists, and hashing an ML-DSA signature is not
  one — ML-DSA admits many valid signatures per message, so the output is
  grindable. Blast radius bounded to slot prediction, since a block also needs
  the registered producer's ML-DSA signature (`quantum_readiness.md` §4).
- **Addresses are 160-bit**, giving Grover ~2⁸⁰ *sequential* queries for a
  second preimage. 256-bit is recommended before genesis; it is a decision, not
  an oversight.
- **The randomness beacon can be biased by withholding** — one bit of choice
  per slot a leader controls, the standard Praos/RANDAO bound.
- **Most HSMs cannot produce ML-DSA-65 signatures**, so a hybrid validator's
  key is a software key on the node. An ecosystem limitation, not a design
  choice.
- There is **no automatic deployment**. An image *is* published to `ghcr.io` on
  every push to the default branch, but nothing consumes it — every compose
  file builds from source with `build: .`, so that image is orphaned.
  `GET /version` exists so that what is running can be checked rather than
  assumed; see `deployment_guide.md` §3b.
- The browser extension has not been published or externally reviewed.
- Admin endpoints are token-gated, not signature-gated.
- Per-IP rate limiting is not implemented; deploy behind a proxy that provides it.
- Permissioned launch posture via `GENESIS_VALIDATOR_ALLOWLIST`.
- No seed phrase / HD derivation — each account key needs its own backup.

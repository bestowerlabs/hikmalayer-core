# Mainnet Readiness

This document tracks what the current codebase already enforces and what still
stands between this chain and a responsible **public mainnet** launch. It is
kept deliberately honest: a mainnet holds real value, so every open item below
is a launch blocker until closed.

## Deployment status — read this first

**A mainnet is live.** `chain_id: hikmalayer-mainnet`, served at
`node.hikmalayer.com` behind `dashboard.hikmalayer.com`, past 63,000 blocks and
producing. An earlier revision of this document said nothing was live; that was
wrong, and it was wrong in the most misleading direction, so it is corrected
here rather than quietly edited.

**The live chain does not run this repository's `main`, and until the merge
below is deployed it does not run the security work either.** Mainnet runs the
`feat/tokenomics-founder-ecosystem-split` lineage, which diverged at `38333fd`
and was never merged. Three state fields prove it — `protocol_treasury`,
`founder_mined`, `ecosystem_mined` — none of which existed in `main`, and
`GET /version` answers 404 because build provenance landed only on `main`.

What that means concretely, measured against the live node:

| | live mainnet |
|---|---|
| Finding 14 — ML-DSA key computable from the secp256k1 key | **present** (`hikmalayer-pq-key-v1`, no `kdf.rs`) |
| Findings 15–18, 20–24 | absent |
| Finding 23 — session-auth subsystem | **still routed** (`/auth/*` answers, ECDSA-only) |
| Quantum posture | `require_hybrid_signatures: false` |
| Quantum-ready accounts on chain | **zero** |

So finding 14 — the Critical flaw the project owner reported — is live but
**latent**: nothing on that chain uses the hybrid scheme, because there are no
`hkq…` accounts and the posture is off.

**The flaw lives in the wallet that creates the account, not in the chain.**
Keys are derived client-side; the node only checks that an address matches the
keys a transaction carries. So the exposure is the **live dashboard**, which
offers "Quantum-ready" accounts and still ships the old derivation. Rebuilding
it (`ops/deploy.sh dashboard`) closes that, with no node restart. The current
CLI and SDKs are already safe: an account made with them was funded and spent
from against the exact node build mainnet runs (`ebcff2c`). Until the dashboard
is rebuilt, do not create a quantum-ready account with it.

**The existing mainnet cannot be made quantum-resistant.** Two of its
properties are fixed at genesis and cannot be changed on a running chain:
`require_hybrid_signatures` is baked into the genesis state root, and addresses
are 160-bit. A fully quantum-resistant Hikmalayer therefore requires a **new
network with a new genesis** — the merged code can launch one, and this is
verified end to end (see *Verified quantum-ready launch* below). Migrating the
existing chain's holders would be a transfer to addresses on the new network,
which is a governance and communications exercise, not a code change.

### Verified quantum-ready launch

On the merged tree, a network launched with `GENESIS_REQUIRE_HYBRID=1`, a
`hkq…` founder treasury, a `hkq…` protocol treasury, `VALIDATOR_HYBRID=1` and
`NODE_HYBRID=1` was observed to:

- seal every block with **both** a 64-byte ECDSA and a **3,309-byte ML-DSA-65**
  signature, from a `hkq…` validator;
- sign every gossip envelope under both schemes (`Quantum-ready node identity`);
- split each block reward between two `hkq…` treasuries, leaving **every**
  account on the chain `hkq…` or an internal pool;
- accept a transfer carrying both signatures, and **refuse** a correctly signed
  classical one;
- refuse to start at all for a classical founder treasury, a classical protocol
  treasury, a classical node identity, or a genesis that would seat no
  validator — each asserted by `ops/posture_check.sh` in CI.

### Deployment mechanics

There is **no automatic deployment**. `.github/workflows/docker-image.yml`
publishes an image to `ghcr.io` on every push to the default branch, but
nothing consumes it: every compose file builds from source with `build: .`, so
that image is orphaned. Deploying is a deliberate, manual act documented in
[`deployment_guide.md`](deployment_guide.md) §3b, and `GET /version` is what
settles afterwards whether the intended commit is actually serving traffic.

### One producer and ~2-minute blocks are deliberate

Only the bootnode triggers `POST /mine`, every 117 seconds, so that each
treasury's 7.5B mining ceiling fills in ~15 years
([`ops/systemd/README.md`](../ops/systemd/README.md)). An earlier revision of
this document called both properties faults, and the repository briefly carried
a 5-second interval and instructions to run the miner on validators. That was
wrong and is reverted: deployed, it would have compressed the emission
schedule to between roughly eight months and a few years, irreversibly. It was
never deployed.

What does follow from the design, and is worth deciding on:

- The bootnode is a single point of failure for liveness. Staked validators
  hold stake but produce nothing while nothing calls `/mine` on them.
- Emission pace rests on one shell variable on one host; consensus does not
  enforce it. Letting validators produce safely needs a consensus-level
  minimum block interval first, which is a coordinated upgrade.

## ✅ Implemented and tested



| Area | Status |
|---|---|
| Replicated state machine | Balances, validator set, nonces, and slashing are a deterministic function of the blocks; every block commits a **state root** re-verified by every node |
| On-chain validator set | Stake / withdraw are signed on-chain transactions; the validator set is derived from state, not node-local bookkeeping |
| Native identity | `hkm…` addresses (SHA-256 over secp256k1 pubkey) and a native signing domain — no external-chain conventions |
| Hybrid consensus | PoS stake-weighted selection from the on-chain set; the selected leader seals the block with **bounded** PoW. The work is a production cost and a tie-breaker, measured at ~0.9 s of one CPU core at the maximum difficulty — **not** finality (that is the validator-progress fork-choice rule) and no deterrent to an adversary that already holds the production right. Stated this way in `Whitepaper.md` §3.1.1 |
| Unbiasable leader election | sr25519 VRF beacon (schnorrkel): every block carries a verifiable, ungrindable randomness contribution seeding the next slot (residual bias: withhold-and-forfeit only, the standard Praos/RANDAO bound) |
| Credential registry | Proof-of-Credential: issue/revoke as consensus objects, hash-only on-chain, state-root-bound proofs |
| Token hygiene | Rotating admin/P2P tokens (HM-06) with constant-time comparison (HM-07) |
| Block integrity | Deterministic genesis, Merkle root and state root both committed into the mined hash, full-chain replay |
| Validator authentication | Block signature must match the validator's on-chain registered key |
| Transaction security | All transfers / stakes / withdrawals carry native signatures, verified at ingress and re-verified + re-executed at consensus |
| Replay protection | Per-account on-chain nonces; bounded message-ID cache (P2P) |
| Fork choice | Cumulative-work comparison, full re-execution under local params, finalized-history protection |
| Sync | Peers serve `/p2p/chain`; nodes auto-sync on tip mismatch and rebuild state from genesis |
| Slashing | Permissionless equivocation proofs burn the offender's stake on-chain; double-slash prevented |
| Authorization | Deny-by-default admin and P2P tokens |
| Resource bounds | Difficulty clamped 1–5; input length limits |
| Rewards & fees | **Calibrated emission**, consensus-verified per height: 6-decimal HKM, a **30B HKM** hard cap: **15B allocated at genesis** (2:1 — 10B founder treasury, 5B Ecosystem/Protocol treasury) and **15B mined**, split 1,850 HKM per block to each treasury under independent **7.5B ceilings**. **Validators earn transaction fees only**, not a share of the block reward. Because the ceilings bind after ~4,054,054 blocks (~15 years at mainnet's 117s interval), the halving schedule (9.5M blocks) and the 50 HKM tail emission **never engage** — emission stops entirely at 30B. Plus a **dynamic base fee** (EIP-1559-style, floor 0.001 HKM, cap 100 HKM) paid to the block validator; the base fee lives in the state root and is recomputed identically by every node |
| Native token standard (HTS) | Consensus-level fungible tokens (the ecosystem/DEX asset primitive): `TokenCreate` (fixed supply minted to issuer, deterministic `hkt…` id, ≤18 decimals), `TokenTransfer`, `TokenBurn`; registry + per-token balances in the state root; fees paid in HKM. Live-verified create→transfer→burn with HKM supply provably untouched |
| Hikmalayer Wallet | In-browser wallet: key generated client-side, persisted **only** as AES-256-GCM ciphertext under PBKDF2-SHA256 (310k iterations); export requires the password again. The key is never transmitted to the node. Signing reproduces the chain's native domain exactly — **byte-for-byte identical signatures to the Rust `hikma-wallet`**, proven across transfer/swap/token domains including a UTF-8 case that exercises byte-length digests. Live-verified: a browser-generated key performed an HKM transfer, token issuance, add-liquidity and a swap that the node accepted, while a mismatched key and a wrong-key signature were both rejected |
| Wallet XSS hardening | Strict **CSP** (`script-src 'self'`, `connect-src` pinned to the node) — verified in a real browser to block injected inline/remote scripts and exfiltration while legitimate node calls still work. Unlocked key held encrypted under a **non-extractable** session key, decrypted only for the instant of signing (**signing runs on raw bytes — no key string is ever created**) and zeroized after; auto-lock on idle/tab close. **No silent signing**: every signature requires approval of the exact canonical message (verified end-to-end — rejection created nothing on-chain, approval did). Attacker-controlled token names/symbols are stripped of invisible/bidi characters and flagged when imitating HKM. Residual risk (script in the page can still *request* a signature; compromised devices) is documented, with cold keys directed to the offline CLI — see `docs/wallet_security.md` |
| DEX front-end | React dashboard panels for swap (live on-chain quotes, slippage→`min_out`, price impact), liquidity (reserves, spot price, LP position), and assets (registry, issuance, transfers). All state-changing actions use the offline-signing flow — the UI displays the exact `hikma-wallet` command and canonical message, and never touches a private key. Verified end-to-end against a live node using the shipped helper module; browser origins configurable via `CORS_ALLOWED_ORIGINS` |
| Native AMM DEX | Constant-product HKM↔token pools (`AddLiquidity`/`RemoveLiquidity`/`Swap`) with LP shares, a 0.3% fee accruing to LPs, `MINIMUM_LIQUIDITY` lock against the first-depositor attack, u128 checked math, and per-op slippage bounds; reserves custodied in a pool account so HKM/token supply stays conserved. Read-only `/dex/quote` matches on-chain execution exactly. Live-verified add→swap→remove |
| Vesting (lockups) | **On-chain cliff + linear vesting**: `Vest` transactions lock funds in a consensus-managed pool that releases block-by-block after the cliff; schedules are inspectable at `GET /vesting/{address}` — team/investor lockups are protocol guarantees, live-verified end-to-end |
| Validator floor | **10,000 HKM minimum stake** to join (or remain in, on withdrawal) the validator set — no trivial-stake spam validators |
| Sovereign finality | Fork choice is **validator-progress-first**: finalized blocks are irreversible, a fork must carry MORE validator-sealed blocks to displace the local chain, cumulative PoW only breaks exact ties, and fork tips future-dated beyond the clock-skew bound are rejected outright. Hashrate without stake produces nothing and reorgs nothing |
| Launch posture (permissioned hybrid) | Optional `GENESIS_VALIDATOR_ALLOWLIST` baked into the genesis state root: only listed addresses can register validator stakes at launch (existing validators top up freely); opened later via a scheduled upgrade. Documented honestly as permissioned-at-launch. PoW is self-mined by the selected leader with consensus-derived, clamped difficulty (1–5 hex zeros) and the 30s leader-rotation timeout — the chain never waits on external miners, and no separate miner infrastructure exists or is needed |
| Unbonding | Withdrawn stake stays locked and slashable for UNBONDING_BLOCKS before release; exit only completes when nothing remains bonded or unbonding |
| Slashing window | Equivocation proofs accepted only within SLASHING_WINDOW_BLOCKS (= unbonding period), so misbehaving stake can never exit before punishment |
| Difficulty retargeting | Deterministic per-chain schedule (every 10 blocks toward 15s target); block difficulty is consensus-validated, not operator-set |
| Liveness (leader rotation) | Slot-timeout fallback: the VRF-selected primary leader has 30s to produce; each timeout opens the next round's leader, so an offline validator delays the chain by at most one timeout — live-verified by killing a validator mid-network. Block timestamps are consensus-constrained in both directions (never before the parent, bounded future skew), closing retarget manipulation |
| Credential rotation (R-05) | Optional HMAC-signed self-expiring admin/P2P tokens minted offline (`mint_token`); stateless, scope-bound, constant-time, fail-closed verification alongside static token rotation |
| Atomic persistence (HM-05) | `save_state` writes to a temp file and renames — a crash mid-write can never corrupt the node's state file |
| Node responsiveness | PoW mining runs on the blocking thread pool with a tip-moved recheck; hot reads use an O(1) integrity probe |
| DoS bounds | Mempool cap (1,000 txs), per-block tx cap (100), 1 MiB request-body limit |
| P2P node identity | Every gossip envelope is signed by the sender's node key; `node_id` = derived address; `P2P_REQUIRE_IDENTITY=true` rejects unsigned envelopes (per-node keypair handshake atop the bearer token). The identity can be **quantum-ready** (`NODE_HYBRID=1`, or inherited automatically from a hybrid validator key) and **must** be on a `GENESIS_REQUIRE_HYBRID=1` network, where a classical identity makes the node exit 1. Verification dispatches on the address scheme, so a `hkq…` envelope cannot be downgraded by stripping its post-quantum fields and a `hkm…` one cannot carry them. The identity authorizes no value — gossiped blocks and transactions are re-verified on their own merits, so forging one buys impersonation, not theft |
| Peer reputation | Per-node scoring: useful blocks/txs raise reputation, invalid/malformed messages lower it, and repeat offenders are auto-banned; optional `P2P_ALLOWLIST` restricts participation to named validator node ids; `GET /p2p/peers/scores` |
| Snapshots & checkpoints | `GET /snapshot` exports the tip state + authenticating commitments (backup/inspection); `GET /checkpoint` returns a pinnable finalized (height, block_hash, state_root) triple for weak-subjectivity anchoring; trust-minimizing genesis replay remains the default |
| Checkpoint fast-sync / pruning | `GET /checkpoint/bundle` (p2p) serves a self-verifying bundle (retarget-boundary anchor + state + forward blocks); `HIKMALAYER_CHECKPOINT=<bundle.json>` boots a fresh node from the anchor without full genesis replay and reconstructs a byte-identical state root, randomness beacon, and difficulty; anchor pinned to a retarget boundary, state-root-bound, forward blocks re-validated; a persisted local chain always takes precedence |
| Observability | Metrics include blocks mined/received/rejected, reorgs, gossip, txs, slashes, peers banned, invalid-from-peers; structured startup logging of identity/enforcement |
| **Quantum-ready accounts (dual-hybrid signatures)** | Opt-in `hkq…` accounts authorized by **two** signatures over the same message: secp256k1 ECDSA **and** ML-DSA-65 (FIPS 204, NIST category 3). The address commits to **both** public keys, so neither can be substituted. Enforced on transfers, HTS tokens, the AMM, vesting, credentials, **staking**, **unbonding** (against the key registered on chain) and **block production**. The address decides which scheme applies, never the transaction, so a hybrid account cannot be downgraded by omitting the post-quantum half; a classical transaction carrying post-quantum fields is rejected too, so one authorization has exactly one encoding. `GENESIS_REQUIRE_HYBRID=1` makes a whole network quantum-ready-only, committed to by the genesis state root; a hybrid genesis validator without its ML-DSA key is refused seating rather than seated weakly — and the node then refuses to **start**, because a genesis that seats no validator is a chain that can never produce a block and can never be repaired by staking later. All three refusals (classical treasury, seatless genesis, classical node identity) are asserted by `ops/posture_check.sh` in CI. An existing `hkm…` holder upgrades with `hikma-wallet migrate`, an ordinary transfer to a new `hkq…` address — the chain needs no migration machinery, because it checks an address against the keys a transaction carries. Keys and signatures are deterministic, so the Rust node and the browser wallet produce **byte-identical** output — asserted by test against the CLI, and verified in a real browser. Cost stated honestly: ~5.4 KB per transaction vs ~130 bytes, ~11 ms to sign vs <1 ms |
| Encoding canonicality | One authorized transaction has exactly one valid on-wire form: public keys are accepted only in the canonical uncompressed lower-case encoding (ML-DSA keys, lower-case hex), closing the transaction malleability that let a relay re-encode a transaction in flight and produce a different, equally valid id |
| Tooling | `hikma-wallet` offline keygen/signing (classical and hybrid, incl. hybrid block signing) and `migrate` for upgrading a legacy balance; `@hikmalayer/sdk` with `LocalSigner` / `HybridSigner` / `ExtensionSigner`; OpenAPI 3.1 spec; one-command devnet; `ops/posture_check.sh` for the launch-posture refusals |
| Build provenance | `GET /version` reports the compiled-in commit, whether the tree was clean, the build time and the chain id — so "is the fix actually running?" is answerable against a live server instead of inferred from CI |
| No session auth | There is deliberately no login/session subsystem. Account authority is per-transaction and scheme-aware; operator endpoints use bearer tokens. An earlier ECDSA-only session flow — which `hkq…` accounts could not use, and which a recovered classical key could have used to mint a session — was removed (finding 23) |
| Tests | **180** unit tests + **43** adversarial tests (`tests/security.rs`), in debug and release; **60** SDK offline tests including Rust↔JS byte-parity against the real signer; **21** live integration tests against a running chain; **27** wallet-crypto tests; **173** Python SDK tests; a 16-check end-to-end demo application; and an in-browser verification that wallet signatures match the node's byte for byte |

## 🚧 Remaining before mainnet

The engineering surface is built and tested. What remains is **external
process, economic policy, and three cryptographic decisions** — not missing
protocol code. Every item here is a launch blocker until closed or explicitly
accepted.

### Hard gates

1. **External security audit + adversarial testnet.** Independent audit of
   consensus and cryptography — post-quantum expertise in scope — plus a public
   incentivized testnet with adversarial validators, before any mainnet
   genesis. This *cannot* be self-performed: every finding in
   [`security_assessment.md`](security_assessment.md) was found by the people
   who wrote the code, and finding 14 (the most serious in the project's
   history) was found by the project owner reading the derivation, not by the
   27 findings' worth of tests that were green at the time. Step-by-step:
   [`external_audit_guide.md`](external_audit_guide.md).

2. **Genesis distribution policy, and two emission consequences to decide on.**
   The parameter set is implemented and consensus-verified: 6-decimal HKM, a **30B HKM** hard cap: **15B allocated at genesis** (2:1 — 10B founder treasury, 5B Ecosystem/Protocol treasury) and **15B mined**, split 1,850 HKM per block to each treasury under independent **7.5B ceilings**. **Validators earn transaction fees only**, not a share of the block reward. Because the ceilings bind after ~4,054,054 blocks (~15 years at mainnet's 117s interval), the halving schedule (9.5M blocks) and the 50 HKM tail emission **never engage** — emission stops entirely at 30B.

   What remains is *who receives what* from the genesis allocation, published
   as on-chain vesting schedules at launch — a business decision, not code.

   Two consequences of merging the halving schedule with the treasury
   ceilings deserve an explicit decision rather than silence:

   - **There is no perpetual security budget.** The tail emission was
     introduced so validators would never be left on fees alone; the ceilings
     cut emission to zero after ~15 years, so that is exactly where they
     end up. On a chain with no transaction volume, that is zero income.
   - **Validators receive none of the block reward even before then.** The
     whole 3,700 HKM goes to the two treasuries. If independent validators are wanted, some
     share of emission or a fee floor has to reach them.

3. **Production key management.** `VALIDATOR_PRIVATE_KEY` from the environment
   is fine for testnets; production validators should use an HSM, OS keyring or
   remote signer ([`key_management.md`](key_management.md)). The node already
   never handles a foreign key.

   **The hybrid constraint is real and unresolved:** a `hkq…` validator's
   ML-DSA key is derived from the same master seed, so there is still one thing
   to protect — but a remote signer or HSM must be able to produce ML-DSA-65
   signatures, and most cannot today. Until that changes, a hybrid validator's
   key is a software key on the node. This is a limitation of deploying
   post-quantum signatures in 2026, not a design choice, and it should factor
   into whether a given validator runs classical or hybrid.

### Three cryptographic decisions to take deliberately, before genesis

These are open **by design**, documented with their bounds rather than left to
be discovered. None is a defect; each is a decision whose cost rises sharply
after launch.

4. **Post-quantum leader election — not fixable today.** The sr25519 VRF
   remains classical. A quantum adversary that recovered a validator's VRF key
   could **predict** its future slots — enough to time a denial-of-service, not
   enough to forge a block, because on a quantum-ready network the block must
   also carry a valid ML-DSA-65 signature from the registered producer. The
   blast radius is bounded to prediction.

   There is **no standardised post-quantum VRF**, and the obvious substitute is
   not one: hashing an ML-DSA signature is grindable, because ML-DSA admits
   many valid signatures per message, so a producer could retry until it liked
   its own output. The honest options are a hash-based VRF construction once
   one is standardised, or replacing VRF election with a committee scheme.
   Hikmalayer waits and documents it rather than claiming coverage it lacks.

5. **Address width — 256-bit recommended, currently 160-bit.** `hkm…`/`hkq…`
   are 20-byte digests. Grover takes a second-preimage search from 2¹⁶⁰ to
   about 2⁸⁰ *sequential* queries; Grover does not parallelise usefully, so
   that is not a practical attack, but it is a 2⁸⁰ margin underneath signature
   schemes targeting 2¹²⁸. **The recommendation is to widen to 256-bit before
   genesis.** It rewrites every address in the system — cheap now, expensive
   after mainnet — which is precisely why it belongs on this list as a decision
   rather than a patch.

6. **Randomness beacon bias — accept or fix.** A selected leader sees the
   beacon value its block would produce before publishing, and may decline,
   taking the slot timeout and forfeiting the reward. The bias is **one bit of
   choice per slot that leader controls**; a coalition with a fraction *f* of
   stake gets roughly *f* such choices per *n* slots, which tilts the
   distribution of future leaders slightly in its favour without letting it
   choose a leader. This is the standard Praos/RANDAO bound and applies to
   every VRF-based chain. Removing it needs multi-party randomness
   (commit–reveal across the validator set) or a verifiable delay function —
   neither is a small change, and neither is implemented. Accepting it is a
   defensible launch position; it should be an explicit choice.

### Operational, not blocking

7. **Checkpoint anchors.** ✅ *Code complete.* `GET /checkpoint/bundle` serves a
   self-verifying, retarget-boundary-anchored bundle and `HIKMALAYER_CHECKPOINT`
   boots a fresh node from it without full genesis replay, reconstructing a
   byte-identical state root, randomness beacon and difficulty. Full
   trust-minimizing replay remains the default; fast-sync is an explicit opt-in
   weak-subjectivity assumption. What remains is publishing and pinning
   community-agreed anchors.

8. **Deployment pipeline.** None exists; deploying is a deliberate, manual act
   documented in [`deployment_guide.md`](deployment_guide.md) §3b. The image
   published to `ghcr.io` is orphaned (see the deployment-status note at the
   top). If a pipeline is ever added, "green CI" must not be allowed to stand
   in for "this commit is serving traffic" — `GET /version` is what settles
   that, and it should be asserted after every rollout rather than inferred.

9. **Not implemented, deploy around it:** per-IP rate limiting. Put the node
   behind a reverse proxy or WAF that provides it.

### Decided against

10. **Cross-chain bridge.** ⛔ *Not pursued — decision taken.* Hikmalayer will
    not custody external assets. Bridges are the most-attacked component in
    crypto (Ronin $600M, Wormhole $320M, Nomad $190M), and declining one
    removes that entire attack surface, a dedicated audit budget, 24/7 signer
    operations and custody-related legal exposure. No wrapped assets exist; the
    DEX trades HKM and Hikmalayer-issued tokens only, and no material may
    advertise external assets as tradeable on Hikmalayer. Reasoning retained in
    [`bridge_design.md`](bridge_design.md).

11. **Pre-launch third-party audit of the extension.** Not scheduled. The
    extension is the component users trust with their keys and has not been
    published or externally reviewed; that is recorded as a residual risk
    rather than a closed item.

## Suggested order of work

`take decisions 4–6` → `genesis distribution policy` → `deploy adversarial
testnet` → `external audit + fixes` → `mainnet genesis`.

Decisions 4–6 come **first** deliberately. Widening addresses (5) rewrites
every address in the system, so it must land before any testnet that people
treat as semi-permanent, and certainly before an audit — auditing a format you
intend to change wastes the engagement. Scaling (checkpoint fast-sync) and the
ecosystem (native tokens, AMM DEX, front-end) are built. A bridge, if ever
pursued, follows its own gated track in [`bridge_design.md`](bridge_design.md).

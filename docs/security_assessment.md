# Hikmalayer — Security Assessment

**Scope:** consensus and state machine, node API, wallet (browser + extension),
AMM DEX, and the developer SDK.
**Method:** code review plus an adversarial test suite (`tests/security.rs`)
that plays an attacker against the real interfaces, and live verification
against a running chain. The quantum-related findings assume an attacker who
**already holds the victim's secp256k1 private key** — that is, secp256k1 is
taken as broken, and the question is what survives.
**Status:** every finding below is **fixed in this repository**, with a
regression test that fails on the pre-fix code — except finding 23, which was
fixed by deleting the subsystem, so there is nothing left to regress.

**Read finding 25 before relying on any of that.** The fixes were committed to
`main`; the running mainnet was on a different branch and received none of
them, for three months, unnoticed. "Fixed" here means fixed in the tree, and
that is not the same claim as "fixed on the chain". Three quantum gaps remain open
**by design** and are stated with their bounds under
[Residual risks](#residual-risks); the chain does not claim to be free of them.

**Finding 14 was reported by the project owner, not by this assessment.** It is
the most serious issue in the system's history: the hybrid signature scheme did
not deliver the property it was built and documented to deliver, and the
assessment's own tests passed on the broken code. That is recorded in full
below, including why the tests missed it, because the testing mistake is more
instructive than the cryptographic one.

This is an internal assessment. It is not a substitute for an independent
audit, and it does not claim completeness — it records what was looked for,
what was found, and what changed.

---

## Summary

| # | Finding | Severity | Status |
|---|---|---|---|
| 1 | Integer overflow in fee arithmetic mints supply from nothing | **Critical** | Fixed |
| 2 | No network binding — signatures replay across networks | **High** | Fixed |
| 3 | Unvalidated recipient addresses destroy funds silently | **High** | Fixed |
| 4 | `apply_transaction` trusted callers to have verified signatures | **Medium** | Fixed |
| 5 | Block height frozen on an idle chain (emission and vesting stall) | **Medium** | Fixed |
| 6 | Client-side amount rounding breaks honest transactions | **Medium** | Fixed |
| 7 | Liquidity provision shipped without slippage bounds | **Medium** | Fixed |
| 8 | Network check missed the block-validation path | **High** | Fixed |
| 9 | Mempool projection re-verified every pooled signature | **Medium** | Fixed |
| 10 | Public keys had several valid spellings — transaction malleability | **Medium** | Fixed |
| 11 | A hybrid validator's stake and blocks were protected by ECDSA alone | **High** | Fixed |
| 12 | Post-quantum block and account signatures shared one domain | **Low** | Fixed |
| 13 | A hybrid genesis validator could be seated with no post-quantum key | **Medium** | Fixed |
| 14 | The ML-DSA key was computable from the secp256k1 key — hybrid bought nothing | **Critical** | Fixed |
| 15 | One secret served as both a published ECDSA key and a hybrid master seed | **High** | Fixed |
| 16 | A hybrid validator published its master seed as its P2P node identity | **Critical** | Fixed |
| 17 | Finding 15's fix had no automated test of any kind | **High** | Fixed |
| 18 | A running node could not report which commit it was built from | **Medium** | Fixed |
| 19 | Hand-rolled HKDF in the Python SDK, unvalidated and length-unsafe | **Low** | Fixed |
| 20 | `GENESIS_REQUIRE_HYBRID` silently ignored on the dev-genesis path | **High** | Fixed |
| 21 | A quantum-ready network could be led by a classical validator | **High** | Fixed |
| 22 | A quantum-ready network authenticated all gossip with secp256k1 alone | **Medium** | Fixed |
| 23 | A dead session-auth subsystem could mint bearer sessions for classical accounts | **Medium** | Removed |
| 24 | A quantum-ready genesis could start a chain with no validator, silently | **Medium** | Fixed |
| 25 | **None of findings 14–24 were ever deployed — mainnet runs a divergent branch** | **Critical** | Merged, not yet deployed |
| 26 | The Ecosystem/Protocol treasury sat outside the quantum posture | **Medium** | Fixed |
| 27 | A genesis bond underflowed when a protocol treasury was configured | **Medium** | Fixed |

Verified as **sound** and left unchanged: sender/key binding, nonce replay
protection, cross-domain signature separation, the constant-product invariant,
LP share accounting, minimum-liquidity locking, vesting cliffs, stake
minimums, and state-root determinism.

---

## 1. Integer overflow in fee arithmetic mints supply — **Critical**

**Where:** `ChainState::apply_transaction`, the `Transfer`, `Stake`, `Vest`,
`AddLiquidity` and `Swap` arms.

Balance checks were performed on `amount + fee` using unchecked `u64`
addition. Rust disables overflow checks in release builds by default — which
is what a validator runs — so the addition wrapped.

An attacker picks `amount = 2^64 − fee`. Then `amount + fee` wraps to `0`, the
balance check passes trivially, and the **full** amount is credited to the
recipient.

Measured on the pre-fix code, in a release build:

```
attacker balance before : 10000        (0.01 HKM)
attacker balance after  : 10000        (paid nothing, not even the fee)
recipient started with  : 0
recipient now holds     : 18446744073709550616
                          = 18,446,744,073,709 HKM
entire chain max supply :        100,000,000,000 HKM
apply_transaction returned: Ok(())
```

An account holding one hundredth of a coin created **184× the entire supply**,
and the transaction was accepted. Every node computes the same wrong answer,
so consensus never notices; the ledger is simply wrong from that block on.

In a debug build the same expression panics instead — a remote denial of
service any account can trigger. Neither outcome is acceptable.

**Fix.** Every balance-affecting operation in the state machine now uses
checked arithmetic and returns an error rather than wrapping (`try_credit`,
`try_credit_token`, `total_debit`, and explicit `checked_add` on stake, pool
reserves and LP shares). Amounts the state machine has already bounded
saturate rather than wrap. `overflow-checks = true` is now set for release
builds as a backstop: a halted node is recoverable, a corrupted ledger is not.

**Regression tests:** `an_overflowing_transfer_cannot_mint_supply`,
`an_overflowing_stake_cannot_mint_voting_power`,
`crediting_beyond_u64_is_rejected_rather_than_wrapping`,
`add_liquidity_that_overflows_a_reserve_is_rejected`. All three fail on the
pre-fix code and pass now, in both profiles.

---

## 2. No network binding — signatures replay across networks — **High**

**Where:** every canonical signing message.

Addresses are derived from the key, so a user has the **same address** on a
testnet and on mainnet. Nothing in a signed message named the network:

```
hikmalayer-transfer:hkm1332…:hkm0000…:1000000:1
```

That string, and its signature, were valid on any Hikmalayer network. The
realistic attack needs no sophistication: a user tries the chain on a testnet
first (a transfer at nonce 1), later funds the same key on mainnet, and
anyone who saw the testnet transaction replays it verbatim. Their mainnet
nonce is 1 too, so it applies.

This is the problem EIP-155 solved for Ethereum in 2016.

**Fix.** Transactions carry a `chain_id`, fixed at genesis
(`GENESIS_CHAIN_ID`) and committed to by the state root. It is part of the
signed message as a **visible prefix**:

```
hikmalayer-mainnet:hikmalayer-transfer:hkm1332…:hkm0000…:1000000:1
```

A prefix rather than a hidden change to the digest, so a wallet's confirmation
screen shows the user which network they are authorizing. The node stamps its
own id on submission, so a signature made for another network fails
verification; relabelling the transaction invalidates the signature.

The default is `hikmalayer-dev` — deliberately, so an unconfigured node never
looks like mainnet.

**Regression tests:** `a_transaction_signed_for_another_network_is_refused`,
`relabelling_the_network_invalidates_the_signature`,
`a_transaction_on_its_own_network_still_applies`, plus SDK conformance checks
that the same transaction signs differently per network.

---

## 3. Unvalidated recipient addresses destroy funds — **High**

**Where:** `Transfer`, `Vest` and `TokenTransfer`.

Balances are keyed by string, and no recipient was validated. Sending to a
mistyped address created a balance under that string — an account nobody holds
a key to. Demonstrated on a live node:

```
$ curl -X POST /tokens/transfer -d '{… "to":"typo-address" …}'
{"status":"success", …}

$ curl /tokens/balance/typo-address
{"account":"typo-address","balance":1000000}
```

There is no checksum to catch it and no way to reverse it. This was found
while building the SDK, which is exactly the point of building one.

**Fix.** `is_valid_address` (43 chars, `hkm` + 40 lowercase hex) is enforced
in consensus on every user-supplied recipient. Internal pool accounts
(`__staking_pool__`, `__amm_pool__`, `__vesting_pool__`) are not addressable
by users, so pool accounting cannot be perturbed from outside. The SDK checks
before anything is signed, so the error names the offending field.

**Regression tests:** `funds_cannot_be_sent_to_a_malformed_address`,
`internal_pool_accounts_are_not_user_addressable`,
`recognizes_well_formed_addresses`, `transfer_to_a_malformed_address_is_rejected`.

---

## 4. `apply_transaction` trusted its callers — **Medium**

`ChainState::apply_transaction` is public and did not verify signatures; it
relied on every caller having called `verify_for_block` first. All callers did,
so this was not exploitable — but it made writing a forged transaction into
the ledger one forgotten call away, and the inconsistency was live already
(the `Withdraw` arm verified inside `apply`, the others did not).

**Fix.** `apply_transaction` now verifies authorization itself via
`Transaction::verify_authorization`. Block validation and block production —
which have just run the full check — use `apply_verified`, so the hot path
does not verify twice.

**Regression test:** `a_transfer_signature_cannot_authorize_a_stake` (which
caught this: signature verification rejected the cross-domain replay, but
`apply_transaction` accepted it).

---

## 5. Block height frozen on an idle chain — **Medium**

`plan_block` refused to produce a block with no pending transactions. Block
height is the chain's clock: the emission schedule is defined per height (a
halving every 9,500,000 blocks **assumes ~15s blocks**), vesting releases per
block, unbonding completes per block, and the slashing window is measured in
blocks.

So on a quiet chain nothing advanced. Locked funds never released, unbonding
never completed, and emission fell arbitrarily behind the published schedule —
the intended premine-to-mined split would simply not happen.
Observed directly: the demo application's vesting step hung, because the chain
had stopped producing blocks.

**Fix.** Reward-only blocks are produced. The chain now advances on its own —
verified live: height moved from 4 to 6 across 12 seconds with zero traffic.
This also keeps the validator's incentive aligned, since there is always a
reason to build the next block.

---

## 6. Client-side amount rounding breaks honest transactions — **Medium**

Amounts were passed through JavaScript's `Number` before being submitted. The
supply is 10^17 base units, well past `Number.MAX_SAFE_INTEGER` (≈9.007×10^15),
so large amounts lost their low digits. Because signatures cover the exact
decimal text of the amount, the rounded value no longer matched what was
signed — the node rejected an honest transfer, and nothing in the error
explained why.

**Fix.** Amount fields accept decimal strings as well as numbers
(`src/api/amount.rs`); a number that is fractional, negative, or beyond
2^53−1 is rejected rather than truncated. Every client sends
`BigInt.toString()`.

Verified live: an amount of 2^53+1 base units is refused when sent the old
way and lands on-chain exactly when sent as a string.

---

## 7. Liquidity provision without slippage bounds — **Medium**

The DEX front-end submitted `min_shares`/`min_hkm`/`min_token` hardcoded to
`1` — no bound at all, so a deposit or withdrawal could be sandwiched.

**Fix.** Clients mirror the chain's AMM arithmetic exactly
(`quoteAddLiquidity` / `quoteRemoveLiquidity`), preview the outcome, and derive
a user-controlled bound from it. The SDK applies a 0.5% bound by default and
has no way to submit without one by accident. Verified against a live pool:
predictions match consensus to the base unit, and an unsatisfiable bound is
rejected by the chain.

---

## 8. Network check missed the block-validation path — **High**

Found while reviewing the fix for finding 2, which is the point of reviewing
a fix rather than trusting it.

`verify_chain_scope` was called from `apply_transaction`. But block validation
applies transactions through `apply_verified` — the path that skips the
redundant signature check — and that path did not run it.

So a validator could put a transaction signed for another network into a
block, and every node would accept it. The signature is genuine; it is simply
for a different chain. That is the exact replay the fix exists to prevent,
arriving by the only route that actually matters, and the ordinary entry point
being protected would have made it look fixed.

**Fix.** The network check moved into `apply_verified`, so every path that
touches state runs it. It is a string comparison, not a signature check —
unlike authorization there was never anything to gain by skipping it.

**Regression test:** `a_block_cannot_carry_a_transaction_from_another_network`,
which asserts the transaction is internally valid first, so it fails for the
right reason.

---

## 9. Mempool projection re-verified every pooled signature — **Medium**

A regression introduced by the fix for finding 4. Making
`apply_transaction` verify signatures was right, but `project_pending_state`
applies every pooled transaction on **every** submission — so each request
cost one secp256k1 verification per transaction already in the mempool.

With the 1,000-transaction cap that is up to 1,000 verifications per request,
triggerable by anyone, repeatedly: O(n) work per call and O(n²) overall, for
no added safety, since mempool contents are verified at admission.

**Fix.** Callers that have just verified use `apply_verified`: the mempool
projection, the block builder, the submission path and the gossip path. Each
signature is now checked exactly once. The network check stays in the shared
path (see finding 8), so none of this weakens replay protection.

---

## 10. Public keys had several valid spellings — **Medium**

**Where:** `pos::derive_address` and `hybrid::derive_hybrid_address`.

secp256k1 accepts a 33-byte **compressed** encoding of the same public key,
and hex accepts upper case. Both were accepted: they parsed to the same point,
hashed to the same address, and verified the same signatures.

```text
uncompressed  04c354…bbb   →  hkm13320761030a4c59d96060708e2377bc4e936dee
compressed    02c354…3e0   →  hkm13320761030a4c59d96060708e2377bc4e936dee   ← same account
verify with uncompressed: true
verify with compressed:   true                                              ← same signature
```

So one authorized transaction had more than one valid on-wire form. Since the
transaction id is a field of the transaction, a relay passing a transaction
along could re-encode `public_key` and produce a **different id that was
equally valid**. The sender would watch an id that never confirmed while an
identical transfer landed under another — the malleability class that caused
years of grief on Bitcoin, and exactly the property the post-quantum fields
were already written to refuse ("one authorization, one encoding").

Not a theft: the nonce still admits only one of the variants, so funds move
once and only as authorized. It is an integrity and client-correctness defect,
and it undermined the transaction id as a stable handle.

**Fix.** `pos::canonical_public_key` accepts only the encoding the chain
itself produces — uncompressed, 65 bytes, `04`-prefixed, lower-case hex —
checked by round-tripping rather than pattern-matching, so nothing else can
slip through. `derive_address` and `derive_hybrid_address` both go through it,
and ML-DSA keys get the same lower-case rule. The JavaScript clients mirror it
so they cannot build a request the node will reject.

**Regression tests.** `a_compressed_public_key_is_not_a_second_spelling_of_an_account`,
`an_upper_case_public_key_is_not_a_second_spelling_of_an_account`,
`a_hybrid_address_has_one_spelling_of_each_key`.

---

## 11. A hybrid validator's stake and blocks were protected by ECDSA alone — **High**

**Where:** `ChainState::apply` (the `Withdraw` arm) and
`Blockchain::validate_block_at`.

Found while reviewing the first cut of the hybrid scheme. Account transactions
correctly required both signatures — but **unbonding** was verified against
`StakeInfo.public_key` with `pos::verify_message` only, and **block
production** against the same key with `pos::verify_block_signature` only.

That left the most valuable case unprotected. A quantum adversary holding a
hybrid validator's secp256k1 key could not touch its balance, but could unbond
its **entire stake**, and could sign blocks in its name. And a validator's key
is the longest-lived key on the chain: it sits in `StakeInfo`, in public, for
as long as the stake does. There is no "spend once and rotate" for it.

**Fix.** `StakeInfo` gained `pq_public_key`, registered at bonding time from a
key that `verify_hybrid` has already bound to the sender's address — so it is
the key the address commits to, not merely one the sender claimed. Unbonding
and block validation both require the post-quantum half whenever that field is
set, and **reject** it when it is not, so neither can be downgraded or padded.
`Block` gained `validator_pq_signature`; the miner produces it whenever the
selected validator's registered key calls for one.

**Regression tests.**
`a_broken_secp256k1_alone_cannot_unbond_a_hybrid_validators_stake` (which then
completes the same withdrawal with both halves, so the check is a gate and not
a blanket refusal), and
`a_block_from_a_hybrid_validator_without_the_post_quantum_signature_is_rejected`
(missing, wrong, then correct).

---

## 12. Post-quantum block and account signatures shared one domain — **Low**

**Where:** `consensus::pq`.

The classical scheme separates the two by construction: `sign_block_hash`
signs the raw 32 bytes of the hash, while `sign_message` prefixes and
re-hashes. The first post-quantum block signatures reused `pq::sign_message`,
so one ML-DSA signature was valid as *both* a block signature and an account
authorization over the same string.

Not exploitable as shipped — no canonical account message is a bare
64-character hex string, so nothing a validator would sign in one role is
meaningful in the other. But that is an accident of the current message set,
not a guarantee, and the next message type added could quietly make it a real
cross-protocol forgery.

**Fix.** `pq::sign_block_hash` / `pq::verify_block_signature`, domain-prefixed
with `hikmalayer-pq-block-v1:`. **Regression test.**
`a_post_quantum_block_signature_is_not_an_account_authorization` — each
signature valid in its own domain, neither in the other's.

---

## 13. A hybrid genesis validator could be seated with no post-quantum key — **Medium**

**Where:** `Blockchain::new_with_genesis_on_chain`.

Genesis registers the treasury as the bootstrap validator from its secp256k1
key. Configure a `hkq…` treasury address and you got a quantum-ready account
whose transactions required two signatures but whose **stake and blocks
required one** — the gap of finding 11, reopened at the single account that
starts with the entire supply, and with no transaction anywhere to correct it.

**Fix.** `GENESIS_VALIDATOR_PQ_PUBLIC_KEY`, threaded to genesis and validated:
the pair must actually derive to the treasury address. If it does not — absent
key, wrong key — the treasury is **not seated as a validator at all**, and its
bond is returned so no supply is stranded in the staking pool. That is better
than bootstrapping a validator whose protection is not what its address
advertises. The same seating runs during replay, so the genesis state root is
reproduced exactly.

**This fix was described as producing "a loud failure — no blocks until
somebody stakes properly". That description was wrong in both halves, and
finding 24 corrects it:** the failure was silent (the node started and served
normally), and nobody can stake afterwards, because a `Stake` transaction needs
a block producer to include it. `genesis::resolve` now refuses a genesis that
seats no validator, which is where the loudness actually lives.

**Regression test.**
`a_hybrid_genesis_validator_without_its_post_quantum_key_is_not_seated` —
absent key, wrong key, right key, and a replay state-root comparison.

---

## 14. The ML-DSA key was computable from the secp256k1 key — **Critical**

**Reported by:** the project owner, during review of the hybrid scheme.

**The claim that was false.** Every document and doc comment said a hybrid
`hkq…` account "stays safe as long as *either* scheme holds". Against the
adversary hybrid exists for — one running Shor's algorithm — that was not
true. The account was safe only while **secp256k1** held, which is the exact
opposite of the claim, and the second signature contributed nothing.

**The derivation.** An account's 32-byte secret was used directly as the
secp256k1 private key, and the ML-DSA seed ξ was derived from that same
secret by hashing:

```
secret ───────────────────────────────────> secp256k1 private key
       └── SHA256("hikmalayer-pq-key-v1" ‖ secret) ──> ML-DSA seed ξ
```

**The attack.** Every transaction publishes the sender's secp256k1 public
key, and a validator's sits permanently in the on-chain staker set. An
adversary with a cryptographically relevant quantum computer:

1. runs Shor's algorithm on that public key and recovers the private key;
2. observes that the recovered private key **is** the account's secret;
3. runs `derive_pq_seed` — this repository's own public code — on it to get ξ;
4. holds both keys, produces both signatures, and the address derived from
   both public keys matches, because they are the victim's own keys.

Every check in `verify_hybrid` passes. The same applies to blocks signed by a
hybrid validator, and to unbonding its stake.

The domain separator `hikmalayer-pq-key-v1` is what made this look safe. It
does prevent the two keys being the *same bytes*, which is the reuse problem
it was written for. It cannot prevent one key being *computable from* the
other, and that is the property hybrid actually needs. "Domain-separated" and
"independent" are different claims; only the second one is worth anything
here.

**Why the tests did not catch it.** This is the important part. The
adversarial suite had five tests for exactly this threat, and all of them
passed on the broken code. They passed because every one of them modelled an
attacker who holds the victim's classical key and then either *omits* the
post-quantum signature or *substitutes an ML-DSA key of their own*. A real
adversary would do neither — it would derive the victim's ML-DSA key and
supply the genuine one. Re-running the pre-fix derivation against the current
suite shows the problem plainly: **all 40 pre-existing tests pass, and only
the two new tests fail.** A fully green suite said nothing at all about the
property it was supposed to be protecting.

**The fix.** A hybrid account's backup is a **master seed** that is not any
scheme's private key. Every key is a separate HKDF-SHA256 (RFC 5869) output
under its own label (`src/consensus/kdf.rs`):

```
master seed ─┬── HKDF info="hikmalayer-hybrid-v2/secp256k1"   ──> ECDSA key
             ├── HKDF info="hikmalayer-hybrid-v2/ml-dsa-65"   ──> ML-DSA seed ξ
             └── HKDF info="hikmalayer-hybrid-v2/sr25519-vrf" ──> VRF key
```

HKDF-Expand is a PRF, so recovering one output reveals nothing about the seed
and therefore nothing about the others. Going backwards means inverting
HMAC-SHA256, against which neither Shor nor Grover offers a useful advantage.
The secp256k1 scalar uses deterministic counter-based rejection sampling so
the derivation is total and identical in Rust and JavaScript.

There is deliberately **no v1 compatibility path**. Keeping one would leave a
derivation in the tree under which the attack still works, and an adversary
chooses which path to attack. Classical `hkm…` accounts are untouched: their
secret is still the secp256k1 key, because a classical account never claimed
post-quantum protection and has no second key to keep independent.

**Consequence.** Every `hkq…` address changes, because the classical public
key bound into the address changes. This was accepted deliberately: cheap
before mainnet, and impossible after.

**What that does and does not break.** A later audit established the limit of
the damage, and it is narrower than "all hybrid addresses changed" suggests.
`verify_hybrid` checks `address == SHA256(domain ‖ classical_pub ‖ pq_pub)`
against the public keys **supplied in the transaction**. The chain never
derives keys from a secret and has no notion of which KDF produced them.
Therefore:

* old `hkq…` addresses remain **valid and spendable on chain** — no fork, no
  consensus incompatibility, no state migration;
* **balances are untouched** and stay with the addresses that hold them;
* the old keys still exist mathematically, since the owner's secret still
  determines them;
* what was lost is only the **client-side ability to compute them**, because
  no v1 derivation remains in any shipped tool;
* `hkm…` accounts are entirely unaffected.

So this is a client tooling compatibility break, not lost funds. Recovering
such an account would need an offline tool reproducing the v1 derivation to
sign an ordinary transfer — no protocol change. The project owner confirmed
no `hkq…` account holds value, so no such tool was built and **no v1
derivation has been reintroduced**, which keeps the attack surface closed.
If that ever changes, the recovery path above is the one to take, and it
belongs in an offline tool only — never in a path the node accepts.

**Fixed in:** `src/consensus/kdf.rs` (new), `src/consensus/pq.rs`,
`src/consensus/hybrid.rs`, `src/api/routes.rs`, `src/main.rs`,
`src/bin/hikma-wallet.rs`, `sdk/src/hybrid.js`,
`dashboard/src/lib/{wallet,hybrid}.js`, `extension/src/background.js`.

**Regression tests:** `a_recovered_secp256k1_key_cannot_spend_a_hybrid_account`
and `a_recovered_secp256k1_key_cannot_unbond_a_hybrid_validators_stake`
(`tests/security.rs`); `recovering_the_classical_key_does_not_yield_the_post_quantum_key`,
`the_master_seed_is_not_the_accounts_ecdsa_key`,
`a_validator_signs_blocks_under_both_schemes`,
`the_vrf_key_is_derived_under_its_own_label` (`src/consensus/hybrid.rs`);
`the_ml_dsa_seed_is_not_reachable_from_the_secp256k1_key`
(`src/consensus/pq.rs`); the `consensus::kdf` module tests; and
`a recovered secp256k1 key does not yield the post-quantum key`
(`sdk/test/hybrid.test.mjs`). Each models the adversary who derives rather
than omits, and each fails on the v1 derivation.

---

## 15. One secret served as both a published ECDSA key and a master seed — **High**

**Found while fixing 14.** Fixing the derivation is not enough on its own if
the *same 32 bytes* are then used as a classical private key in one place and
a hybrid master seed in another. The classical account publishes that value's
public key; Shor recovers the 32 bytes; and those 32 bytes are the hybrid
account's master seed. Finding 14 returns by the back door.

Three places did exactly that:

* `hikma-wallet keygen` printed **one** secret and showed both an `hkm…` and
  an `hkq…` account derived from it, describing this as "one backup, two
  schemes".
* The browser wallet stored one key and let the user switch freely between
  the classical and quantum-ready account with a toggle, spending from both.
* The extension did the same across its keyring.

**The fix.** A secret now has a declared *kind* and only one reading:

* `keygen` emits two independent secrets — a classical private key and a
  hybrid master seed — and says why they must not be shared.
* A wallet vault records `secretKind`. A vault created by the wallet holds a
  **master seed**, and *both* of its accounts use HKDF-derived keys — so one
  backup still covers two accounts, and neither account's published key
  reveals the seed. A vault holding an **imported private key** offers the
  classical account only; the quantum-ready toggle is disabled, with the
  reason shown.
* Import asks which kind the 32 bytes are, because nothing in the bytes says
  so and the two readings are different accounts.
* The vault integrity check verifies the stored address against the
  derivation *for that kind*, so a tampered `secretKind` cannot get the wrong
  key used for signing.

**Fixed in:** `src/bin/hikma-wallet.rs`, `dashboard/src/lib/wallet.js`,
`dashboard/src/hooks/useSigner.jsx`, `dashboard/src/components/WalletPanel.jsx`,
`extension/src/background.js`, `extension/src/popup.js`.

**Re-import path, closed later.** The derivation was fixed, but both wallets
still accepted an old private key pasted in as a "master seed", which recreates
this finding exactly. `assertFreshSeed` (`dashboard/src/lib/wallet.js`, shared
with the extension) now refuses a seed whose bytes are the private key of an
account held on the device or known to the chain. `docs/DEVELOPER_GUIDE.md`,
which told integrators to do just that, is corrected.

---

## 16. A hybrid validator published its master seed as its P2P node identity — **Critical**

**Found while fixing 14 and 15**, by listing the environment variables the
node reads and comparing them against what the deployment actually passes.

Finding 14 made the account keys independent. Finding 15 stopped one secret
being read two ways. This is the same break a third time, through a key
nobody was thinking of as an account key at all.

A node signs its P2P envelopes with a dedicated identity key, and its
identity *public* key is attached to every envelope it sends — so it is
published continuously, to every peer, forever. The key was chosen like this:

```rust
let node_private_key = std::env::var("NODE_PRIVATE_KEY")
    .ok().filter(|k| !k.is_empty())
    .or_else(|| std::env::var("VALIDATOR_PRIVATE_KEY").ok().filter(|k| !k.is_empty()));
```

and then used directly: `pos::derive_public_key(key)`.

For a hybrid validator, `VALIDATOR_PRIVATE_KEY` holds a **master seed**. So
with no dedicated `NODE_PRIVATE_KEY` set — the documented default — the node
took the master seed, used it as a secp256k1 private key, and broadcast the
corresponding public key to the network. An adversary runs Shor's algorithm
against it, recovers the seed, derives the validator's ML-DSA key from it,
and forges that validator's blocks. The account-level fix bought nothing for
such a validator, because the seed was published anyway, somewhere else.

**Reachability.** Before finding 14's fix, `LocalValidatorKey` was
classical-only and a hybrid validator could not run a node at all, so this
path did not exist. Completing the hybrid validator path is what exposed it —
which is worth recording plainly: the fix created the exposure, and only
auditing the whole surface for "where else does a published key come from?"
found it.

**The fix.** The fallback now takes the validator's **derived secp256k1
secret**, never the configured secret:

```rust
let node_private_key = p2p::service::node_identity_secret(
    node_env_key.as_deref(),
    validator_key.as_ref().map(|key| key.ecdsa_secret()),
);
```

That reveals nothing new: the validator's classical public key already
appears in every block it signs. The choice lives in one documented function
rather than inline in `main.rs`, so it is unit-testable and so the next
person to touch it reads why before changing it.

**Fixed in:** `src/p2p/service.rs` (`node_identity_secret`), `src/main.rs`.

**Regression test:** `a_hybrid_validators_node_identity_is_not_its_master_seed`
(`src/p2p/service.rs`), with companions asserting a classical validator is
unchanged and that an explicit `NODE_PRIVATE_KEY` still wins. It fails on the
previous wiring with "the node identity key is the master seed".

**The general lesson,** which is the reason this finding is written up at
length rather than noted in a line: a derivation fix is only as good as the
*set of places a secret can be published from*. Findings 14, 15 and 16 are
one mistake — treating a master seed as though it were an ordinary private
key — in three different layers: the account derivation, the wallet's secret
handling, and the P2P identity. Each had to be found separately, and nothing
about fixing the first implied the others.

---

## 17. Finding 15's fix had no automated test of any kind — **High**

**Found by a follow-up audit** that asked, for each of findings 14–16, not
"is it fixed?" but "what would fail if it regressed?".

Findings 14 and 16 each had regression tests that fail on the vulnerable
code. Finding 15 had **none**. Its fix spans `dashboard/src/lib/wallet.js`,
`dashboard/src/hooks/useSigner.jsx`, `extension/src/background.js`,
`extension/src/popup.js` and `src/bin/hikma-wallet.rs`, and not one line of
it was covered, because **the dashboard and the extension had no test suite
at all**.

That is not a documentation gap. It is a High-severity key-handling fix —
covering the component that stores a user's master seed — resting entirely
on someone having read it carefully. It is the same position finding 14 was
in: finding 14 sat behind forty passing tests because each modelled a
convenient attacker; this code had no tests to model anything.

**The fix.** `dashboard/test/wallet.test.mjs`, 26 tests over the vault and
keyring cryptography, wired into `npm test` and into CI. It covers the
properties finding 15 turns on:

* a master seed is not the account's ECDSA key, at the wallet layer;
* signing material resolves per `secretKind`, and the private-key reading
  returns a *copy* so a caller wiping it cannot destroy the caller's own
  secret;
* a seed above the secp256k1 group order is a valid seed and an invalid key;
* a vault with no `secretKind` is read as a raw private key (back-compat);
* only a master-seed vault can offer a quantum-ready account;
* **a tampered `secretKind` is refused** — flipping it would make the wallet
  sign a master-seed vault with the seed itself, publishing it;
* a keyring keeps each account's kind through add, remove and re-encrypt;
* the wallet's classical signature verifies against the *derived* key and
  not against the seed read as a key;
* a recovered classical key does not reach the post-quantum half.

The suite cannot pass on the pre-fix wallet: it fails at import, because the
symbols the fix introduced do not exist there. Run against commit `38333fd`
the behavioural break is explicit — `hybrid.publicKey == derivePublicKey(seed)`
returns **true**, i.e. the seed *is* the hybrid account's ECDSA key.

**Also discovered by writing the suite:** `encryptKeyring` rejects the same
32 bytes twice *by value*, so it already refuses to hold one secret as both
a private key and a master seed — finding 15 blocked at the storage layer
rather than only in the UI. That guard was undocumented and untested; it now
has a test of its own explaining why it must stay.

---

## 18. A running node could not report which commit it was built from — **Medium**

**Found while trying to verify a deployment**, and it is the reason that
verification failed.

The node exposed no version, build or health endpoint, and no commit was
compiled into the binary — no `CARGO_PKG_VERSION` in a response, no git SHA,
no `vergen`. The consequence is worth stating plainly: **"is the security fix
running?" was unanswerable even with full shell access to the server.** An
operator could read the source in `/app` and the output of `git log`, and
still have no evidence that the process serving traffic was built from it.

That turns every deployment claim into an assumption, which is precisely what
a security remediation cannot afford. A green CI run proves a commit builds;
it says nothing about what is running.

**The fix.** `build.rs` compiles in the commit and build time, and
`GET /version` reports them, unauthenticated:

```json
{ "name": "hikmalayer", "version": "0.1.0",
  "commit": "09501a3c506b9e3a3696f786bdf841c49a70feef",
  "commit_is_exact": true, "built_at": "…", "chain_id": "hikmalayer-dev" }
```

Three details that make it trustworthy rather than decorative:

* **`-dirty`** is appended when the build tree had uncommitted changes, and
  `commit_is_exact` is then false. A commit id alone would misreport a
  modified build as that exact commit.
* **`unknown`** when neither a git tree nor `HIKMALAYER_BUILD_COMMIT` was
  available, rather than inventing a value. Building from a tarball is
  legitimate; claiming a commit for it is not.
* **`.dockerignore` excludes `.git/`**, so an image build has no repository
  to ask. The Dockerfile takes `HIKMALAYER_BUILD_COMMIT` as a build argument
  and CI passes `github.sha`, so published images report a real commit and
  are additionally tagged with it. Without that every image would have
  answered `unknown`.

A deployment check should require `commit_is_exact` **and** compare `commit`
against the intended release.

---

## 19. Hand-rolled HKDF in the Python SDK — **Low**

The Rust node derives keys with the `hkdf` crate and the JavaScript clients
with `@noble/hashes`; both are reviewed implementations. The Python SDK
derived keys with a few lines of `hmac` written in this repository — the only
place in the system where an HKDF bug could hide. Parity tests against the
CLI would catch the three implementations *disagreeing*; nothing would catch
them agreeing on the same error.

Tested against RFC 5869's own vectors, the implementation was **correct**:
PRK and OKM match Test Cases 1 and 3 exactly. So there was no live
vulnerability. But it computed a single HMAC block and returned 32 bytes
whatever length was requested — correct for the 32-byte outputs it had, and
a silent truncation for any future caller asking for more.

**The fix.** `hikmalayer.hybrid.hkdf_sha256(salt, ikm, info, length)` is now
the full RFC 5869 construction with a real length parameter and range
checks, and `tests/test_hybrid.py` pins it to RFC 5869 Appendix A test cases
1, 2 and 3 plus a multi-block case. The derived keys are byte-identical to
before the change, verified against the existing CLI parity fixtures.

---

## 20. `GENESIS_REQUIRE_HYBRID` was silently ignored — **High**

**Found by a third audit**, which asked whether the chain is quantum-proof
*as a system* rather than whether hybrid accounts are sound.

`GENESIS_REQUIRE_HYBRID` is the switch that makes a network quantum-ready
only. It was honoured on the two genesis paths that supplied a treasury
address or a validator key, and **dropped on the third**. `main.rs` matched
on `(treasury, validator_key)` and the `(None, None)` arm called
`new_dev_on_chain(chain_id, difficulty, allowlist)`, which hardcodes `false`
for the posture — along with discarding `GENESIS_SUPPLY`, the VRF key and the
post-quantum key.

**Demonstrated live.** A node started with `GENESIS_REQUIRE_HYBRID=1` and no
treasury address printed

```text
🛡️  This network requires quantum-ready (hkq) accounts at genesis.
⚠️  GENESIS_TREASURY_ADDRESS not set: using the well-known DEV genesis.
```

and then **accepted and executed a properly signed classical `hkm…`
transfer** — recipient balance `1000000`, chain `is_valid: true`.

A node asserting a security property it is not enforcing is worse than one
enforcing nothing, because it stops people looking. Note the old code already
carried a comment on this exact hazard for a different parameter — "a
configured allowlist silently dropped here would launch permissionless" —
spotted for one of nine positional arguments and missed for the rest.

**The fix.** Genesis resolution moved out of the binary into
`src/blockchain/genesis.rs`: `resolve(GenesisEnv, difficulty)` takes every
parameter in one struct and constructs the chain **once**, so a value added
later cannot be forgotten on one path. `main.rs` now only reads the
environment and reports the outcome. Two further properties follow from
having it in the library: it is testable at all — the previous version lived
in a binary with no tests, which is why a green suite said nothing about it —
and a configured network no longer inherits the well-known **dev VRF key**,
which is public and would otherwise let anyone forge the genesis validator's
VRF proofs.

**Regression tests:** `requiring_hybrid_with_the_dev_genesis_is_refused_not_ignored`,
`every_configured_parameter_reaches_the_chain`,
`a_configured_network_does_not_inherit_the_dev_vrf_key`,
`empty_environment_values_are_treated_as_unset` and three more in
`src/blockchain/genesis.rs`. Reintroducing the dropped flag makes the first
two fail.

---

## 21. A quantum-ready network could be led by a classical validator — **High**

`require_hybrid_signatures` rejects classical *senders*. A Stake transaction
is a transaction, so every validator that joins **later** is necessarily
`hkq…`. The genesis validator is the exception: it is seated directly,
bypassing the state machine.

Nothing anywhere checked it. `is_hybrid_address` appeared in exactly two
places outside the hybrid module — genesis seating, which *returned early*
for a classical address, and the sender policy. So a network could refuse
every classical transaction while **every one of its blocks was sealed with
ECDSA alone**, which a quantum adversary forges outright: such a validator's
sr25519 VRF key is equally Shor-exposed, so both halves of what a block needs
are available. The flag's entire promise, absent at the one account that
produces every block.

**The fix, in three layers.**

* **Consensus rule** (`validate_block_at`): when
  `require_hybrid_signatures` is set and the producer has no registered
  post-quantum key, the block is refused as slashable. This is the one that
  matters — the posture is part of chain identity, baked into the genesis
  state root, so every node enforces it. A startup check protects only the
  node that reads it.
* **Genesis seating**: a classical treasury is no longer seated on a
  quantum-ready network, with its bond refunded rather than stranded. Without
  this the genesis state would name a validator whose blocks the consensus
  rule can never accept — a chain born unable to produce a block.
* **Startup refusal**: `genesis::resolve` returns an error, and the node
  exits 1 with the remedy, rather than launching. This was described as
  consistent with what the chain already did for a hybrid genesis validator
  missing its ML-DSA key. It was not — that case started silently, which is
  finding 24.

**Regression tests:** `a_classical_validator_is_not_seated_on_a_quantum_ready_network`
and `a_classical_validators_block_is_refused_on_a_quantum_ready_network`
(`src/blockchain/chain.rs`), plus
`requiring_hybrid_with_a_configured_classical_treasury_is_refused`
(`src/blockchain/genesis.rs`). All three fail with the checks removed.

**Verified live:** the configuration that previously launched a false
quantum-ready network now exits 1 with an actionable message, and a correctly
configured `hkq…` genesis validator produces blocks carrying both signatures
while classical senders are refused.

---

## 22. A quantum-ready network authenticated all gossip with secp256k1 alone — **Medium**

Finding 16 fixed a node publishing its *master seed* as its P2P identity. It
left the identity itself classical: `P2PEnvelope` carried one
`node_public_key` and one secp256k1 `signature`, and `signed()` took a bare
private key. There was no way to run a node whose identity was quantum-ready,
including on a network where every account, every validator and every block
already was.

Severity is Medium rather than High because the node identity authorizes
nothing of value. Every block and transaction that arrives over gossip is
re-verified on its own merits, so an adversary who impersonates a node cannot
forge a transfer or a block — what it gets is the ability to be believed about
*who is speaking*: feed a peer a selective view, get other peers banned by
gossiping invalid messages in their name, eclipse a validator. Real, bounded,
and not theft.

**The fix.** `SigningKeys` already existed for accounts; the node identity now
uses it. `P2PEnvelope` gained `node_pq_public_key` and `pq_signature` (both
`#[serde(default)]`, so an older peer's envelope still parses), `signed()`
takes `&SigningKeys`, and `verify_identity()` dispatches on the address
scheme: an `hkq…` node id must satisfy `hybrid::verify_hybrid`, an `hkm…` one
must carry **no** post-quantum fields at all, and an id in neither form is
refused. Without that last rule a hybrid envelope could be downgraded to a
classical one by stripping two fields. The node identity defaults to the
validator's own keys, so a hybrid validator gets a hybrid node identity with
no extra configuration.

Beyond the fix: a node on a network whose state has `require_hybrid_signatures`
**refuses to start** with a classical identity, rather than warning. The posture
is read off the loaded chain, not the environment, so a node that fast-synced
from a checkpoint is held to the network it actually joined.

One ordering bug was introduced and caught by the tests: `node_id` is part of
the signed digest, and the first version of `signed()` computed the digest
before assigning it, so every envelope failed its own verification.

**Regression tests:** `signed_envelope_roundtrips_and_binds_identity`
(`src/p2p/protocol.rs`), `a_hybrid_validators_node_identity_is_hybrid_and_not_its_seed`
and `a_classical_validators_node_identity_is_classical` (`src/p2p/service.rs`).

**Verified live:** on a `GENESIS_REQUIRE_HYBRID=1` network, a classical
`NODE_PRIVATE_KEY` exits 1 with the remedy; with `NODE_HYBRID=1` the node
reports a quantum-ready identity and produces blocks carrying a 3,309-byte
ML-DSA-65 signature, and a correctly signed classical transfer is refused.

---

## 23. A dead session-auth subsystem could mint bearer sessions for classical accounts — **Medium**

`src/auth/` held a login flow nothing used: `POST /auth/nonce`,
`POST /auth/verify`, `DELETE /auth/logout`, plus a JWT middleware wired to no
route and reading an undocumented `HIKMALAYER_JWT_SECRET`. The dashboard had
client functions for all three endpoints and called none of them.

What made it worth removing rather than leaving:

* `/auth/verify` was **ECDSA-only**. An `hkq…` account could not authenticate
  at all, and a quantum adversary holding a classical account's recovered key
  could mint a session for it — the exact property the rest of the system was
  rebuilt to deny.
* `logout` returned `{"status":"success"}` **without revoking anything**. Its
  own comment said so.
* Sessions and nonces accumulated in unbounded `HashMap`s with no expiry.
* The JWT middleware returned 500 when `HIKMALAYER_JWT_SECRET` was unset, so
  wiring it to a route later would have failed open on configuration rather
  than closed.

**The fix:** deleted — `middleware.rs`, `routes.rs`, `signature.rs`, the
`AuthManager` session store, its field on `AppState`, the three dashboard
client functions, the `jsonwebtoken` dependency and the compose variable.
`src/auth/token.rs` stays: those are the operator bearer tokens that gate
admin and peer endpoints, which are live and documented.

Account authority on this chain is per-transaction and scheme-aware, never a
bearer session. Nothing replaces this subsystem because nothing needed it.

---

## 24. A quantum-ready genesis could start a chain with no validator, silently — **Medium**

Found by writing the check script for finding 21's startup refusals, and worth
recording for how it was found as much as for what it was.

Genesis seating declines to seat a `hkq…` treasury whose
`GENESIS_VALIDATOR_PQ_PUBLIC_KEY` is missing or belongs to a different address.
That is correct: seating it would create a quantum-ready account whose stake
and blocks were protected by ECDSA alone. The code says so, and calls the
outcome *loud* — "the chain produces no blocks until somebody stakes properly".

It is not loud, and "until somebody stakes properly" cannot happen. With no
seated validator there is no leader, so no block is produced; a Stake
transaction needs a block producer to include it, so no stake can ever be
registered. The chain is **permanently unable to make progress**, and the node
starts, binds its port, serves its API and reports healthy. A misconfiguration
that bricks a network and announces nothing is worse than one that refuses to
start.

**The fix** is one check, placed on the built chain rather than on the inputs
so it holds for every reason seating can decline, including ones added later:

```rust
if chain.state.stakers.is_empty() {
    return Err(/* … with the likely cause and how to check it */);
}
```

**Regression test:** `a_genesis_that_seats_no_validator_is_refused`
(`src/blockchain/genesis.rs`), which covers a missing ML-DSA key and one
belonging to another address, and asserts the correct key still resolves. It
fails with the check removed.

**How it was found, and a second mistake.** The first version of
`ops/posture_check.sh` reported this configuration as *refused*. It was wrong
twice: it treated `timeout`'s exit 124 — a node that started and kept serving —
as a non-zero exit and therefore a refusal, and it matched the needle
`quantum-ready`, which also appears in the banner a **healthy** node prints at
startup. Two independent errors that cancelled into a green check over a
genuinely broken configuration.

That is finding 17's lesson again, in a new costume: a check that passes for
the wrong reason measures nothing. The script now requires a non-zero exit that
is *not* the timeout, and needles that cannot appear on a healthy start. It was
then verified by removing the fix and confirming the script reports the failure
— which is the only evidence that a check works.

---

## 25. None of findings 14–24 were ever deployed — mainnet runs a divergent branch — **Critical**

Every finding above is written as fixed, with a regression test. All of that is
true of this repository's `main`. **None of it was true of the running chain.**

`hikmalayer-mainnet` serves from `node.hikmalayer.com`, past 63,000 blocks. It
runs `feat/tokenomics-founder-ecosystem-split`, a branch that diverged from
`main` at `38333fd` and was never merged — 19 commits one way, 10 the other.
Three pieces of evidence, none of which requires access to the server:

- the live state carries `protocol_treasury`, `founder_mined` and
  `ecosystem_mined`, three fields that exist nowhere in `main`;
- `GET /version` answers **404**, because build provenance landed only on
  `main`;
- that branch still contains `PQ_SEED_DOMAIN = b"hikmalayer-pq-key-v1"` and no
  `kdf.rs`.

That last point is the serious one. **Finding 14 — the Critical flaw the
project owner found, where an account's ML-DSA key is computable from its
published secp256k1 key — is live on mainnet.** It is *latent*, not
exploitable: `require_hybrid_signatures` is `false` and the chain has **zero**
`hkq…` accounts, so nothing currently relies on the hybrid scheme. It becomes
real when someone creates and funds a quantum-ready account with a client that
still has the old derivation. Keys are derived client-side, so that means the
live **dashboard**, and rebuilding it closes the exposure without touching a
node; the current CLI and SDKs are already safe against the running node.

Finding 23's session-auth subsystem is also still routed and publicly
reachable on mainnet (`/auth/nonce`, `/auth/verify`, `/auth/logout` all
answer).

**Why this is recorded as Critical rather than as a process note.** Findings 1
through 24 were found by reading code, and finding 18 was specifically about a
node being unable to report which commit it was built from. The lesson of 18
was "a green CI run is not evidence that the process serving traffic was built
from that commit". That lesson was written down, and then the same assumption
was made one level up: an earlier revision of `mainnet_readiness.md` asserted
that **nothing was deployed at all**, inferred from the repository having no
deployment pipeline. A repository without a pipeline says nothing about whether
somebody deployed by hand. The security work was believed live for three months
because nobody asked the chain.

Asking costs one request. `GET /version` now exists for exactly this, and on
mainnet its 404 was itself the answer.

**The fix** is the merge commit that brings the two lineages together, keeping
the tokenomics work whole and adding every security fix to it. It is **not yet
deployed**, so this finding stays open until `GET /version` on
`node.hikmalayer.com` reports a commit containing `kdf.rs` — a new genesis is
additionally required for the quantum posture, because
`require_hybrid_signatures` is baked into the genesis state root.

---

## 26. The Ecosystem/Protocol treasury sat outside the quantum posture — **Medium**

Found while merging. The tokenomics lineage introduced a second protocol-owned
account, `GENESIS_PROTOCOL_TREASURY`, which receives half of every block reward
for the life of the chain. Finding 21 had established that a quantum-ready
network must not be led by a classical validator, and finding 24 that it must
not start with none — but both predate this account, so nothing checked it.

It is a worse case than an ordinary account, for a reason specific to it: a
user can migrate with `hikma-wallet migrate`, but **nothing can sign for a
protocol-owned address**, so it can never migrate. A classical protocol
treasury on a `GENESIS_REQUIRE_HYBRID` network would therefore accumulate the
second-largest balance on the chain, permanently, behind ECDSA alone — on a
network whose entire premise is that it admits nothing classical.

**Fix:** `genesis::resolve` refuses a classical `GENESIS_PROTOCOL_TREASURY`
when `require_hybrid` is set. Absent or empty remains valid — that is the
pre-split chain, where the founder treasury takes the whole reward and there is
no second account to protect.

**Regression test:** `requiring_hybrid_with_a_classical_protocol_treasury_is_refused`
(`src/blockchain/genesis.rs`), covering classical (refused), hybrid (accepted),
absent and empty (both accepted). `ops/posture_check.sh` asserts the startup
refusal.

---

## 27. A genesis bond underflowed when a protocol treasury was configured — **Medium**

Also found while merging, by a test that had nothing to do with it:

```rust
let stake = GENESIS_VALIDATOR_STAKE.min(initial_supply);   // clamped to the SUPPLY
let treasury_balance = state.balances.get_mut(treasury_address).unwrap();
*treasury_balance -= stake;                                 // taken from the FOUNDER's share
```

With a protocol treasury configured the founder holds only two thirds of the
supply, so any network whose `GENESIS_VALIDATOR_STAKE` fell between the
founder's share and the total underflowed — a panic at genesis in debug, and in
release too, since `overflow-checks` is on. The chain would not start, before a
single block existed.

Mainnet's 15B supply hides it completely (the founder's 10B dwarfs the 1M
bond). Any smaller network — a testnet, a dev chain, a reviewer's fixture —
hits it. That is the shape worth noticing: a bug invisible at production scale
and fatal at every smaller one, so the configuration most people would try
first is the one that fails.

**Fix:** clamp the bond to the balance it is actually taken from, which is
correct for any split ratio:

```rust
let treasury_balance = state.balances.get_mut(treasury_address).unwrap();
let stake = GENESIS_VALIDATOR_STAKE.min(*treasury_balance);
```

**Regression test:**
`a_genesis_bond_is_clamped_to_the_founders_share_not_the_supply`, which picks a
supply inside the failing window, asserts resolution succeeds, and checks
supply conservation. Verified to panic with the fix removed.

---

## Reported and withdrawn: the mempool does enforce the posture

The same audit initially reported that the mempool accepted transactions that
could never execute, on the grounds that admission runs only the stateless
`verify_for_block` while `verify_signature_policy` lives in `apply_verified`.

**That was wrong.** `queue_transaction` projects the pending state and calls
`apply_verified` against it, so the posture — and the network scope, and
balances — are all enforced at admission. The finding is withdrawn. It is
recorded here because an audit that only ever confirms its own hypotheses is
not measuring anything either.

---

## What was checked and found sound

**Authorization.** The public key in a transaction must derive to the sender's
address (`verify_sender_signature`), so a signature cannot authorize an
account it does not control. Substituting either field invalidates the
signature. Verified by `cannot_spend_from_an_account_you_do_not_control` and
`cannot_substitute_a_public_key_for_another_account`.

**Replay.** Nonces are strictly sequential per account — no reuse, no skipping
ahead to reserve a slot. Each transaction type has its own message prefix, so
a transfer signature cannot authorize a stake.

**AMM.** The constant product never shrinks across a swap (the 0.30% fee stays
in the pool, accruing to LPs — measured at +0.0074% over the demo's trades).
LP shares cannot be burned by an account that does not hold them.
`MINIMUM_LIQUIDITY` keeps `total_shares` above zero permanently, so the
first-depositor share-inflation attack stays closed.

**Economics.** Supply is conserved across ordinary activity. Stake below the
validator minimum cannot join the set. Withdrawing more stake than is bonded
fails. Vested funds are not spendable before the cliff.

**Determinism.** The state root commits to every base unit — a one-unit
transfer changes it — and identical histories produce identical roots.

---

## Residual risks

These are properties of the design, not defects, and are stated so nobody is
surprised by them.

- **No independent audit.** Everything here was found by the same people who
  wrote the code. An external review is the obvious next step, and the
  adversarial suite is a starting point for one, not a replacement.
- **Permissioned launch posture.** `GENESIS_VALIDATOR_ALLOWLIST` gates who may
  join the validator set. Opening it is a governance decision with real
  security consequences — a small permissionless validator set is cheap to
  outvote.
- **Wallet keys.** The extension holds keys in the extension's own context,
  which stops a website (or an XSS in one) reading them. It does not stop
  malware on the device. Treasury and validator keys belong offline.
- **No seed phrase.** Each account is an independent key; each needs its own
  backup. HD derivation from one recovery phrase is not implemented.
- **Extension not published or externally reviewed.** It is the piece users
  trust with their keys and should be reviewed before it ships.
- **Admin endpoints are token-gated, not signature-gated.** Anyone holding
  `ADMIN_TOKEN` can drive them. Treat it as a production secret.
- **Quantum: hybrid accounts are opt-in per network.** `hkq…` accounts require
  an ML-DSA-65 signature alongside the ECDSA one, on transactions, staking,
  unbonding, block production and P2P gossip — see
  [quantum_readiness.md](quantum_readiness.md). A network launched with
  `GENESIS_REQUIRE_HYBRID=1` admits nothing else: the genesis treasury, every
  validator, every sender and the node's own identity must be `hkq…`, and the
  rules are in the state machine, baked into the genesis state root. On a
  network *without* the flag, classical `hkm…` accounts keep the old exposure
  deliberately — a 40× signature-size increase is not a defensible default —
  and a holder upgrades with `hikma-wallet migrate`, an ordinary transfer to a
  new `hkq…` address. Nothing on-chain forces that upgrade.

The three items below are the quantum gaps that remain **open by design**.
They are stated with their bounds because "fully quantum-proof" is not a thing
a chain can claim while any of them is true.

- **The VRF is classical, and no standardised replacement exists.** Leader
  election uses sr25519. A quantum adversary recovers a validator's VRF secret
  from its published key and can then *predict* its slots in advance — useful
  for targeting it with a denial-of-service at exactly the wrong moment. It
  cannot steal the slot: on a `GENESIS_REQUIRE_HYBRID=1` network the block
  must also carry a valid ML-DSA-65 signature from the registered producer, so
  the blast radius is bounded to prediction, not forgery. This is **not fixable
  today**: there is no standardised post-quantum VRF, and the obvious
  substitute — hashing an ML-DSA signature — is *not* a VRF, because ML-DSA
  admits many valid signatures per message, so a producer could grind its own
  output. The honest options are a hash-based VRF construction once one is
  standardised, or dropping VRF leader election for a committee scheme.
- **Beacon entropy can be biased by withholding.** `next_randomness =
  SHA256(parent_randomness ‖ vrf_output)`. A selected leader sees its own
  `vrf_output` before publishing, so it can compute the next beacon value and
  decline to produce when that value disfavours it, taking the timeout path
  instead. The bias is one bit of choice per slot that leader controls — it
  chooses between exactly two futures (publish, or let the slot lapse) and
  pays a forfeited block reward for the second. A coalition holding a fraction
  *f* of stake gets roughly *f* such choices per *n* slots, which shifts the
  distribution of future leaders slightly in its favour; it does not let it
  choose a leader. Fixing it properly needs multi-party randomness
  (commit-reveal across the validator set) or a verifiable delay function, not
  a different hash. Neither is a small change, and neither is in this release.
- **Addresses are 160-bit.** `hkm…`/`hkq…` are 20-byte digests. Grover's
  algorithm reduces a second-preimage search from 2¹⁶⁰ to about 2⁸⁰ *sequential*
  oracle queries, which is not a practical attack — Grover does not parallelise
  usefully, so 2⁸⁰ sequential steps is far beyond any projected machine — but
  it is a 2⁸⁰ margin where the signature schemes above it now target 2¹²⁸. The
  recommendation is 256-bit addresses, and the reason it is a recommendation
  and not a change here is that it rewrites every address in the system,
  including ones already in use. It is cheap before launch and expensive after,
  so it is a decision to make deliberately rather than a defect to patch
  quietly.

---

## Reproducing

Nine of the twenty-seven findings (8, 9, 11, 12, 13, 15, 16, 17 and 18) were
introduced or exposed by fixing the others. That is normal, and it is why the fixes were reviewed as
carefully as the original code: a fix that looks right from the entry point
everyone reads can still miss the path that matters.

Findings 11 and 13 are worth naming for that reason. The hybrid scheme was
correct on the path everybody looks at — a transfer — and wrong on the two
paths that hold the most value: unbonding a validator's stake, and producing
blocks in its name. A quantum adversary could not have taken a hybrid
account's balance, but could have taken its entire stake. "The signature check
is right" is not the same claim as "every place a key authorizes something
checks the right signature", and only the second one is worth anything.

Finding 14 is the one to read twice. It was not a missed edge case: the
scheme's central claim was false, the code implementing it was straightforward
and looked right, and a suite with five dedicated tests for that exact threat
was entirely green. What saved it was a human reading the derivation and asking
what the attacker would actually do. The lesson is narrow and worth stating:
a test that models a *convenient* attacker measures nothing. Before trusting
one, check that it fails when the property it names is removed.

```bash
cargo test --test security             # adversarial suite (43), debug
cargo test --release --test security   # and in the profile validators run
cargo test                             # full suite (180 unit tests)
cargo clippy --all-targets -- -D warnings   # clean
cargo fmt --all -- --check             # clean

cd sdk && node --test test/*.test.mjs  # 60 offline, incl. Rust↔JS byte parity
cd dashboard && npm test               # 27 wallet-crypto tests
cd python-sdk && pytest -q             # 173 — needs cryptography>=46, or the
                                       # ML-DSA half silently skips (CI asserts it)

ops/posture_check.sh                   # startup refusals (needs --release)
ops/devnet.sh &                        # a live chain
node examples/token-launch/launch.mjs  # end-to-end application, 16/16 checks
cd sdk && HIKMALAYER_ADMIN_TOKEN=devadmin npm run test:integration   # 21 live
```

# Key Management

Every key Hikmalayer uses, where it belongs, and what happens if it is lost.

**One rule underpins the rest: the node never accepts a private key.** There is
no endpoint that takes one, for any purpose. Signing happens in a wallet, in
the browser extension, or in the offline `hikma-wallet` CLI, and only the
signature is submitted.

---

## 1. The keys

| Key | What it controls | Where it belongs |
|---|---|---|
| **Account private key** (32 bytes, secp256k1) | One classical `hkm…` account | Wallet extension for everyday use; offline CLI for anything large |
| **Hybrid master seed** (32 bytes, *not* a key) | One quantum-ready `hkq…` account — and, in a wallet, its classical account too | Same places. A separate secret from any classical private key |
| **ML-DSA-65 key** | The post-quantum half of a `hkq…` account | **Derived** from the master seed — not stored separately, not backed up separately |
| **VRF key** (sr25519) | A validator's leader-election identity | Derived from the account's secret; registered on chain when staking |
| **Node key** | A node's P2P identity (`node_id`), which signs every gossip envelope | Node environment (`NODE_PRIVATE_KEY`, plus `NODE_HYBRID=1` when that secret is a master seed). Defaults to the validator's own keys, so a hybrid validator's node identity is quantum-ready with no extra configuration |
| **Admin / P2P tokens** | Faucet, mining, difficulty, governance; peer endpoints | Node environment / secret manager. Bearer credentials, **not** signatures |

### One secret per account, and why there are two kinds

A classical account's secret **is** its secp256k1 private key, as on any
chain:

```
private key ──┬─► secp256k1 public key ──► hkm… address
              └─► sr25519 VRF key       ──► validator identity
```

A quantum-ready account's secret is a **master seed**, which is deliberately
*not* a private key. Every key is a separate HKDF-SHA256 label over it:

```
master seed ──┬─► HKDF "…/secp256k1"   ─► secp256k1 key ─┐
              ├─► HKDF "…/ml-dsa-65"   ─► ML-DSA-65 key ─┴─► hkq… address
              └─► HKDF "…/sr25519-vrf" ─► VRF key          (validators)
```

**This distinction is load-bearing, not bookkeeping.** A classical account
publishes its secp256k1 public key the first time it spends. An adversary
running Shor's algorithm recovers that private key. If that same value were
also a hybrid master seed, recovering it would yield the ML-DSA key too and
the quantum-ready account would fall with the classical one — which is
exactly the flaw recorded as finding 14 in
[`security_assessment.md`](./security_assessment.md). Because every key is an
HKDF output, recovering one reveals nothing about the seed and nothing about
the others.

Two rules follow:

1. **Never use one 32-byte value as both a private key and a master seed.**
   `keygen` gives you two independent secrets so this does not happen by
   accident, and a wallet records which kind each vault holds.
2. **One backup still covers two accounts** — but only in a wallet that holds
   a master seed, where *both* the classical and the quantum-ready account
   use HKDF-derived keys. A wallet holding an imported private key has the
   classical account only, and says so.

```bash
hikma-wallet keygen                      # two independent secrets, one per scheme
hikma-wallet identity <secret_hex>       # the account under each reading
```

**There is no seed phrase and no HD derivation.** Each account is an
independent key and each needs its own backup. This is a real usability cost
and it is stated rather than glossed.

---

## 2. Which key goes where

| Use | Where it belongs |
|---|---|
| Everyday spending, DEX trading | **Browser extension** — the key lives in the extension's own context, where a website (or an XSS in one) cannot read it |
| Convenience in a dashboard session | In-page wallet — hardened, but the key is in the page while unlocked |
| Treasury, genesis, large holdings | **Offline `hikma-wallet` CLI only**, on a machine that does not browse the web |
| Validator block signing | Node environment (`VALIDATOR_PRIVATE_KEY`, plus `VALIDATOR_HYBRID=1` when that secret is a master seed), ideally an HSM or remote signer |
| Node P2P identity | Node environment. Leave `NODE_PRIVATE_KEY` unset on a validator and it inherits the validator keys, which is the right default. Only set it to give the node a *separate* identity, and then add `NODE_HYBRID=1` if that secret is a master seed |

### The hybrid-validator constraint

A `hkq…` validator signs blocks with **both** schemes. Its ML-DSA key derives
from the same master seed, so there is still one thing to protect — but a
remote signer or HSM has to be able to produce ML-DSA-65 signatures, and most
cannot today. Until that changes, a hybrid validator's signing key is a software key
on the node. That is a genuine limitation of deploying post-quantum signatures
in 2026, not a design choice, and it should factor into whether a given
validator runs classical or hybrid.

---

## 3. Storage at rest

**Browser wallet and extension:**

- Generated with the platform CSPRNG, in the browser. Never transmitted to a
  node, never placed in a URL, never logged.
- Persisted **only** as AES-256-GCM ciphertext under a key derived from the
  user's password with PBKDF2-SHA256 at 310,000 iterations (OWASP guidance).
  Without the password the stored blob is useless.
- While unlocked, the key is **not** held as a string. It is encrypted under a
  per-session, **non-extractable** WebCrypto key and decrypted into a
  short-lived buffer only for the instant of signing, then zeroized. JavaScript
  strings cannot be wiped, so the runtime path never creates one.
- Wiped on lock, on inactivity timeout (15 minutes), and on tab close.
- Export requires the password again.
- A multi-account keyring encrypts all keys together under one password, with
  public-only metadata alongside so the UI can list accounts while locked. The
  decrypted keys are checked against that metadata, so tampering with it cannot
  make the UI show — or sign for — the wrong address.

**Node:**

- `VALIDATOR_PRIVATE_KEY` from the environment. Use a secret manager; do not
  bake it into an image or a shell history.
- State is written atomically (temp file + rename), so a crash mid-write cannot
  corrupt it.

---

## 4. Rotation

**Bearer tokens** rotate without downtime:

```bash
ADMIN_TOKEN_CURRENT=<new>   ADMIN_TOKEN_PREVIOUS=<old>
P2P_TOKEN_CURRENT=<new>     P2P_TOKEN_PREVIOUS=<old>
```

Both values are accepted during the overlap, and comparison is constant-time.
Optionally, `mint_token` issues HMAC-signed, self-expiring, scope-bound tokens
verified statelessly and fail-closed.

**Validator keys** do not rotate in place: the address *is* the key. Rotating
means unbonding the old validator and staking a new one, which is a
governance-visible action by design — a key that could be swapped silently
would be a key an attacker could swap silently.

**Account keys** likewise. Moving to a new key means transferring the balance.

**Upgrading a classical account to quantum-ready** is that same transfer, and
`hikma-wallet migrate <amount> <nonce> <classical_private_key>` emits it: it
generates an independent master seed, prints it once, and signs the transfer
with the **old** key. It refuses to accept the classical private key as the
seed, because the old account's public key is already published and Shor turns
it back into those 32 bytes — which would hand over the new account's ML-DSA
key as well. No protocol migration exists or is needed: the chain checks an
address against the keys a transaction carries, so a `hkq…` address is just an
address. A validator must additionally re-stake under the new address
(see [`validator_lifecycle.md`](validator_lifecycle.md) §7), and until the
transfer is final the balance is still protected by secp256k1 alone.

---

## 5. Loss and compromise

| Event | Consequence |
|---|---|
| Account key lost | Funds are unrecoverable. There is no recovery mechanism, and any that existed would be an attack surface |
| Account key stolen | The classical `hkm…` account is gone immediately; the `hkq…` account is gone too — hybrid defends against *cryptanalysis*, not theft |
| Password lost, ciphertext held | Unrecoverable. Export the key while you still can |
| Validator key stolen | The thief can sign blocks and unbond stake. Equivocation is slashable, which limits but does not undo the damage |
| Admin token leaked | The holder can drive faucet, mining, difficulty and governance endpoints. Rotate immediately |

**What hybrid does and does not do.** A `hkq…` account survives an attacker who
has broken secp256k1 and holds the *derived* classical private key, because
ML-DSA is still required. It does not survive an attacker who has the **master
secret**, because both keys derive from it. Hybrid is protection against a
future cryptanalytic break, not against key theft.

---

## 6. Operator checklist

- [ ] No key in a container image, a repository, or shell history
- [ ] `ADMIN_TOKEN` and `P2P_TOKEN` set — an unset token **disables** the
      endpoint rather than opening it, so verify the ones you need are set
- [ ] Treasury and genesis keys generated and kept offline
- [ ] `GENESIS_VALIDATOR_PQ_PUBLIC_KEY` set, and belonging to that address, if
      the genesis treasury is a `hkq…` address. Otherwise it is not seated as a
      validator, and the node now **refuses to start** — a genesis that seats
      nobody is a chain that can never produce a block and can never be
      repaired by staking later, since there would be no leader to include the
      stake. Check the value against `hikma-wallet identity`
- [ ] On a `GENESIS_REQUIRE_HYBRID=1` network: the genesis treasury is `hkq…`,
      and the node identity is quantum-ready (inherited from a hybrid
      validator key, or `NODE_HYBRID=1`). Each of these refusals is asserted by
      `ops/posture_check.sh`, which runs in CI — run it against your own build
      before a launch
- [ ] Backups of every account key tested by restoring one, not assumed
- [ ] Rotation procedure exercised before it is needed

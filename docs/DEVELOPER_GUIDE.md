# Hikma Layer — Developer Integration Guide

**Status: mainnet, unaudited, early-stage.** Confirm current network status before building anything that touches real value.

## 1. What you're connecting to

| | |
|---|---|
| Node URL | `https://node.hikmalayer.com` |
| Dashboard | `https://dashboard.hikmalayer.com` |
| Chain ID | `hikmalayer-mainnet` |
| Block time | ~2 minutes |
| Consensus | Hybrid PoS + PoW — stake decides who may propose a block; a small proof of work seals it |

The `chain_id` above is part of every message you sign. A transaction signed for any other network, including a local devnet, is rejected by design, so signatures can never be replayed across networks.

## 2. Account model

Account-based, not UTXO. Every account has a balance and a strictly-increasing nonce; there is no unspent-output set to manage.

| Address format | Signing | Notes |
|---|---|---|
| `hkm...` | secp256k1 (ECDSA) | Standard account, same curve as Bitcoin/Ethereum |
| `hkq...` | secp256k1 + ML-DSA-65 | Hybrid, quantum-ready account. Both signatures must verify; the address itself commits to both public keys |

Build the CLI wallet from the repository root, then generate keys:

```bash
cargo build --release
./target/release/hikma-wallet keygen
```

This prints **two separate secrets** (keep both offline): a `private_key` for a classical `hkm…` account, and a `master_seed` for a quantum-ready `hkq…` account. To sign for the `hkq…` account, set `HIKMALAYER_HYBRID=1` and pass the `master_seed`. Never use the private key as a master seed: its public key is published when you spend, so the quantum-ready account would be no safer than the classical one.

## 3. Constructing and sending a transaction

Using JavaScript or Python? The [JavaScript SDK](../sdk/README.md) and [Python SDK](../python-sdk/README.md) do all of this for you. The steps below show what happens underneath. They need `curl` and `jq`, and run in order from the repository root.

Practise on a local devnet, which has a faucet and mines a block every 5 seconds. Start it in another terminal with `ops/devnet.sh`, then:

```bash
NODE=http://127.0.0.1:3000
export HIKMALAYER_CHAIN_ID=hikmalayer-devnet
WALLET=./target/release/hikma-wallet
field() { awk -v name="$1:" '$1 == name { print $2; exit }'; }
```

For mainnet, set `NODE=https://node.hikmalayer.com` and `HIKMALAYER_CHAIN_ID=hikmalayer-mainnet`, and use your own funded account instead of this throwaway one:

```bash
KEYS=$($WALLET keygen)
FROM=$(echo "$KEYS" | field address)
PRIVATE_KEY=$(echo "$KEYS" | field private_key)
TO=$($WALLET keygen | field address)

# Devnet only: fund the new account, then wait for the next block.
curl -s -X POST "$NODE/tokens/faucet" \
  -H 'content-type: application/json' -H 'x-admin-token: devadmin' \
  -d "{\"to\":\"$FROM\",\"amount\":100000000}"
sleep 12
```

**1. Fetch the nonce to sign with.**

```bash
curl -s "$NODE/tokens/nonce/$FROM"
NONCE=$(curl -s "$NODE/tokens/nonce/$FROM" | jq .next_nonce)
```

```json
{ "account": "hkm…", "next_nonce": 1, "base_fee": 1000 }
```

Use `next_nonce` exactly as returned. It already counts your queued transactions, so you can send several without waiting for each to be mined. `base_fee` is charged on top of the amount.

**2. Sign locally.** Nothing is sent to the node here, and the private key never leaves your machine.

```bash
AMOUNT=1000000   # base units: 1 HKM = 1,000,000
SIGNED=$($WALLET sign-transfer "$FROM" "$TO" "$AMOUNT" "$NONCE" "$PRIVATE_KEY")
```

The signed message is `<chain_id>:hikmalayer-transfer:<from>:<to>:<amount>:<nonce>`. If you forget to set `HIKMALAYER_CHAIN_ID`, the wallet signs for a development network and the node answers "signature verification failed".

**3. Build the request.**

```bash
BODY=$(jq -n --arg from "$FROM" --arg to "$TO" --arg amount "$AMOUNT" --argjson nonce "$NONCE" \
  --arg public_key "$(echo "$SIGNED" | field public_key)" \
  --arg signature "$(echo "$SIGNED" | field signature)" \
  '{from: $from, to: $to, amount: $amount, nonce: $nonce, public_key: $public_key, signature: $signature}')
```

Send amounts as strings. Plain numbers also work, but JavaScript silently rounds integers above 2^53 (about 9 billion HKM).

**4. Submit it.**

```bash
curl -s -X POST "$NODE/tokens/transfer" -H 'content-type: application/json' -d "$BODY"
```

```json
{ "status": "success", "message": "Transfer of 1000000 from hkm… to hkm… queued; it executes when mined into a block" }
```

**5. Check `status`, not the HTTP code.** A rejected transaction also comes back as HTTP 200, with the reason in `message`:

```json
{ "status": "error", "message": "Transaction not applicable: Invalid nonce for hkm…: expected 2, got 1" }
```

Only a malformed request, such as a missing field, returns an HTTP error (422). "Success" means queued, not mined; see §5.

### From a quantum-ready account

An `hkq…` account signs with its `master_seed`, and the request carries two extra fields:

```bash
HQ_SEED=$(echo "$KEYS" | field master_seed)
HQ_FROM=$(echo "$KEYS" | field hybrid_address)

# Devnet only: fund it.
curl -s -X POST "$NODE/tokens/faucet" \
  -H 'content-type: application/json' -H 'x-admin-token: devadmin' \
  -d "{\"to\":\"$HQ_FROM\",\"amount\":100000000}"
sleep 12

HQ_NONCE=$(curl -s "$NODE/tokens/nonce/$HQ_FROM" | jq .next_nonce)
HQ_SIGNED=$(HIKMALAYER_HYBRID=1 $WALLET sign-transfer "$HQ_FROM" "$TO" "$AMOUNT" "$HQ_NONCE" "$HQ_SEED")

jq -n --arg from "$HQ_FROM" --arg to "$TO" --arg amount "$AMOUNT" --argjson nonce "$HQ_NONCE" \
  --arg public_key "$(echo "$HQ_SIGNED" | field public_key)" \
  --arg signature "$(echo "$HQ_SIGNED" | field signature)" \
  --arg pq_public_key "$(echo "$HQ_SIGNED" | field pq_public_key)" \
  --arg pq_signature "$(echo "$HQ_SIGNED" | field pq_signature)" \
  '{from: $from, to: $to, amount: $amount, nonce: $nonce, public_key: $public_key, signature: $signature,
    pq_public_key: $pq_public_key, pq_signature: $pq_signature}' \
  | curl -s -X POST "$NODE/tokens/transfer" -H 'content-type: application/json' -d @-
```

## 4. Full endpoint reference

### Tokens & assets

| Endpoint | Purpose |
|---|---|
| `POST /tokens/transfer` | Send HKM |
| `GET /tokens/balance/{account}` | HKM balance |
| `GET /tokens/nonce/{account}` | Next nonce for signing, and the current base fee |
| `POST /assets/create` | Mint a new HTS token |
| `POST /assets/transfer` / `POST /assets/burn` | Move or destroy token units |
| `GET /assets` | List all HTS tokens (empty until one is minted) |

### DEX (native AMM)

| Endpoint | Purpose |
|---|---|
| `POST /dex/add` / `POST /dex/remove` | Add or remove liquidity |
| `POST /dex/swap` | Execute a swap |
| `GET /dex/pool/{token_id}` | Pool reserves, or `null` if there is no pool |
| `GET /dex/quote/{token_id}/{direction}/{amount_in}` | Exact quote before signing; `direction` is `hkm_to_token` or `token_to_hkm` |

### Staking, credentials, vesting, governance

| Endpoint | Purpose |
|---|---|
| `POST /staking/deposit` / `POST /staking/withdraw` | Stake or unstake HKM |
| `GET /staking/validators` | Current validator set |
| `POST /credentials/issue` / `POST /credentials/revoke` | Verifiable credentials — hash only, document stays private |
| `GET /credentials/{id}/proof` | Cryptographic proof of a credential |
| `GET /vesting/{address}` | Vesting schedule lookup |
| `GET /governance/config` | Current network parameters |

### Chain state

| Endpoint | Purpose |
|---|---|
| `GET /blockchain/stats` | Height, difficulty, validity, latest hash |
| `GET /blockchain/state` | Chain ID, state root, total supply |
| `GET /blockchain/validate` | Full chain validation, not just a cached flag |
| `GET /explorer/overview` | Same data, explorer-shaped |
| `GET /explorer/search/{query}` | Find a block by index or hash, or a *queued* transaction by ID or address. Mined transactions are not indexed |
| `GET /explorer/transactions/pending` | Queued transactions as JSON |
| `GET /version` | The commit the node was built from (404 on older builds) |

## 5. Confirming a transaction

There is no webhook or push notification, and the submit response does not include a transaction ID, so identify a transaction by its sender and nonce. Wait for it to leave the queue, then check that its nonce was used:

```bash
while curl -s "$NODE/explorer/transactions/pending" | jq -e --arg from "$FROM" --argjson nonce "$NONCE" \
  'any(.[]; .from == $from and .nonce == $nonce)' > /dev/null; do sleep 5; done

NEXT=$(curl -s "$NODE/tokens/nonce/$FROM" | jq .next_nonce)
if [ "${NEXT:-0}" -gt "$NONCE" ]; then echo "mined"; else echo "not mined: submit the same request again"; fi
```

Submitting the same request twice is safe: a nonce can be used only once, so it can never pay twice. If you sign from one account in several places at once, also check the recipient's balance, because another transaction may have used that nonce.

On mainnet, expect to wait about 2 minutes. For larger amounts, wait until the block is final: `finalized_height` in `GET /blockchain/stats` trails the newest block by 6, or roughly 12 minutes. A queued transaction never expires; if the network is quiet it simply waits.

## 6. What exists today vs. what doesn't

| Component | Status |
|---|---|
| Wallet, signing, transfers | Live and working |
| Native DEX / AMM logic | Live and working, but zero pools exist — nothing has been minted yet |
| HTS tokens | The system works; none have been created on mainnet yet |
| Staking | Live — three validators are staked. Only the bootnode's produces blocks, by design |
| Verifiable credentials | Live and demonstrated end to end |
| Fiat on-ramp | Does not exist. There is no way to buy HKM with fiat currency today |
| Price oracle | Does not exist. No fiat exchange rate is available anywhere in the system |

Build against what's real. On mainnet every DEX pool lookup currently returns `null` — that's accurate, not a bug.

## 7. Security notes

- Every transaction is scoped to `chain_id` — a signature made for a different network (a local testnet, for instance) is inert here
- Signatures are verified before any state is read — an invalid signature never touches account balances
- Hybrid (`hkq`) accounts require both signatures to verify independently; compromising one scheme alone is not sufficient to spend
- The network is not yet independently audited. Treat it accordingly for anything beyond testing

---

*Bestower Labs Limited — Confidential — Internal Use Only*

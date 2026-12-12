# Deploying to the three mainnet servers

For the live `hikmalayer-mainnet` estate: one **bootnode** (`node.hikmalayer.com`,
the only node currently producing blocks) and two **validator** hosts.

Run it in the order below. Everything here is a command you run on the servers;
it is deliberately not automated, because a wrong step takes the chain down and
there is no undo.

---

## 0. Before touching anything

**Genesis compatibility is already proven.** The merged tree reproduces
mainnet's genesis byte for byte:

```
state_root  2e76f58c941d9844e43e90a41bdf64cf2121a4351a396bc6a8bc462423185a7c
merkle_root 54d9293b066d9496fcf7dd6e93a6948f6b2b62ff0490540e1ac71cbd10d9bea9
```

That is the check that matters, because a node rebuilds chain state by
replaying from genesis: if the new binary computed a different genesis state
root, every node would fail replay and fall back to a fresh chain. It does not.

Re-prove it against the real data anyway, on each host, with the script that
exists for exactly this — it was written after two incidents on 16 September
2026 where a `ChainState` field change and a stricter validation rule were both
discovered by deploying straight to the live bootnode:

```bash
cargo build --release
ops/scripts/preflight-check.sh      # replays a COPY of the real state.json
```

Do not proceed on a host where that fails.

**Back up the chain**, on every host that has one:

```bash
sudo -u hikmalayer cp /home/hikmalayer/hikmalayer-core/data/state.json \
  /home/hikmalayer/state.json.$(date +%Y%m%d-%H%M%S).bak
```

Balances, stakes and nonces are *not* in that file — they are rebuilt from the
blocks. The blocks are what you cannot replace.

---

## 1. Order, and why

Roll the **validators first, bootnode last.**

The bootnode is the only host producing blocks, so restarting it halts the
chain for the length of the restart. The validators currently produce nothing,
so getting them wrong costs nothing. Prove the build on a host where a mistake
is free.

---

## 2. Each validator host

```bash
cd /home/hikmalayer/hikmalayer-core
sudo -u hikmalayer git fetch --all
sudo -u hikmalayer git log --oneline -1 origin/feat/tokenomics-founder-ecosystem-split
sudo -u hikmalayer git checkout <the commit you just read>     # pin a commit, never a branch

export HIKMALAYER_BUILD_COMMIT=$(git rev-parse HEAD)           # or /version reports "unknown"
docker compose -f ops/docker-compose.validator.yml up -d --build
```

Then fix the three things that stop a validator joining at all. Each was wrong
in the committed templates and is corrected in this release — check your real
`.env` against `ops/validator.env.example`:

1. **`BOOTNODES=https://node.hikmalayer.com`.** It was `https://hikmalayer.com`,
   which is the static marketing site and answers 404 to every `/p2p/*` path. A
   validator pointed there never syncs and never says why.
2. **The `GENESIS_*` block must be present and identical to the bootnode's.**
   With none set, the node builds the DEV genesis (`hikmalayer-dev`) and then
   correctly discards every mainnet peer as a different network — silently, as
   far as the operator can see.
3. **Install the miner unit.** Staking is not enough. A node produces only when
   something calls `POST /mine`, and nothing does so on a timer by itself:

```bash
sudo install -m 755 ops/systemd/hikmalayer-miner.sh /usr/local/bin/hikmalayer-miner.sh
sudo install -m 644 ops/systemd/hikmalayer-miner.service /etc/systemd/system/
echo 'MINER_PORT=3001' | sudo tee -a /home/hikmalayer/hikmalayer-core/.env
sudo systemctl daemon-reload && sudo systemctl enable --now hikmalayer-miner
```

**Verify before moving on:**

```bash
curl -s localhost:3001/version        | jq        # commit is yours, not "unknown"
curl -s localhost:3001/blockchain/state | jq      # chain_id hikmalayer-mainnet, height climbing toward the tip
curl -s localhost:3001/blockchain/stats | jq      # is_valid true
```

A validator that has joined reports the mainnet `chain_id` and a height that
climbs. One showing `hikmalayer-dev`, or a height stuck at 0, has not joined —
stop and fix the `.env` rather than continuing.

---

## 3. The bootnode, last

```bash
cd /home/hikmalayer/hikmalayer-core
sudo -u hikmalayer git fetch --all
sudo -u hikmalayer git checkout <the same commit>
ops/scripts/preflight-check.sh                                 # again, against this host's real state

export HIKMALAYER_BUILD_COMMIT=$(git rev-parse HEAD)
docker compose -f ops/docker-compose.bootnode.yml up -d --build
```

**Update the miner unit here too** — this is what takes block time from ~117.6s
back to the 15s target:

```bash
sudo install -m 755 ops/systemd/hikmalayer-miner.sh /usr/local/bin/hikmalayer-miner.sh
sudo systemctl restart hikmalayer-miner
```

**Verify:**

```bash
curl -s https://node.hikmalayer.com/version | jq            # commit is yours
curl -s https://node.hikmalayer.com/blockchain/stats | jq   # is_valid true, height climbing
curl -s https://node.hikmalayer.com/p2p/peers/scores -H "x-p2p-token: $P2P_TOKEN" | jq
```

Then watch two things for ten minutes:

- **Block interval** should fall to roughly 15s. Sample
  `/explorer/blocks?offset=0&limit=20` and difference the timestamps.
- **Producers should start rotating.** With three validators weighted 25/50/25,
  no single one should take every block. If the two validators still produce
  nothing, their miner units or their `.env` are the cause, not consensus —
  leader rotation was measured working, with the active validator round-0
  eligible for ~49.9% of heights.

---

## 4. Rollback

The previous commit still builds, and the chain replays from the blocks:

```bash
sudo -u hikmalayer git checkout <previous commit>
export HIKMALAYER_BUILD_COMMIT=$(git rev-parse HEAD)
docker compose -f ops/docker-compose.<role>.yml up -d --build
```

If a node ever does fall back to a fresh genesis, stop it immediately and
restore `state.json` from the backup rather than letting it gossip — do not let
a node with a one-block chain talk to the network.

---

## What this deployment does and does not achieve

**Does:** closes findings 15–24 and 26–27 on the running chain, fixes finding 14
for any account created from here on, removes the publicly routed session-auth
endpoints, restores the 15s block target, and makes `GET /version` answerable so
the next deploy can be verified rather than assumed.

**Does not:** make mainnet quantum-resistant. `require_hybrid_signatures` is
`false` in its genesis state root and its addresses are 160-bit; neither can
change on a running chain. A fully quantum-resistant Hikmalayer is a new
network with a new genesis — this build can launch one, and
`ops/posture_check.sh` asserts it refuses to start in a weaker posture than it
advertises.

**Still do not create a `hkq…` account on mainnet before this is deployed.** That
is the single action that turns the latent Critical into a live one.

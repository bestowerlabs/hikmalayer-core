# Deploying to the mainnet servers

One **bootnode** (`node.hikmalayer.com`, which also serves the dashboard) and
two **validators**. Needs shell access to each host as the user that owns the
checkout and can run `docker`.

> An earlier version of this file said to set `BLOCK_SECONDS=5` and to install
> the miner unit on the validators. **Do neither.** The bootnode-only, 117-second
> miner is what makes emission last ~15 years; see
> [`systemd/README.md`](systemd/README.md). Leave the miner unit as it is.

On every host, get the release first:

```bash
cd /home/hikmalayer/hikmalayer-core
git fetch origin && git checkout feat/tokenomics-founder-ecosystem-split && git pull --ff-only
```

## 1. Dashboard — on the bootnode, first

```bash
ops/deploy.sh dashboard
```

Do this one even if the rest waits. The live dashboard still derives
quantum-ready keys the vulnerable way (finding 14). This replaces only static
files and restarts Caddy once (a second or two) so browsers stop reusing the
old copy; the node itself is not restarted. Existing wallets keep their key and `hkm…`
address. Quantum-ready accounts made with the **old** dashboard should not be
funded; create a new wallet instead.

## 2. Each validator, then the bootnode

```bash
ops/deploy.sh node
```

The script builds while the old node keeps running, replays a copy of that
host's real chain with the new build, and only then switches. If the new node
does not serve the same chain and commit, it restores the previous image and
chain state. It refuses to run if the miner unit is on a validator or has a
different interval. Backups are left in `~/hikmalayer-backup-*`.

Validators go first because nothing depends on them; old and new nodes sync
with each other in both directions, so the hosts need not be done together.
Block production pauses only while the bootnode restarts.

If a validator is not following the chain, check `BOOTNODES` in its `.env`: it
must be `https://node.hikmalayer.com`, not `https://hikmalayer.com`, which is
the marketing site.

## 3. Check from anywhere

```bash
curl -s https://node.hikmalayer.com/version            # the commit you deployed
curl -s https://node.hikmalayer.com/blockchain/stats   # is_valid true, height still climbing
```

Blocks should still arrive about every two minutes, from the bootnode's
validator. Faster blocks mean the miner interval was changed: stop the miner.

## What this does not do

It does not make mainnet quantum-resistant. `require_hybrid_signatures` is off
in its genesis state root and addresses are 160-bit; both need a new genesis.

# Hikmalayer Deployment Guide (Beginner → Professional)

> **Goal:** Deploy Hikmalayer Core safely in a production-style environment with API, validators, monitoring, and dashboard explorer.

---

## 1) What you are deploying

A complete Hikmalayer stack includes:

- **Core blockchain nodes** (bootnode + validators + optional RPC/observer)
- **REST API** (served by each node process)
- **Dashboard explorer frontend** (`dashboard/`)
- **Monitoring stack** (Prometheus + Grafana)
- **Operational scripts** (`ops/`)

For local orchestration, this repository already provides `docker-compose.yml` and Prometheus configs under `ops/prometheus/`.

---

## 2) Minimum production-ready prerequisites

## Infrastructure

- Linux host(s), preferably Ubuntu 22.04+ (single host for staging, multi-host for production)
- 2+ vCPU, 4+ GB RAM per node (increase for real workloads)
- Public/static IP or internal load balancer for RPC/API nodes
- Persistent disk volume for node state backups

## Software

- Docker + Docker Compose (for containerized deployment)
- Rust toolchain (if running directly without Docker)
- Node.js 20+ and npm (for dashboard build)

## Security basics (must do)

- Set strong `P2P_TOKEN` and `ADMIN_TOKEN`
- Restrict public exposure of admin/governance endpoints
- Enable HTTPS/TLS at reverse proxy layer (Nginx/Traefik/Caddy)
- Use firewall rules to allow only required ports
- Rotate secrets periodically

---

## 3) Repository setup

```bash
git clone <your-fork-or-origin-url>
cd hikmalayer-core
```

Create environment values (do **not** commit secrets):

```bash
export P2P_TOKEN="replace-with-strong-random-token"
export ADMIN_TOKEN="replace-with-strong-random-token"
export RUST_LOG="info"
```

### Genesis parameters (a network's identity)

These are committed to by the genesis **state root**. Two nodes that disagree
on any of them are running different networks, and will neither sync nor accept
each other's transactions — which is the intended behaviour, not a bug. Fix
them before launch; they cannot be changed afterwards.

| Variable | Meaning |
|---|---|
| `GENESIS_CHAIN_ID` | The network's name. It is inside every signed message, so a testnet and a mainnet **must** differ — otherwise a transaction signed while testing replays against real funds |
| `GENESIS_TREASURY_ADDRESS` | Holds the initial supply; seated as the bootstrap validator when its keys are given |
| `GENESIS_VALIDATOR_PUBLIC_KEY` | The treasury's secp256k1 key, canonical uncompressed form |
| `GENESIS_VALIDATOR_VRF_PUBLIC_KEY` | The treasury's sr25519 VRF key |
| `GENESIS_VALIDATOR_PQ_PUBLIC_KEY` | **Required if the treasury address is `hkq…`.** Without a key that actually derives to that address, the treasury is *not seated as a validator at all* — and the node then **refuses to start**. Seating a quantum-ready validator whose stake and blocks were protected by ECDSA alone would be worse than halting; but a chain with no validator is worse still, because it can never produce a block and can never be repaired by staking later (there would be no leader to include the stake). Check the value with `hikma-wallet identity <master_seed>` |
| `GENESIS_PROTOCOL_TREASURY` | The Ecosystem/Protocol treasury. When set, the genesis allocation splits 2:1 (founder/protocol) and every block reward splits 50/50 between the two, each under its own 7.5B ceiling. **On a `GENESIS_REQUIRE_HYBRID` network it must be `hkq…`**: it accumulates the second-largest balance on the chain and can never migrate, because nothing can sign for a protocol-owned address. Unset keeps the pre-split behaviour, where the founder treasury takes the whole reward |
| `GENESIS_SUPPLY` | Initial supply in base units |
| `GENESIS_VALIDATOR_ALLOWLIST` | Comma-separated addresses permitted to *join* the validator set. Launch posture; existing validators may always top up |
| `GENESIS_REQUIRE_HYBRID` | `1` makes the network accept **only** quantum-ready (`hkq…`) senders **and validators**, and requires a quantum-ready node identity too. It needs a `hkq…` genesis treasury with a matching `GENESIS_VALIDATOR_PQ_PUBLIC_KEY`; with a classical treasury the node **refuses to start**, because the network would reject classical transactions while its own blocks were sealed with ECDSA alone. It cannot be used with the DEV genesis, whose treasury is classical. Decide before genesis — it cannot be turned on later without a new network |

Quantum posture is a launch decision with a real trade-off. Requiring hybrid
gives every account post-quantum protection from block 0; it also makes every
transaction ~40× larger (~5.4 KB vs ~130 bytes) and every signature ~11 ms
instead of under 1 ms, and it excludes any wallet that has not implemented
ML-DSA. Leaving it off makes hybrid opt-in per account, which is the default
and the recommended posture for a general-purpose network.

Note for validators: a `hkq…` validator's secret is a **master seed**, not a
secp256k1 private key — its secp256k1, ML-DSA-65 and VRF keys are each an HKDF
label over it, so recovering the published secp256k1 key does not reveal the
other two. Set `VALIDATOR_HYBRID=1` alongside `VALIDATOR_PRIVATE_KEY` so the
node derives the keys instead of using the seed directly; without it the node
reads the secret as a classical key, derives a different (classical) address,
and will refuse to seal blocks for a validator registered with a post-quantum
key. There is still one thing to protect — but most HSMs and remote signers
cannot produce ML-DSA-65 signatures today, so such a validator's key is a
software key. See `docs/key_management.md`.

### Node identity

| Variable | Meaning |
|---|---|
| `NODE_PRIVATE_KEY` | The node's P2P identity secret. **Leave it unset on a validator** and the identity is derived from the validator's own keys, which is the right default: a hybrid validator then gets a quantum-ready node identity automatically. Set it only to give the node a separate identity |
| `NODE_HYBRID` | `1` reads `NODE_PRIVATE_KEY` as a **master seed**, giving the node a `hkq…` identity whose envelopes carry both a secp256k1 and an ML-DSA-65 signature |
| `P2P_REQUIRE_IDENTITY` | `true` rejects unsigned envelopes |

The identity public key rides on every envelope the node gossips, so it is
published continuously — which makes it the last Shor-exposed key in the system
once accounts and block signing are hybrid. On a `GENESIS_REQUIRE_HYBRID=1`
network a classical node identity makes the node **exit 1** with the remedy
rather than run in a weaker posture than the network advertises. The posture is
read off the loaded chain, not the environment, so a node that fast-synced from
a checkpoint is held to the network it actually joined.

To be clear about what this does and does not protect: a node identity
authorizes no value. Blocks and transactions arriving over gossip are
re-verified on their own merits, so forging an identity buys impersonation — a
selective view, peers banned in your name, an eclipse — not theft.

### Verifying the posture before you launch

```bash
cargo build --release
ops/posture_check.sh     # asserts each refusal actually happens
```

This starts the real binary in throwaway directories and asserts that a
classical genesis treasury, a genesis that would seat no validator, and a
classical node identity are each refused with a non-zero exit. It runs in CI on
every change. Run it against your own build before a launch: these refusals are
the only thing standing between a misconfiguration and a network whose
protection is not what it advertises.

---

## 3b) Verifying what is actually running

A green CI run proves a commit builds and passes its tests. It is not
evidence that the process serving traffic was built from it. Treating one as
the other is how a security fix comes to be believed deployed when it is not.

Ask the node:

```bash
curl -s https://node.example.com/version
```

```json
{ "name": "hikmalayer", "version": "0.1.0",
  "commit": "09501a3c506b9e3a3696f786bdf841c49a70feef",
  "commit_is_exact": true, "built_at": "2026-11-30T21:28:43Z",
  "chain_id": "hikmalayer-mainnet" }
```

A deployment is verified when **all** of these hold:

1. `commit` equals the commit you intended to deploy;
2. `commit_is_exact` is `true` — `false` means either a modified build tree
   (`-dirty`) or no commit at all (`unknown`), and in both cases the commit
   string does not describe what is running;
3. `chain_id` is the network you meant. A node on the wrong network is as
   wrong as one on the wrong commit.

`unknown` usually means an image was built without the commit argument:

```bash
docker build --build-arg HIKMALAYER_BUILD_COMMIT=$(git rev-parse HEAD) .
```

`.dockerignore` excludes `.git/`, so the build inside an image cannot work
the commit out for itself. CI passes `github.sha` automatically and also tags
each image with it.

### The three-server mainnet rollout

For the live estate specifically — one bootnode and two validator hosts — follow
[`../ops/DEPLOY_RUNBOOK.md`](../ops/DEPLOY_RUNBOOK.md), which gives the order,
the pre-flight replay check, and the three configuration faults that currently
stop a validator joining at all. The rest of this section is the general case.

### There is no automatic deployment

Worth stating explicitly, because the repository can look as though there is.
Pushing to `main` runs CI and publishes `ghcr.io/<owner>/hikmalayer:latest`.
**Nothing deploys it.** There is no SSH step, no webhook, no Watchtower and no
server-side pull.

Note also that every compose file in this repository uses `build: .` — they
compile from the server's own source tree, so the published image is not
what a default deployment runs. Deploying is a deliberate, manual act:

```bash
# on the target server, as the service user
cd /srv/hikmalayer
git fetch --all
git log --oneline -1 origin/main        # confirm what you are about to run
git checkout <commit>                   # pin a commit, not a branch
docker compose up -d --build
curl -s http://127.0.0.1:3000/version   # confirm what you are now running
```

The last line is the step people skip. Do not report a deployment as done
without it.

## 4) Local/staging deployment (recommended first)

Use the included Docker Compose stack:

```bash
docker compose up -d --build
```

This starts:

- bootnode + validator nodes + rpc
- json exporter + prometheus + grafana

Check health:

```bash
docker compose ps
curl -s http://127.0.0.1:3000/blockchain/stats
curl -s http://127.0.0.1:3000/explorer/overview
```

Logs:

```bash
docker compose logs -f bootnode
```

Stop stack:

```bash
docker compose down
```

---

## 5) Dashboard + Explorer deployment

The explorer UI is part of the dashboard app and consumes backend endpoints such as:

- `/explorer/overview`
- `/explorer/blocks`
- `/explorer/blocks/index/{index}`
- `/explorer/blocks/hash/{hash}`
- `/explorer/search/{query}`
- `/explorer/transactions/pending`

Build dashboard for production:

```bash
cd dashboard
npm ci
npm run build
```

Serve `dashboard/dist/` via Nginx/Caddy and route API calls to your RPC/API node.

### Example reverse-proxy pattern

- `https://explorer.example.com` → static dashboard files
- `https://api.example.com` → Hikmalayer API node(s)

If you use a single domain, configure reverse proxy path routing:

- `/` → dashboard static files
- `/api/*` → upstream Hikmalayer node, rewrite to backend routes

---

## 6) Professional production topology

Use this pattern for reliability:

1. **Bootnode tier** (private networking)
2. **Validator tier** (not publicly exposed)
3. **RPC tier** (public/read-heavy clients)
4. **Explorer frontend tier** (static CDN or reverse-proxied)
5. **Observability tier** (Prometheus + Grafana + alerts)

Recommended:

- At least 3–5 validators
- Dedicated RPC nodes for user traffic
- Separate monitoring host or namespace
- Daily state snapshots + offsite backups

---

## 7) Security hardening checklist (critical)

- [ ] P2P/admin tokens are set and not default
- [ ] Governance/slashing endpoints restricted by token + network ACL
- [ ] TLS enabled end-to-end or at ingress
- [ ] CORS configured only for trusted explorer origin(s)
- [ ] Container images pinned and regularly updated
- [ ] Secrets stored in secret manager (not `.env` in repo)
- [ ] Automated backups tested for restore
- [ ] Alerting configured (node down, high latency, API errors)
- [ ] Access logs and audit logs retained
- [ ] `ops/posture_check.sh` run against the exact build being deployed
- [ ] `GET /version` on every node reports the commit you intended (see §3b)
- [ ] On a quantum-ready network: node identity is `hkq…` (startup log says
      "Quantum-ready node identity"), and the genesis treasury is `hkq…`

---

## 8) Validation before go-live (do not skip)

Run these checks:

```bash
# Backend tests, formatting and lints
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test                              # 180 unit tests
cargo test --release --test security    # 43 adversarial tests

# Quantum-posture startup refusals (needs a release build)
cargo build --release && ops/posture_check.sh

# Dashboard production build
cd dashboard && npm run build

# API sanity
curl -s http://127.0.0.1:3000/version              # which commit is running
curl -s http://127.0.0.1:3000/blockchain/stats
curl -s http://127.0.0.1:3000/explorer/overview
curl -s "http://127.0.0.1:3000/explorer/blocks?offset=0&limit=10"
```

Operational verification:

- Issue certificate / transfer token
- Mine block
- Confirm explorer lists latest block and pending tx behavior
- Confirm monitoring dashboards and targets are healthy

---

## 9) Zero-downtime update strategy

1. Build/test new release in staging first
2. Backup chain state and configs
3. Roll out to RPC nodes first (canary)
4. Roll out validators one-by-one
5. Verify chain health and explorer consistency after each step
6. Keep rollback artifact ready (previous image/tag)

---

## 10) Common mistakes to avoid

- Exposing admin endpoints publicly without token/network restriction
- Running validators and public RPC on same weak host
- Skipping backups/restoration testing
- Deploying dashboard without confirming API endpoint compatibility
- Ignoring TLS and secret management

---

## 11) Quick command reference

```bash
# Start packaged testnet stack
./ops/start_testnet.sh

# Stop packaged testnet stack
./ops/stop_testnet.sh

# Reset local chain state (careful)
./ops/reset_chain.sh

# Run benchmark harness
./ops/run_benchmark.sh

# Assert the quantum-posture startup refusals (needs cargo build --release)
./ops/posture_check.sh

# Upgrade a classical hkm… balance to a new quantum-ready hkq… account.
# Signed by the OLD key; the master seed is generated independently.
./target/release/hikma-wallet migrate <amount> <nonce> <classical_private_key>
```

---

## Final note

For beginners: always deploy in **staging first**, verify explorer + API + monitoring together, then promote to production.

For professional teams: enforce CI checks, immutable image tags, staged rollouts, and incident response runbooks.

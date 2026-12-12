use axum::http::Method;
use hikmalayer::api::routes::{api_routes, AppState, LocalValidatorKey, Metrics};
use hikmalayer::blockchain::chain::Blockchain;
use hikmalayer::blockchain::genesis::{self, GenesisEnv};
use hikmalayer::consensus::hybrid::AccountScheme;
use hikmalayer::p2p::{peerbook::PeerBook, protocol::SeenMessageCache, service::P2PService};
use hikmalayer::persistence::load_state;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tower_http::cors::{Any, CorsLayer};

/// Fast-sync a fresh node from a checkpoint bundle. When `HIKMALAYER_CHECKPOINT`
/// names a JSON `CheckpointBundle` (as served by `/checkpoint/bundle`), the node
/// boots from a weak-subjectivity anchor sitting on a retarget boundary instead
/// of replaying the full chain from genesis. The bundle is self-verifying: the
/// anchor's `state_root` must match the embedded checkpoint state, and every
/// forward block is validated against consensus during `rebuild_state`.
fn checkpoint_chain() -> Option<Blockchain> {
    let path = std::env::var("HIKMALAYER_CHECKPOINT")
        .ok()
        .filter(|v| !v.is_empty())?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!(
                "⚠️  HIKMALAYER_CHECKPOINT set but {} could not be read: {err}",
                path
            );
            return None;
        }
    };
    let bundle = match serde_json::from_slice(&bytes) {
        Ok(bundle) => bundle,
        Err(err) => {
            eprintln!(
                "⚠️  HIKMALAYER_CHECKPOINT {} is not a valid bundle: {err}",
                path
            );
            return None;
        }
    };
    match Blockchain::from_bundle(bundle) {
        Ok(chain) => {
            eprintln!(
                "✅ Fast-synced from checkpoint {} — anchored at height {}, tip {}.",
                path,
                chain.base_height,
                chain.tip_index()
            );
            Some(chain)
        }
        Err(err) => {
            eprintln!("⚠️  Checkpoint bundle {} failed verification: {err}", path);
            None
        }
    }
}

fn fresh_chain(difficulty: usize) -> Blockchain {
    // Read the environment, then hand it to `blockchain::genesis::resolve`.
    // All the decisions live there, in the library, where they are tested —
    // this function only collects values. Genesis wiring used to live here,
    // in a binary with no tests, and silently dropped GENESIS_REQUIRE_HYBRID
    // on the dev-default path.
    let env = GenesisEnv {
        chain_id: std::env::var("GENESIS_CHAIN_ID").ok(),
        treasury: std::env::var("GENESIS_TREASURY_ADDRESS").ok(),
        validator_public_key: std::env::var("GENESIS_VALIDATOR_PUBLIC_KEY").ok(),
        vrf_public_key: std::env::var("GENESIS_VALIDATOR_VRF_PUBLIC_KEY").ok(),
        // Required when the genesis treasury is quantum-ready (`hkq…`):
        // without it that account's stake and blocks would still be
        // protected by ECDSA alone, and the chain refuses to seat it as a
        // validator at all rather than pretend otherwise.
        pq_public_key: std::env::var("GENESIS_VALIDATOR_PQ_PUBLIC_KEY").ok(),
        // The Ecosystem/Protocol treasury that takes half of every block
        // reward. It holds value for the life of the chain, so on a
        // quantum-ready network it must be a `hkq…` account like every other
        // account — `genesis::resolve` enforces that.
        protocol_treasury: std::env::var("GENESIS_PROTOCOL_TREASURY").ok(),
        supply: std::env::var("GENESIS_SUPPLY")
            .ok()
            .and_then(|value| value.parse::<u64>().ok()),
        // Launch posture: an optional comma-separated validator allowlist,
        // baked into the genesis state root. When set, only listed addresses
        // can register as validators — the honest "permissioned hybrid at
        // launch" configuration, opened later via a scheduled upgrade.
        allowlist: std::env::var("GENESIS_VALIDATOR_ALLOWLIST")
            .unwrap_or_default()
            .split(',')
            .map(|entry| entry.trim().to_string())
            .filter(|entry| !entry.is_empty())
            .collect(),
        // Quantum posture: when set, this network accepts transactions only
        // from quantum-ready (`hkq…`) accounts and refuses a classical block
        // producer. Baked into the genesis state root, so it is a property of
        // the network and not something a node can differ on.
        require_hybrid: std::env::var("GENESIS_REQUIRE_HYBRID")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
    };

    if !env.allowlist.is_empty() {
        println!(
            "🔒 Validator registration is allowlist-gated at genesis ({} addresses).",
            env.allowlist.len()
        );
    }
    if env.require_hybrid {
        println!(
            "🛡️  This network requires quantum-ready (hkq) accounts and validators at genesis."
        );
    }

    match genesis::resolve(env, difficulty) {
        Ok(resolved) => {
            if resolved.using_dev_genesis {
                eprintln!(
                    "⚠️  GENESIS_TREASURY_ADDRESS not set: using the well-known DEV genesis. \
                     Configure real genesis parameters for any shared network."
                );
            }
            resolved.chain
        }
        // A configuration fault, not a runtime one. Refusing to start beats
        // launching a network whose posture is not what it advertises.
        Err(message) => {
            eprintln!("❌ Genesis configuration is unusable: {}", message);
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn main() {
    let difficulty = 2;

    // Load persisted node state; chain state (balances/stakes/nonces) is
    // deterministically rebuilt from the block history.
    let snapshot = load_state();
    let mut loaded_chain = match snapshot.as_ref().map(|state| state.chain.clone()) {
        // A persisted chain always wins: a running node keeps its own history.
        Some(chain) => chain,
        // No local history yet — fast-sync from a checkpoint bundle if one is
        // configured, otherwise start from a fresh genesis.
        None => checkpoint_chain().unwrap_or_else(|| fresh_chain(difficulty)),
    };
    if let Err(err) = loaded_chain.rebuild_state() {
        eprintln!(
            "⚠️  Persisted chain failed state replay ({}). Starting from a fresh genesis.",
            err
        );
        loaded_chain = fresh_chain(difficulty);
    }
    let chain = Arc::new(Mutex::new(loaded_chain));

    let contracts = Arc::new(Mutex::new(
        snapshot
            .as_ref()
            .map(|state| state.contracts.clone())
            .unwrap_or_default(),
    ));
    let pending_transactions = Arc::new(Mutex::new(
        snapshot
            .as_ref()
            .map(|state| state.pending_transactions.clone())
            .unwrap_or_default(),
    ));

    // Peers: persisted peers plus any BOOTNODES from the environment.
    let mut initial_peers = snapshot
        .as_ref()
        .map(|state| state.peers.clone())
        .unwrap_or_default();
    if let Ok(bootnodes) = std::env::var("BOOTNODES") {
        for bootnode in bootnodes.split(',') {
            let bootnode = bootnode.trim().to_string();
            if !bootnode.is_empty() && !initial_peers.contains(&bootnode) {
                initial_peers.push(bootnode);
            }
        }
    }
    let peers = Arc::new(Mutex::new(initial_peers));

    let governance = Arc::new(Mutex::new(
        snapshot
            .as_ref()
            .map(|state| state.governance.clone())
            .unwrap_or_default(),
    ));
    let slash_evidence = Arc::new(Mutex::new(
        snapshot
            .as_ref()
            .map(|state| state.slash_evidence.clone())
            .unwrap_or_default(),
    ));
    let metrics = Arc::new(Mutex::new(Metrics::default()));
    let seen_messages = Arc::new(Mutex::new(SeenMessageCache::new(8192)));

    // Optional allow-list: restrict P2P participation to explicit node ids.
    let peer_book = Arc::new(Mutex::new(match std::env::var("P2P_ALLOWLIST") {
        Ok(list) if !list.is_empty() => {
            let allow: std::collections::HashSet<String> = list
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            println!(
                "🔐 P2P allow-list active: {} permitted node(s).",
                allow.len()
            );
            PeerBook::with_allow_list(allow)
        }
        _ => PeerBook::new(),
    }));

    // Token rotation (HM-06): a node accepts the CURRENT token and, during a
    // rotation window, the PREVIOUS one. The legacy single-token variables
    // remain supported.
    fn load_token_list(legacy_var: &str, current_var: &str, previous_var: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        for var in [current_var, legacy_var, previous_var] {
            if let Ok(value) = std::env::var(var) {
                if !value.is_empty() && !tokens.contains(&value) {
                    tokens.push(value);
                }
            }
        }
        tokens
    }

    let p2p_tokens = load_token_list("P2P_TOKEN", "P2P_TOKEN_CURRENT", "P2P_TOKEN_PREVIOUS");
    let admin_tokens =
        load_token_list("ADMIN_TOKEN", "ADMIN_TOKEN_CURRENT", "ADMIN_TOKEN_PREVIOUS");

    // R-05: optional HMAC signing keys enable self-expiring signed tokens
    // (minted with the `mint_token` binary) alongside the static tokens.
    let admin_signing_key =
        hikmalayer::auth::token::signing_key_from_env("ADMIN_TOKEN_SIGNING_KEY");
    let p2p_signing_key = hikmalayer::auth::token::signing_key_from_env("P2P_TOKEN_SIGNING_KEY");
    if admin_signing_key.is_some() {
        println!("🔐 Admin endpoints also accept signed self-expiring tokens (R-05).");
    }
    if p2p_signing_key.is_some() {
        println!("🔐 P2P endpoints also accept signed self-expiring tokens (R-05).");
    }

    if p2p_tokens.is_empty() && p2p_signing_key.is_none() {
        eprintln!("⚠️  No P2P credential set (P2P_TOKEN / P2P_TOKEN_CURRENT / P2P_TOKEN_SIGNING_KEY): all P2P endpoints will reject requests.");
    }
    if admin_tokens.is_empty() && admin_signing_key.is_none() {
        eprintln!("⚠️  No admin credential set (ADMIN_TOKEN / ADMIN_TOKEN_CURRENT / ADMIN_TOKEN_SIGNING_KEY): all admin endpoints will reject requests.");
    }

    // Which account scheme a locally held secret describes.
    //
    // This has to be stated, not guessed: a classical secret and a hybrid
    // master seed are both 32 bytes of hex, and reading one as the other
    // yields a different address with keys that sign nothing useful.
    let scheme_from_env = |flag: &str| {
        let hybrid = std::env::var(flag)
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if hybrid {
            AccountScheme::Hybrid
        } else {
            AccountScheme::Classical
        }
    };

    // This node's validator identity. The secret never leaves the node.
    let validator_key = match std::env::var("VALIDATOR_PRIVATE_KEY") {
        Ok(secret) if !secret.is_empty() => {
            let scheme = scheme_from_env("VALIDATOR_HYBRID");
            match LocalValidatorKey::from_secret(scheme, &secret) {
                Ok(key) => {
                    println!("🔑 Local validator identity: {}", key.address());
                    if scheme == AccountScheme::Hybrid {
                        println!(
                            "🛡️  Quantum-ready validator: blocks are signed with secp256k1 AND \
                             ML-DSA-65, both keys derived from the master seed."
                        );
                        println!("   pq_public_key: {}", key.pq_public_key().unwrap_or("-"));
                    }
                    Some(key)
                }
                Err(err) => {
                    eprintln!("❌ Invalid VALIDATOR_PRIVATE_KEY: {}. Continuing without a local validator identity.", err);
                    None
                }
            }
        }
        _ => {
            eprintln!(
                "ℹ️  VALIDATOR_PRIVATE_KEY not set: this node cannot mine directly. \
                 Validators can still use /mine/propose + /mine/submit."
            );
            None
        }
    };

    // Optional treasury key enabling the dev faucet (signed treasury
    // transfers). Never set this on a production node.
    let treasury_key = match std::env::var("TREASURY_PRIVATE_KEY") {
        Ok(secret) if !secret.is_empty() => {
            match LocalValidatorKey::from_secret(scheme_from_env("TREASURY_HYBRID"), &secret) {
                Ok(key) => {
                    println!("🚰 Faucet enabled for treasury: {}", key.address());
                    Some(key)
                }
                Err(err) => {
                    eprintln!("❌ Invalid TREASURY_PRIVATE_KEY: {}. Faucet disabled.", err);
                    None
                }
            }
        }
        _ => None,
    };

    // Node identity for signed P2P handshakes: dedicated NODE_PRIVATE_KEY,
    // else the validator's own secp256k1 key, else anonymous (token-only).
    //
    // It falls back to the validator's resolved KEYS, not to the secret it
    // was configured with. For a hybrid validator that env var holds a master
    // seed, and a node's identity public key rides on every envelope it
    // sends — so signing with the seed would publish it to Shor's algorithm
    // and hand over the ML-DSA key with it. Passing `SigningKeys` makes that
    // unreachable, and gives a hybrid validator a quantum-ready node
    // identity: its envelopes carry ML-DSA signatures under its `hkq…`
    // address. See `p2p::service::node_identity_keys`.
    let node_env_key = std::env::var("NODE_PRIVATE_KEY").ok();
    let node_keys = hikmalayer::p2p::service::node_identity_keys(
        node_env_key.as_deref(),
        scheme_from_env("NODE_HYBRID"),
        validator_key.as_ref().map(|key| key.keys()),
    )
    .unwrap_or_else(|err| {
        eprintln!("❌ Invalid NODE_PRIVATE_KEY: {}", err);
        std::process::exit(1);
    });
    // Read the posture off the chain, not the environment: a node that
    // loaded a persisted or checkpointed chain is on that network whatever
    // GENESIS_REQUIRE_HYBRID says locally.
    let require_hybrid = chain.lock().await.state.require_hybrid_signatures;
    match (&node_keys, require_hybrid) {
        (Some(keys), _) if keys.scheme == AccountScheme::Hybrid => {
            println!("🛡️  Quantum-ready node identity: envelopes are signed with secp256k1 AND ML-DSA-65.");
        }
        // A classical node identity on a quantum-ready network is a gap we
        // refuse rather than warn about. The identity key authenticates every
        // envelope this node gossips; secp256k1 alone means a quantum
        // adversary can impersonate the node to its peers and feed them
        // whatever it likes. Blocks and transactions are still verified on
        // their own merits, so this is eclipse and spam rather than theft —
        // but there is no reason to accept it when the fix is one env var.
        (Some(_), true) => {
            eprintln!(
                "❌ This network requires quantum-ready participants, but the node identity is \
                 classical. Set NODE_HYBRID=1 (and treat NODE_PRIVATE_KEY as a master seed), \
                 or unset NODE_PRIVATE_KEY to derive the identity from the validator key."
            );
            std::process::exit(1);
        }
        _ => {}
    }
    let p2p_require_identity = std::env::var("P2P_REQUIRE_IDENTITY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let p2p_service = Arc::new(
        P2PService::with_identity(
            std::env::var("NODE_ID").unwrap_or_else(|_| "node-local".to_string()),
            p2p_tokens.first().cloned(),
            node_keys,
        )
        .unwrap_or_else(|err| panic!("{}", err)),
    );
    if p2p_require_identity {
        println!("🛡️  P2P identity enforcement ON: inbound envelopes must be node-signed.");
    }
    println!("🕸️  P2P node identity: {}", p2p_service.node_id);

    let finality_depth = {
        let governance = governance.lock().await;
        governance.finality_depth
    };
    {
        let mut chain = chain.lock().await;
        chain.apply_finality(finality_depth);
    }

    let app_state = AppState {
        chain,
        contracts,
        pending_transactions,
        peers,
        governance,
        slash_evidence,
        metrics,
        seen_messages,
        peer_book,
        p2p_tokens,
        admin_tokens,
        admin_signing_key,
        p2p_signing_key,
        p2p_service,
        p2p_require_identity,
        validator_key,
        treasury_key,
    };

    // Browser origins allowed to call this node. Defaults cover the Vite dev
    // server (5173) and the production-preview server (4173) on both
    // loopback spellings; set CORS_ALLOWED_ORIGINS (comma-separated) to serve
    // a deployed dashboard from anywhere else. Kept as an explicit allowlist
    // — never a wildcard — so a hostile page cannot drive a node from a
    // user's browser.
    let cors_origins: Vec<axum::http::HeaderValue> = std::env::var("CORS_ALLOWED_ORIGINS")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            value
                .split(',')
                .map(|origin| origin.trim().to_string())
                .filter(|origin| !origin.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| {
            vec![
                "http://localhost:5173".to_string(),
                "http://127.0.0.1:5173".to_string(),
                "http://localhost:4173".to_string(),
                "http://127.0.0.1:4173".to_string(),
            ]
        })
        .into_iter()
        .filter_map(|origin| match origin.parse::<axum::http::HeaderValue>() {
            Ok(value) => Some(value),
            Err(_) => {
                eprintln!("⚠️  Ignoring malformed CORS origin: {}", origin);
                None
            }
        })
        .collect();
    println!(
        "🌐 CORS origins allowed: {}",
        cors_origins
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let cors = CorsLayer::new()
        .allow_origin(cors_origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(Any)
        .allow_credentials(false);

    // Request bodies are capped to bound memory per request.
    // The syncer holds its own handle to the shared state; every field is an
    // Arc, so this is a handle to the same chain the router serves.
    let sync_state = app_state.clone();

    let app = api_routes()
        .with_state(app_state)
        .layer(cors)
        .layer(axum::extract::DefaultBodyLimit::max(1_048_576));

    let port = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3000);

    // ---- Automatic chain synchronisation --------------------------------
    //
    // Without this a fresh node sits at genesis forever: nothing asked peers
    // for history, and nothing told peers this node existed, so the one sync
    // trigger that did exist (a gossiped block that fails to extend the tip)
    // could never fire. The worker below polls peers, pulls missing history
    // in bounded batches, and validates every block through the ordinary
    // consensus path. See `src/p2p/sync.rs`.
    //
    // How other nodes reach us. Explicit `P2P_PUBLIC_URL` wins; otherwise we
    // fall back to the node id as a hostname, which is what a container or
    // service name gives us in practice. Announcing is an optimisation for
    // being gossiped TO — pull-based sync works without it, so a node that
    // cannot name itself still catches up.
    let announce_address = std::env::var("P2P_PUBLIC_URL")
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
        .or_else(|| {
            let node_id = std::env::var("NODE_ID").ok()?;
            let node_id = node_id.trim();
            // Only when the id plausibly resolves as a host: the default
            // "node-local" and anything with whitespace or a scheme is a
            // label, not an address, and announcing it would send peers
            // somewhere that does not answer.
            let usable = !node_id.is_empty()
                && node_id != "node-local"
                && !node_id.contains(char::is_whitespace)
                && !node_id.contains("://");
            usable.then(|| format!("http://{}:{}", node_id, port))
        });

    if hikmalayer::p2p::sync::SyncConfig::disabled_by_env() {
        println!("⏸️  Automatic chain sync DISABLED (P2P_SYNC_DISABLED).");
    } else {
        let sync_config = hikmalayer::p2p::sync::SyncConfig::from_env(announce_address.clone());
        match &sync_config.announce_address {
            Some(address) => println!("🔁 Automatic chain sync ON — announcing as {}.", address),
            None => println!(
                "🔁 Automatic chain sync ON (pull only — set P2P_PUBLIC_URL so peers can \
                 gossip to this node)."
            ),
        }
        println!(
            "   Polling peers every {}s; missing history is pulled in batches of up to {}.",
            sync_config.interval.as_secs(),
            sync_config.batch
        );
        hikmalayer::p2p::sync::spawn(sync_state, sync_config);
    }

    println!(
        "🚀 Hikmalayer REST API running on http://127.0.0.1:{}",
        port
    );
    println!("📋 Available endpoints:");
    println!("  🎓 CERTIFICATES:");
    println!("      📜 POST /certificates/issue (admin)");
    println!("      🔍 POST /certificates/verify");
    println!("      ✅ POST /certificates/attest (admin)");
    println!("  💰 TOKENS:");
    println!("      💸 POST /tokens/transfer (signed, executes on-chain)");
    println!("      🚰 POST /tokens/faucet (admin + treasury key)");
    println!("      📊 GET  /tokens/balance/{{account}}");
    println!("      🔢 GET  /tokens/nonce/{{account}}");
    println!("  📦 BLOCKCHAIN:");
    println!("      📚 GET  /blocks");
    println!("      🔢 GET  /blocks/{{index}}");
    println!("      📊 GET  /blockchain/stats");
    println!("      🌳 GET  /blockchain/state (state root & supply)");
    println!("  ⛏️  MINING:");
    println!("      ⚡ POST /mine (local validator key)");
    println!("      📝 POST /mine/propose");
    println!("      📮 POST /mine/submit (signed block)");
    println!("      ⚙️  GET  /mining/difficulty");
    println!("      ⚙️  POST /mining/difficulty (admin)");
    println!("  🧮 STAKING (on-chain):");
    println!("      ➕ POST /staking/deposit (signed stake tx)");
    println!("      ➖ POST /staking/withdraw (signed withdraw tx)");
    println!("      👥 GET  /staking/validators");
    println!("  ⚔️  SLASHING:");
    println!("      🧾 POST /slashing/equivocation (permissionless proof)");
    println!("      🗂  POST /slashing/evidence (admin diagnostics)");
    println!("  ✔️  VALIDATION:");
    println!("      🔍 GET  /blockchain/validate");
    println!("      🔎 GET  /blocks/{{index}}/validate");
    println!("      📋 GET  /validate (tutorial compat)");
    println!("  📄 TRANSACTIONS:");
    println!("      ⏳ GET  /transactions/pending");
    println!();
    println!("🌟 Hybrid PoS+PoW chain with a replicated on-chain state machine!");

    let listener = TcpListener::bind(("0.0.0.0", port)).await.unwrap();

    axum::serve(listener, app).await.unwrap();
}

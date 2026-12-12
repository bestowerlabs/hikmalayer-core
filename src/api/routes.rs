use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::{
    blockchain::{
        block::Block,
        chain::Blockchain,
        state::ChainState,
        transaction::{CredentialAction, SlashProof, Transaction, TransactionType},
    },
    consensus::hybrid::{AccountScheme, SigningKeys},
    contract::contract::ContractExecutor,
    governance::GovernanceConfig,
    p2p::{
        peerbook::PeerBook,
        protocol::{P2PEnvelope, P2PPayload, SeenMessageCache},
        service::P2PService,
    },
    persistence::{save_state, AppSnapshot},
};

/// Maximum transactions the node will hold in its pending pool.
/// Blocks served per sync range request.
///
/// A ceiling, not a suggestion: a peer may ask for fewer but never more, so
/// one caller cannot turn a sync request into a memory-exhaustion request.
/// 256 blocks is a useful batch without being a large response.
pub const MAX_SYNC_BATCH: usize = 256;

/// Query parameters for a block-range request.
#[derive(Debug, Deserialize)]
struct BlockRangeQuery {
    limit: Option<usize>,
}

const MAX_PENDING_TXS: usize = 1_000;

/// Maximum transactions included per block (plus the reward).
const MAX_BLOCK_TXS: usize = 100;

/// This node's own validator identity, loaded from the local environment.
/// The key never leaves the node and is never accepted over the network.
///
/// The stored secret is interpreted according to the account scheme the
/// operator chose, because the two are not interchangeable: a classical
/// account's secret *is* its secp256k1 key, while a hybrid account's secret
/// is a master seed from which every key is derived. Signing is therefore
/// done through [`SigningKeys`] rather than by reaching for a hex string.
#[derive(Clone)]
pub struct LocalValidatorKey {
    keys: SigningKeys,
}

impl LocalValidatorKey {
    /// A classical `hkm…` validator.
    pub fn from_private_key(private_key_hex: &str) -> Result<Self, String> {
        Ok(Self {
            keys: SigningKeys::classical(private_key_hex)?,
        })
    }

    /// A hybrid `hkq…` validator, whose blocks are signed under both schemes.
    pub fn from_master_seed(master_seed_hex: &str) -> Result<Self, String> {
        Ok(Self {
            keys: SigningKeys::hybrid(master_seed_hex)?,
        })
    }

    /// Load from a secret and an explicit scheme.
    pub fn from_secret(scheme: AccountScheme, secret_hex: &str) -> Result<Self, String> {
        Ok(Self {
            keys: SigningKeys::for_scheme(scheme, secret_hex)?,
        })
    }

    pub fn address(&self) -> &str {
        &self.keys.address
    }

    pub fn public_key(&self) -> &str {
        &self.keys.public_key
    }

    pub fn vrf_public_key(&self) -> &str {
        &self.keys.vrf_public_key
    }

    /// The ML-DSA public key this validator registers on chain, if hybrid.
    pub fn pq_public_key(&self) -> Option<&str> {
        self.keys.pq_public_key.as_deref()
    }

    pub fn scheme(&self) -> AccountScheme {
        self.keys.scheme
    }

    pub fn keys(&self) -> &SigningKeys {
        &self.keys
    }

    /// The secp256k1 secret this validator signs with: the stored secret for
    /// a classical account, the derived key for a hybrid one. Never the
    /// master seed — use `keys()` to sign, and this only to hand the
    /// classical key to another signer.
    pub fn ecdsa_secret(&self) -> &str {
        self.keys.ecdsa_secret()
    }
}

#[derive(Clone)]
pub struct AppState {
    pub chain: Arc<Mutex<Blockchain>>,
    pub contracts: Arc<Mutex<ContractExecutor>>,
    pub pending_transactions: Arc<Mutex<Vec<Transaction>>>,
    pub peers: Arc<Mutex<Vec<String>>>,
    pub governance: Arc<Mutex<GovernanceConfig>>,
    pub slash_evidence: Arc<Mutex<Vec<crate::persistence::SlashEvidence>>>,
    pub metrics: Arc<Mutex<Metrics>>,
    pub seen_messages: Arc<Mutex<SeenMessageCache>>,
    pub peer_book: Arc<Mutex<PeerBook>>,
    /// Accepted bearer tokens (first = current; extras support rotation).
    pub p2p_tokens: Vec<String>,
    pub admin_tokens: Vec<String>,
    /// R-05: optional HMAC signing keys. When set, self-expiring signed
    /// tokens (minted via `mint_token`) are accepted alongside the static
    /// bearer tokens, enabling restart-free rotation with automatic expiry.
    pub admin_signing_key: Option<Vec<u8>>,
    pub p2p_signing_key: Option<Vec<u8>>,
    pub p2p_service: Arc<P2PService>,
    /// When true, inbound P2P envelopes must carry a valid node-identity
    /// signature (per-node keypair handshake), not just the bearer token.
    pub p2p_require_identity: bool,
    pub validator_key: Option<LocalValidatorKey>,
    /// Treasury key for dev/test faucet operation (never required in
    /// production; the faucet is disabled without it).
    pub treasury_key: Option<LocalValidatorKey>,
}

#[derive(Deserialize)]
pub struct CertificateRequest {
    pub id: String,
    pub issued_to: String,
    pub description: String,
}

#[derive(Deserialize)]
pub struct VerifyCertificateRequest {
    pub id: String,
}

#[derive(Deserialize)]
pub struct TokenTransferRequest {
    pub from: String,
    pub to: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct VestRequest {
    pub from: String,
    pub to: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount: u64,
    pub cliff_blocks: u64,
    pub duration_blocks: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct TokenCreateRequest {
    pub creator: String,
    pub symbol: String,
    #[serde(default)]
    pub name: String,
    pub decimals: u32,
    /// Initial supply in the token's own base units (all minted to creator).
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub initial_supply: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct TokenSendRequest {
    pub token_id: String,
    pub from: String,
    pub to: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct TokenBurnRequest {
    pub token_id: String,
    pub from: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Serialize)]
pub struct TokenBalanceResponse {
    pub token_id: String,
    pub account: String,
    pub balance: u64,
}

#[derive(Deserialize)]
pub struct AddLiquidityRequest {
    pub token_id: String,
    pub provider: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount_hkm: u64,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount_token: u64,
    #[serde(default, deserialize_with = "crate::api::amount::deserialize_default")]
    pub min_shares: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct RemoveLiquidityRequest {
    pub token_id: String,
    pub provider: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub shares: u64,
    #[serde(default, deserialize_with = "crate::api::amount::deserialize_default")]
    pub min_hkm: u64,
    #[serde(default, deserialize_with = "crate::api::amount::deserialize_default")]
    pub min_token: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct SwapRequest {
    pub token_id: String,
    pub trader: String,
    /// true = HKM in / token out; false = token in / HKM out.
    pub hkm_to_token: bool,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount_in: u64,
    #[serde(default, deserialize_with = "crate::api::amount::deserialize_default")]
    pub min_out: u64,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Serialize)]
pub struct LpPositionResponse {
    pub token_id: String,
    pub account: String,
    pub shares: u64,
    pub total_shares: u64,
}

#[derive(Serialize)]
pub struct SwapQuoteResponse {
    pub token_id: String,
    pub hkm_to_token: bool,
    pub amount_in: u64,
    pub amount_out: u64,
    pub reserve_hkm: u64,
    pub reserve_token: u64,
}

#[derive(Deserialize)]
pub struct FaucetRequest {
    pub to: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount: u64,
}

#[derive(Deserialize)]
pub struct CredentialWriteRequest {
    pub id: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub data_hash: String,
    #[serde(default)]
    pub revoke: bool,
    pub issuer: String,
    #[serde(default)]
    pub nonce: u64,
    pub public_key: Option<String>,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct DifficultyRequest {
    pub difficulty: usize,
}

#[derive(Deserialize)]
pub struct StakeRequest {
    pub address: String,
    #[serde(deserialize_with = "crate::api::amount::deserialize")]
    pub amount: u64,
    pub public_key: Option<String>,
    pub vrf_public_key: Option<String>,
    #[serde(default)]
    pub nonce: u64,
    pub signature: Option<String>,
    /// ML-DSA-65 public key (hex). Required for hybrid (`hkq…`) senders.
    pub pq_public_key: Option<String>,
    /// ML-DSA-65 signature (hex). Required for hybrid (`hkq…`) senders.
    pub pq_signature: Option<String>,
}

#[derive(Deserialize)]
pub struct PeerRequest {
    pub address: String,
}

#[derive(Deserialize)]
pub struct GovernanceRequest {
    pub slash_percent: u64,
    pub finality_depth: u64,
}

#[derive(Deserialize)]
pub struct SlashEvidenceRequest {
    pub block_index: u64,
    pub reporter: String,
}

#[derive(Serialize)]
pub struct ApiResponse {
    pub status: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct BalanceResponse {
    pub account: String,
    pub balance: u64,
}

#[derive(Serialize)]
pub struct MiningResponse {
    pub status: String,
    pub message: String,
    pub block_index: u64,
    pub transactions_count: usize,
}

#[derive(Serialize)]
pub struct ProposeBlockResponse {
    pub status: String,
    pub message: String,
    pub selected_validator: Option<String>,
    pub block: Option<Block>,
    pub block_hash: Option<String>,
    /// VRF input the selected validator must prove over
    /// (hikma-wallet vrf-prove).
    pub vrf_input: Option<String>,
}

#[derive(Serialize)]
pub struct BlockchainStats {
    pub total_blocks: usize,
    pub pending_transactions: usize,
    pub difficulty: usize,
    pub is_valid: bool,
    pub latest_hash: String,
    pub finalized_height: u64,
    pub finality_depth: u64,
    pub state_root: String,
    pub total_supply: u64,
    pub burned: u64,
    pub base_fee: u64,
}

#[derive(Deserialize, Default)]
pub struct PaginationQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Serialize)]
pub struct ExplorerOverview {
    pub total_blocks: usize,
    pub finalized_height: u64,
    pub pending_transactions: usize,
    pub difficulty: usize,
    pub latest_hash: String,
    pub peers: usize,
    pub validators: usize,
    pub chain_valid: bool,
}

#[derive(Clone, Serialize)]
pub struct ExplorerBlockSummary {
    pub index: u64,
    pub hash: String,
    pub previous_hash: String,
    pub timestamp: String,
    pub tx_count: usize,
    pub validator: Option<String>,
    pub difficulty: usize,
    pub nonce: u64,
}

#[derive(Clone, Serialize)]
pub struct ExplorerBlockDetail {
    pub block: Block,
    pub pow_valid: bool,
}

#[derive(Serialize)]
pub struct ExplorerBlockListResponse {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub blocks: Vec<ExplorerBlockSummary>,
}

#[derive(Serialize)]
pub struct ExplorerSearchResponse {
    pub query: String,
    pub block_by_hash: Option<ExplorerBlockDetail>,
    pub block_by_index: Option<ExplorerBlockDetail>,
    pub pending_matches: Vec<Transaction>,
}

#[derive(Serialize)]
pub struct ValidationResponse {
    pub is_valid: bool,
    pub message: String,
    pub details: Option<String>,
}

#[derive(Serialize)]
pub struct DifficultyResponse {
    pub current_difficulty: usize,
}

#[derive(Serialize)]
pub struct StakeResponse {
    pub status: String,
    pub message: String,
    pub total_stake: u64,
}

#[derive(Serialize)]
pub struct ValidatorInfo {
    pub address: String,
    pub stake: u64,
    pub public_key: Option<String>,
}

#[derive(Serialize)]
pub struct GovernanceResponse {
    pub slash_percent: u64,
    pub finality_depth: u64,
}

#[derive(Serialize)]
pub struct SlashEvidenceResponse {
    pub status: String,
    pub message: String,
    pub slashed_amount: u64,
}

#[derive(Serialize)]
pub struct NonceStateResponse {
    pub account: String,
    pub next_nonce: u64,
    pub base_fee: u64,
}

#[derive(Serialize)]
pub struct StateSummaryResponse {
    /// The network these transactions must be signed for.
    pub chain_id: String,
    pub height: u64,
    pub state_root: String,
    pub total_supply: u64,
    pub burned: u64,
    pub staked: u64,
    pub validators: usize,
    pub accounts: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Metrics {
    pub blocks_mined: u64,
    pub blocks_received: u64,
    pub blocks_rejected: u64,
    pub reorgs: u64,
    pub transactions_received: u64,
    pub peers_registered: u64,
    pub slashes_submitted: u64,
    pub gossip_sent: u64,
    pub gossip_failed: u64,
    pub protocol_messages_received: u64,
    pub protocol_messages_rejected: u64,
    pub peers_banned: u64,
    pub invalid_from_peers: u64,
}

pub(crate) async fn persist_state(state: &AppState) -> Result<(), String> {
    let chain = state.chain.lock().await;
    let contracts = state.contracts.lock().await;
    let pending = state.pending_transactions.lock().await;
    let peers = state.peers.lock().await;
    let governance = state.governance.lock().await;
    let slash_evidence = state.slash_evidence.lock().await;

    let snapshot = AppSnapshot {
        chain: chain.clone(),
        contracts: contracts.clone(),
        pending_transactions: pending.clone(),
        peers: peers.clone(),
        governance: governance.clone(),
        slash_evidence: slash_evidence.clone(),
    };

    save_state(&snapshot).map_err(|err| format!("Failed to save state: {}", err))
}

async fn gossip_blocks(state: &AppState, blocks: Vec<Block>) -> Result<(), String> {
    let targets = {
        let peers = state.peers.lock().await;
        peers.clone()
    };

    let mut sent = 0u64;
    let mut failed = 0u64;

    for block in blocks {
        let (ok, err) = state
            .p2p_service
            .broadcast_block(targets.clone(), block)
            .await;
        sent += ok;
        failed += err;
    }

    let mut metrics = state.metrics.lock().await;
    metrics.gossip_sent += sent;
    metrics.gossip_failed += failed;

    Ok(())
}

async fn gossip_transaction(state: &AppState, transaction: Transaction) {
    let targets = {
        let peers = state.peers.lock().await;
        peers.clone()
    };
    if targets.is_empty() {
        return;
    }
    let (sent, failed) = state
        .p2p_service
        .broadcast_transaction(targets, transaction)
        .await;
    let mut metrics = state.metrics.lock().await;
    metrics.gossip_sent += sent;
    metrics.gossip_failed += failed;
}

/// Constant-time string comparison (HM-07): token checks must not leak
/// prefix-match timing information.
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut result = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        result |= x ^ y;
    }
    result == 0
}

fn authorize_p2p(headers: &HeaderMap, state: &AppState) -> bool {
    let Some(supplied) = headers.get("x-p2p-token").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    // R-05: HMAC-signed self-expiring token (when a signing key is set).
    if let Some(key) = &state.p2p_signing_key {
        if crate::auth::token::is_valid(supplied, key, crate::auth::token::Scope::P2p) {
            return true;
        }
    }
    // Static bearer tokens (constant-time; supports current/previous rotation).
    state
        .p2p_tokens
        .iter()
        .any(|t| constant_time_eq(t, supplied))
}

/// Lower a peer's reputation for misbehavior; count a ban when it triggers.
async fn penalize_peer(state: &AppState, node_id: &str) {
    if node_id.trim().is_empty() {
        return;
    }
    let banned = {
        let mut book = state.peer_book.lock().await;
        book.record_bad(node_id)
    };
    let mut metrics = state.metrics.lock().await;
    metrics.invalid_from_peers += 1;
    if banned {
        metrics.peers_banned += 1;
    }
}

/// Raise a peer's reputation for a useful contribution.
async fn reward_peer(state: &AppState, node_id: &str) {
    if node_id.trim().is_empty() {
        return;
    }
    let mut book = state.peer_book.lock().await;
    book.record_good(node_id);
}

fn authorize_admin(headers: &HeaderMap, state: &AppState) -> bool {
    let Some(supplied) = headers.get("x-admin-token").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    // R-05: HMAC-signed self-expiring token (when a signing key is set).
    if let Some(key) = &state.admin_signing_key {
        if crate::auth::token::is_valid(supplied, key, crate::auth::token::Scope::Admin) {
            return true;
        }
    }
    // Static bearer tokens (constant-time; supports current/previous rotation).
    state
        .admin_tokens
        .iter()
        .any(|t| constant_time_eq(t, supplied))
}

/// Chain state with all queued (not yet mined) transactions applied — the
/// view against which new submissions are validated so queued nonces and
/// balances chain correctly.
fn project_pending_state(
    chain_state: &ChainState,
    pending: &[Transaction],
    next_height: u64,
) -> ChainState {
    let mut projected = chain_state.clone();
    for tx in pending {
        // Already verified at admission (`queue_transaction`). Re-verifying
        // here would cost one signature check per pooled transaction on
        // EVERY submission — O(n) work per request, n requests, all of it
        // attacker-triggerable, and none of it adding safety.
        let _ = projected.apply_verified(tx, next_height);
    }
    projected
}

/// Validate and queue a transaction into the pending pool, then gossip it.
/// The transaction must be statelessly valid AND apply cleanly on top of the
/// chain state plus everything already queued.
async fn queue_transaction(state: &AppState, mut tx: Transaction) -> Result<(), String> {
    if tx.transaction_type == TransactionType::Reward {
        return Err("Reward transactions cannot be submitted".to_string());
    }

    // Stamp THIS node's network onto the transaction before verifying.
    //
    // The chain id is part of the signed message, so a client that signed for
    // a different network simply fails verification below — there is nothing
    // to trust in a client-supplied chain id, and nothing to check, because
    // the only value that can produce a valid signature here is this one. It
    // is what stops a transaction signed while testing from being replayed
    // against real funds.
    tx.chain_id = {
        let chain = state.chain.lock().await;
        chain.state.chain_id.clone()
    };

    tx.verify_for_block("__queue__")
        .map_err(|err| format!("Invalid transaction: {}", err))?;

    {
        let chain = state.chain.lock().await;
        let mut pending = state.pending_transactions.lock().await;

        if pending.len() >= MAX_PENDING_TXS {
            return Err("Mempool is full; retry after the next block".to_string());
        }
        if pending.iter().any(|queued| queued.id == tx.id) {
            return Ok(()); // duplicate gossip — already queued
        }

        let next_height = chain.blocks.len() as u64;
        let mut projected = project_pending_state(&chain.state, &pending, next_height);
        // `verify_for_block` ran above; the network check is inside
        // `apply_verified`, so this still refuses a foreign-chain signature.
        projected
            .apply_verified(&tx, next_height)
            .map_err(|err| format!("Transaction not applicable: {}", err))?;

        pending.push(tx.clone());
    }

    let _ = persist_state(state).await;

    let state_clone = state.clone();
    tokio::spawn(async move {
        gossip_transaction(&state_clone, tx).await;
    });
    Ok(())
}

/// What this binary is, and what it was built from.
///
/// Public and unauthenticated on purpose. Its whole job is to let an
/// operator — or a reviewer with nothing but an HTTP client — answer "is the
/// fix actually running?" in one request. Before this existed the answer was
/// unobtainable: there was no version endpoint and no commit compiled in, so
/// a node could not be matched to a commit even with shell access to its
/// host. "The repository contains the fix" is not evidence that the process
/// serving traffic does.
///
/// It reveals nothing sensitive. The commit id is public in an open
/// repository, and the chain id is already in every signature.
#[derive(Serialize)]
pub struct BuildInfoResponse {
    /// Crate name and version from Cargo.
    pub name: String,
    pub version: String,
    /// The commit this binary was compiled from, or `unknown` when the build
    /// had neither a git tree nor `HIKMALAYER_BUILD_COMMIT`. A `-dirty`
    /// suffix means the working tree had uncommitted changes, so the commit
    /// id alone does not describe what was built.
    pub commit: String,
    /// True when `commit` identifies a real commit — i.e. it is neither
    /// `unknown` nor a modified tree. A deployment check should require this.
    pub commit_is_exact: bool,
    pub built_at: String,
    /// The network this node serves. Part of chain identity, so a node on the
    /// wrong network is as wrong as one on the wrong commit.
    pub chain_id: String,
}

async fn get_build_info(State(state): State<AppState>) -> Json<BuildInfoResponse> {
    let commit = env!("HIKMALAYER_BUILD_COMMIT").to_string();
    let chain_id = {
        let chain = state.chain.lock().await;
        chain.state.chain_id.clone()
    };
    Json(BuildInfoResponse {
        name: env!("CARGO_PKG_NAME").to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit_is_exact: commit != "unknown" && !commit.ends_with("-dirty"),
        commit,
        built_at: env!("HIKMALAYER_BUILD_TIME").to_string(),
        chain_id,
    })
}

pub fn api_routes() -> Router<AppState> {
    Router::new()
        // Certificate routes
        .route("/certificates/issue", post(issue_certificate))
        .route("/certificates/verify", post(verify_certificate))
        .route("/certificates/attest", post(attest_certificate))
        // On-chain verifiable credentials (Proof-of-Credential)
        .route("/credentials/issue", post(issue_credential))
        .route("/credentials/revoke", post(revoke_credential))
        .route("/credentials/{id}", get(get_credential))
        .route("/credentials/{id}/proof", get(get_credential_proof))
        // Token routes
        .route("/tokens/transfer", post(transfer_tokens))
        .route("/tokens/faucet", post(faucet_tokens))
        .route("/tokens/balance/{account}", get(get_token_balance))
        .route("/tokens/nonce/{account}", get(get_account_nonce))
        // Native token standard (HTS): ecosystem assets for the DEX.
        .route("/assets/create", post(create_token))
        .route("/assets/transfer", post(send_token))
        .route("/assets/burn", post(burn_token))
        .route("/assets", get(list_tokens))
        .route("/assets/{token_id}", get(get_token))
        .route(
            "/assets/{token_id}/balance/{account}",
            get(get_token_holding),
        )
        // Native AMM DEX (constant-product HKM<->token pools).
        .route("/dex/add", post(add_liquidity))
        .route("/dex/remove", post(remove_liquidity))
        .route("/dex/swap", post(swap))
        .route("/dex/pools", get(list_pools))
        .route("/dex/pool/{token_id}", get(get_pool))
        .route("/dex/position/{token_id}/{account}", get(get_lp_position))
        .route(
            "/dex/quote/{token_id}/{direction}/{amount_in}",
            get(swap_quote),
        )
        .route("/fees", get(get_fees))
        // Blockchain routes
        .route("/blocks", get(get_blocks))
        .route("/blocks/{index}", get(get_block_by_index))
        .route("/blockchain/stats", get(get_blockchain_stats))
        // Build provenance. Unauthenticated: it is how anyone verifies which
        // commit is actually serving traffic.
        .route("/version", get(get_build_info))
        .route("/blockchain/state", get(get_state_summary))
        // Mining routes
        .route("/mine", post(mine_block))
        .route("/mine/propose", post(propose_block))
        .route("/mine/submit", post(submit_block))
        .route("/mining/difficulty", get(get_mining_difficulty))
        .route("/mining/difficulty", post(set_mining_difficulty))
        // Validation routes
        .route("/blockchain/validate", get(validate_blockchain))
        .route("/blocks/{index}/validate", get(validate_block))
        .route("/validate", get(validate_chain)) // Tutorial compatibility
        // Transaction routes
        .route("/transactions/pending", get(get_pending_transactions))
        // Explorer routes (structured, pagination and search)
        .route("/explorer/overview", get(get_explorer_overview))
        .route("/explorer/blocks", get(get_explorer_blocks))
        .route(
            "/explorer/blocks/index/{index}",
            get(get_explorer_block_by_index),
        )
        .route(
            "/explorer/blocks/hash/{hash}",
            get(get_explorer_block_by_hash),
        )
        .route("/explorer/search/{query}", get(search_explorer))
        .route(
            "/explorer/transactions/pending",
            get(get_pending_transactions_structured),
        )
        // Staking routes
        .route("/staking/deposit", post(stake_tokens))
        .route("/staking/withdraw", post(withdraw_stake))
        .route("/staking/validators", get(list_validators))
        .route("/staking/unbonding/{address}", get(get_unbonding))
        .route("/tokens/vest", post(vest_tokens))
        .route("/vesting/{address}", get(get_vesting))
        // P2P routes
        .route("/p2p/peers", get(list_peers))
        .route("/p2p/peers/register", post(register_peer))
        .route("/p2p/block", post(receive_block))
        .route("/p2p/blocks", post(receive_blocks))
        .route("/p2p/chain", get(get_p2p_chain))
        .route("/p2p/head", get(get_p2p_head))
        .route("/p2p/blocks/{from_height}", get(get_p2p_blocks_from))
        .route("/p2p/peers/scores", get(get_peer_scores))
        .route("/snapshot", get(get_snapshot))
        .route("/checkpoint", get(get_checkpoint))
        .route("/checkpoint/bundle", get(get_checkpoint_bundle))
        .route("/p2p/protocol", post(receive_protocol_message))
        // Governance & slashing routes
        .route("/governance/config", get(get_governance))
        .route("/governance/config", post(update_governance))
        .route("/slashing/evidence", post(submit_slash_evidence))
        .route("/slashing/evidence", get(list_slash_evidence))
        .route("/slashing/equivocation", post(submit_equivocation))
        // Metrics
        .route("/metrics", get(get_metrics))
}

fn sanitize_pagination(input: PaginationQuery) -> (usize, usize) {
    let offset = input.offset.unwrap_or(0);
    let limit = input.limit.unwrap_or(20).clamp(1, 100);
    (offset, limit)
}

fn to_block_summary(block: &Block) -> ExplorerBlockSummary {
    ExplorerBlockSummary {
        index: block.index,
        hash: block.hash.clone(),
        previous_hash: block.previous_hash.clone(),
        timestamp: block.timestamp.to_rfc3339(),
        tx_count: block.transactions.len(),
        validator: block.validator.clone(),
        difficulty: block.difficulty,
        nonce: block.nonce,
    }
}

fn to_block_detail(block: &Block) -> ExplorerBlockDetail {
    ExplorerBlockDetail {
        block: block.clone(),
        pow_valid: block.has_valid_pow(),
    }
}

// ===== CERTIFICATE ENDPOINTS =====

async fn issue_certificate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CertificateRequest>,
) -> Json<ApiResponse> {
    if !authorize_admin(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized: certificate issuance requires the admin token".to_string(),
        });
    }

    // Update contract state
    let mut contracts = state.contracts.lock().await;
    contracts.issue_certificate(&payload.id, &payload.issued_to, &payload.description);
    drop(contracts);

    // Anchor the issuance on-chain
    let transaction = Transaction::new(
        None,
        payload.issued_to.clone(),
        0,
        TransactionType::Certificate,
    );

    let mut pending = state.pending_transactions.lock().await;
    pending.push(transaction);
    drop(pending);

    let _ = persist_state(&state).await;

    Json(ApiResponse {
        status: "success".to_string(),
        message: format!(
            "Certificate {} issued to {} and added to pending transactions",
            payload.id, payload.issued_to
        ),
    })
}

/// Read-only certificate lookup.
async fn verify_certificate(
    State(state): State<AppState>,
    Json(payload): Json<VerifyCertificateRequest>,
) -> Json<ApiResponse> {
    let contracts = state.contracts.lock().await;
    match contracts.certificates.get(&payload.id) {
        Some(cert) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Certificate {} issued to {} (attested: {})",
                cert.id, cert.issued_to, cert.verified
            ),
        }),
        None => Json(ApiResponse {
            status: "error".to_string(),
            message: format!("Certificate {} not found", payload.id),
        }),
    }
}

/// Admin-gated attestation: marks a certificate as verified.
async fn attest_certificate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<VerifyCertificateRequest>,
) -> Json<ApiResponse> {
    if !authorize_admin(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized: certificate attestation requires the admin token".to_string(),
        });
    }

    let mut contracts = state.contracts.lock().await;
    let success = contracts.verify_certificate(&payload.id);
    drop(contracts);

    let _ = persist_state(&state).await;

    Json(ApiResponse {
        status: if success { "success" } else { "error" }.to_string(),
        message: if success {
            format!("Certificate {} attested", payload.id)
        } else {
            format!("Certificate {} not found", payload.id)
        },
    })
}

// ===== ON-CHAIN VERIFIABLE CREDENTIALS (Proof-of-Credential) =====

#[derive(Serialize)]
pub struct CredentialResponse {
    pub status: String,
    pub message: String,
    pub credential: Option<crate::blockchain::state::CredentialRecord>,
}

#[derive(Serialize)]
pub struct CredentialProofResponse {
    pub status: String,
    pub credential: Option<crate::blockchain::state::CredentialRecord>,
    /// Chain height at which this proof was produced.
    pub height: u64,
    /// State root committing to the credential registry at `height`.
    pub state_root: String,
    /// Hash of the block that committed `state_root` (PoW + validator
    /// signed) — the anchor a third party checks against the network.
    pub block_hash: String,
}

/// Queue a signed credential action (issue or revoke) as an on-chain
/// transaction. Permissionless: any account can issue credentials it signs;
/// only the on-chain issuer can revoke.
async fn queue_credential_action(
    state: &AppState,
    payload: CredentialWriteRequest,
    revoke: bool,
) -> Json<CredentialResponse> {
    let action = CredentialAction {
        id: payload.id.clone(),
        subject: payload.subject.clone(),
        data_hash: payload.data_hash.clone(),
        revoke,
    };

    let mut tx = Transaction::new(
        Some(payload.issuer.clone()),
        payload.subject.clone(),
        0,
        TransactionType::Certificate,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    tx.credential = Some(action);

    match queue_transaction(state, tx).await {
        Ok(()) => Json(CredentialResponse {
            status: "success".to_string(),
            message: format!(
                "Credential {} {} queued; it takes effect when mined into a block",
                payload.id,
                if revoke { "revocation" } else { "issuance" }
            ),
            credential: None,
        }),
        Err(message) => Json(CredentialResponse {
            status: "error".to_string(),
            message,
            credential: None,
        }),
    }
}

async fn issue_credential(
    State(state): State<AppState>,
    Json(payload): Json<CredentialWriteRequest>,
) -> Json<CredentialResponse> {
    queue_credential_action(&state, payload, false).await
}

async fn revoke_credential(
    State(state): State<AppState>,
    Json(payload): Json<CredentialWriteRequest>,
) -> Json<CredentialResponse> {
    queue_credential_action(&state, payload, true).await
}

async fn get_credential(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<CredentialResponse> {
    let chain = state.chain.lock().await;
    match chain.state.credentials.get(&id) {
        Some(record) => Json(CredentialResponse {
            status: "success".to_string(),
            message: if record.revoked {
                format!("Credential {} is REVOKED", id)
            } else {
                format!("Credential {} is valid", id)
            },
            credential: Some(record.clone()),
        }),
        None => Json(CredentialResponse {
            status: "error".to_string(),
            message: format!("Credential {} not found", id),
            credential: None,
        }),
    }
}

/// Portable credential proof: the record plus the chain commitment
/// (height, state root, committing block hash). A third party verifies the
/// state root against any honest node — or replays the chain — without
/// trusting this node.
async fn get_credential_proof(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<CredentialProofResponse> {
    let chain = state.chain.lock().await;
    let credential = chain.state.credentials.get(&id).cloned();
    Json(CredentialProofResponse {
        status: if credential.is_some() {
            "success".to_string()
        } else {
            "error".to_string()
        },
        credential,
        height: chain.tip_index(),
        state_root: chain.state.state_root(),
        block_hash: chain.latest_hash(),
    })
}

// ===== TOKEN ENDPOINTS =====

async fn transfer_tokens(
    State(state): State<AppState>,
    Json(payload): Json<TokenTransferRequest>,
) -> Json<ApiResponse> {
    if payload.amount == 0 || payload.to.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Transfer requires a recipient and a non-zero amount".to_string(),
        });
    }

    let mut tx = Transaction::new(
        Some(payload.from.clone()),
        payload.to.clone(),
        payload.amount,
        TransactionType::Transfer,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Transfer of {} from {} to {} queued; it executes when mined into a block",
                payload.amount, payload.from, payload.to
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

/// Dev/test faucet: a signed transfer from the treasury account, available
/// only when this node holds the treasury key (admin-gated).
async fn faucet_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<FaucetRequest>,
) -> Json<ApiResponse> {
    if !authorize_admin(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized: faucet requires the admin token".to_string(),
        });
    }
    if payload.amount == 0 || payload.to.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Faucet requires a recipient and a non-zero amount".to_string(),
        });
    }
    let treasury = match &state.treasury_key {
        Some(key) => key.clone(),
        None => {
            return Json(ApiResponse {
                status: "error".to_string(),
                message: "Faucet disabled: this node holds no treasury key \
                          (set TREASURY_PRIVATE_KEY on dev networks)"
                    .to_string(),
            });
        }
    };

    // Next nonce = chain nonce plus queued treasury transactions.
    let nonce = {
        let chain = state.chain.lock().await;
        let pending = state.pending_transactions.lock().await;
        let projected = project_pending_state(&chain.state, &pending, chain.next_index());
        projected.nonce_of(treasury.address()) + 1
    };

    // Scoped to this node's network, exactly as any other client would.
    let chain_id = {
        let chain = state.chain.lock().await;
        chain.state.chain_id.clone()
    };
    let message = Transaction::scoped_signing_message(
        &chain_id,
        &Transaction::transfer_signing_message(
            treasury.address(),
            &payload.to,
            payload.amount,
            nonce,
        ),
    );
    // A hybrid treasury signs both halves; a classical one must carry none.
    let (signature, pq_signature) = match treasury.keys().sign_message(&message) {
        Ok(value) => value,
        Err(err) => {
            return Json(ApiResponse {
                status: "error".to_string(),
                message: format!("Failed to sign faucet transfer: {}", err),
            });
        }
    };

    let mut tx = Transaction::new(
        Some(treasury.address().to_string()),
        payload.to.clone(),
        payload.amount,
        TransactionType::Transfer,
    );
    tx.nonce = nonce;
    tx.public_key = Some(treasury.public_key().to_string());
    tx.signature = Some(signature);
    tx.pq_public_key = treasury.pq_public_key().map(str::to_string);
    tx.pq_signature = pq_signature;

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Faucet transfer of {} to {} queued; it executes when mined",
                payload.amount, payload.to
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

#[derive(Serialize)]
pub struct FeesResponse {
    pub base_fee: u64,
    pub target_txs: u64,
    pub max_block_txs: usize,
}

/// The current dynamic base fee (per value-bearing transaction) and the
/// congestion parameters that move it.
async fn get_fees(State(state): State<AppState>) -> Json<FeesResponse> {
    let chain = state.chain.lock().await;
    Json(FeesResponse {
        base_fee: chain.state.base_fee,
        target_txs: crate::blockchain::state::BASE_FEE_TARGET_TXS,
        max_block_txs: MAX_BLOCK_TXS,
    })
}

async fn get_token_balance(
    State(state): State<AppState>,
    Path(account): Path<String>,
) -> Json<BalanceResponse> {
    let chain = state.chain.lock().await;
    let balance = chain.state.balance_of(&account);
    Json(BalanceResponse { account, balance })
}

async fn get_account_nonce(
    State(state): State<AppState>,
    Path(account): Path<String>,
) -> Json<NonceStateResponse> {
    let chain = state.chain.lock().await;
    let pending = state.pending_transactions.lock().await;
    let projected = project_pending_state(&chain.state, &pending, chain.next_index());
    Json(NonceStateResponse {
        next_nonce: projected.nonce_of(&account) + 1,
        base_fee: chain.state.base_fee,
        account,
    })
}

// ===== BLOCKCHAIN ENDPOINTS =====

async fn get_blocks(State(state): State<AppState>) -> Json<Vec<String>> {
    let chain = state.chain.lock().await;
    let block_data: Vec<String> = chain.blocks.iter().map(|b| format!("{:?}", b)).collect();
    Json(block_data)
}

async fn get_block_by_index(
    State(state): State<AppState>,
    Path(index): Path<usize>,
) -> Json<Option<String>> {
    let chain = state.chain.lock().await;

    if index < chain.blocks.len() {
        Json(Some(format!("{:?}", chain.blocks[index])))
    } else {
        Json(None)
    }
}

async fn get_blockchain_stats(State(state): State<AppState>) -> Json<BlockchainStats> {
    let chain = state.chain.lock().await;
    let pending = state.pending_transactions.lock().await;
    let governance = state.governance.lock().await;

    Json(BlockchainStats {
        total_blocks: chain.blocks.len(),
        pending_transactions: pending.len(),
        difficulty: chain.difficulty,
        is_valid: chain.quick_integrity(),
        latest_hash: chain.latest_hash(),
        finalized_height: chain.finalized_height,
        finality_depth: governance.finality_depth,
        state_root: chain.state.state_root(),
        total_supply: chain.state.total_supply,
        burned: chain.state.burned,
        base_fee: chain.state.base_fee,
    })
}

async fn get_state_summary(State(state): State<AppState>) -> Json<StateSummaryResponse> {
    let chain = state.chain.lock().await;
    let staked = chain
        .state
        .balance_of(crate::blockchain::state::STAKING_POOL_ACCOUNT);
    Json(StateSummaryResponse {
        chain_id: chain.state.chain_id.clone(),
        height: chain.tip_index(),
        state_root: chain.state.state_root(),
        total_supply: chain.state.total_supply,
        burned: chain.state.burned,
        staked,
        validators: chain.state.validator_set().len(),
        accounts: chain.state.balances.len(),
    })
}

async fn get_explorer_overview(State(state): State<AppState>) -> Json<ExplorerOverview> {
    let chain = state.chain.lock().await;
    let pending = state.pending_transactions.lock().await;
    let peers = state.peers.lock().await;

    Json(ExplorerOverview {
        total_blocks: chain.blocks.len(),
        finalized_height: chain.finalized_height,
        pending_transactions: pending.len(),
        difficulty: chain.difficulty,
        latest_hash: chain.latest_hash(),
        peers: peers.len(),
        validators: chain.state.validator_set().len(),
        chain_valid: chain.quick_integrity(),
    })
}

async fn get_explorer_blocks(
    State(state): State<AppState>,
    Query(pagination): Query<PaginationQuery>,
) -> Json<ExplorerBlockListResponse> {
    let chain = state.chain.lock().await;
    let (offset, limit) = sanitize_pagination(pagination);
    let total = chain.blocks.len();
    let safe_offset = offset.min(total);
    let end = (safe_offset + limit).min(total);

    // Return latest blocks first for explorer UX.
    let mut blocks: Vec<ExplorerBlockSummary> = chain
        .blocks
        .iter()
        .rev()
        .skip(safe_offset)
        .take(end.saturating_sub(safe_offset))
        .map(to_block_summary)
        .collect();

    // Newest first.
    blocks.sort_by_key(|block| std::cmp::Reverse(block.index));

    Json(ExplorerBlockListResponse {
        total,
        offset: safe_offset,
        limit,
        blocks,
    })
}

async fn get_explorer_block_by_index(
    State(state): State<AppState>,
    Path(index): Path<usize>,
) -> Json<Option<ExplorerBlockDetail>> {
    let chain = state.chain.lock().await;
    let found = chain.blocks.get(index).map(to_block_detail);
    Json(found)
}

async fn get_explorer_block_by_hash(
    State(state): State<AppState>,
    Path(hash): Path<String>,
) -> Json<Option<ExplorerBlockDetail>> {
    // Security hardening: limit path length for hash lookup.
    if hash.len() > 128 || hash.is_empty() {
        return Json(None);
    }
    let chain = state.chain.lock().await;
    let found = chain
        .blocks
        .iter()
        .find(|block| block.hash == hash)
        .map(to_block_detail);
    Json(found)
}

async fn search_explorer(
    State(state): State<AppState>,
    Path(query): Path<String>,
) -> Json<ExplorerSearchResponse> {
    if query.len() > 128 {
        return Json(ExplorerSearchResponse {
            query,
            block_by_hash: None,
            block_by_index: None,
            pending_matches: Vec::new(),
        });
    }

    let chain = state.chain.lock().await;
    let pending = state.pending_transactions.lock().await;

    let block_by_hash = chain
        .blocks
        .iter()
        .find(|block| block.hash == query || block.hash.starts_with(&query))
        .map(to_block_detail);

    let block_by_index = query
        .parse::<usize>()
        .ok()
        .and_then(|index| chain.blocks.get(index))
        .map(to_block_detail);

    let pending_matches: Vec<Transaction> = pending
        .iter()
        .filter(|tx| {
            tx.id == query
                || tx.id.starts_with(&query)
                || tx.to.contains(&query)
                || tx.from.as_ref().is_some_and(|value| value.contains(&query))
        })
        .cloned()
        .collect();

    Json(ExplorerSearchResponse {
        query,
        block_by_hash,
        block_by_index,
        pending_matches,
    })
}

// ===== MINING ENDPOINTS =====

/// Everything needed to build the next block for the PoS-selected validator.
struct BlockPlan {
    validator: String,
    public_key: String,
    slot_input: String,
    transactions: Vec<String>,
    state_root: String,
    included_ids: Vec<String>,
}

/// Select the validator for the next slot, execute the pending transactions
/// against the current chain state, and commit to the resulting state root.
///
/// Leader rotation: round 0's PoS-selected leader is the primary; every
/// SLOT_TIMEOUT_SECONDS without a block opens the next round's leader as a
/// fallback (mirroring consensus validation), so an offline leader can
/// never stall block production. When `producer` is set (the local /mine
/// path), the plan is built for that validator at its smallest open round;
/// otherwise (external propose flow) it targets the highest-priority
/// currently-open leader.
fn plan_block(
    chain: &Blockchain,
    pending: &[Transaction],
    producer: Option<&str>,
) -> Result<BlockPlan, String> {
    // Empty blocks ARE produced.
    //
    // Refusing them would tie block height to user traffic, and height is
    // what drives the chain's clock: the emission schedule is defined per
    // height (a halving every 9,500,000 blocks assumes ~15s blocks, not
    // "whenever someone transacts"), vesting releases per block, unbonding
    // completes per block, and the slashing window is measured in blocks. On
    // a quiet chain none of that would advance — locked funds would never
    // release and emission would silently fall behind schedule.
    //
    // Producing a reward-only block also keeps the validator's incentive
    // aligned: there is always a reason to build the next block.

    let next_index = chain.next_index();
    // Slot seeds come from the VRF randomness beacon: unbiasable by grinding.
    let (validator, slot_input) = match producer {
        Some(addr) => match chain.eligible_slot_for(addr) {
            Some((_, input)) => (addr.to_string(), input),
            None => {
                let primary = chain
                    .open_leaders()
                    .into_iter()
                    .next()
                    .map(|(_, leader, _)| leader)
                    .ok_or_else(|| {
                        "No validators available. Stake tokens to become a validator.".to_string()
                    })?;
                return Err(format!(
                    "PoS: validator {} is not an eligible leader for this slot. Current leader \
                     is {}; a fallback leader rotates in every {}s without a block.",
                    addr,
                    primary,
                    crate::blockchain::chain::SLOT_TIMEOUT_SECONDS
                ));
            }
        },
        None => chain
            .open_leaders()
            .into_iter()
            .next()
            .map(|(_, leader, input)| (leader, input))
            .ok_or_else(|| {
                "No validators available. Stake tokens to become a validator.".to_string()
            })?,
    };
    let public_key = chain
        .state
        .stakers
        .get(&validator)
        .map(|info| info.public_key.clone())
        .ok_or_else(|| "Selected validator not registered".to_string())?;

    // Execute pending transactions in order; skip any that no longer
    // apply; cap the block size.
    let mut post_state = chain.state.clone();
    let mut transactions = Vec::with_capacity(pending.len().min(MAX_BLOCK_TXS) + 1);
    let mut included_ids = Vec::with_capacity(pending.len().min(MAX_BLOCK_TXS));
    for tx in pending {
        if included_ids.len() >= MAX_BLOCK_TXS {
            break;
        }
        if tx.verify_for_block(&validator).is_err() {
            continue;
        }
        // Verified on the line above.
        if post_state.apply_verified(tx, next_index).is_err() {
            continue;
        }
        transactions.push(
            serde_json::to_string(tx)
                .map_err(|err| format!("Failed to serialize transaction: {}", err))?,
        );
        included_ids.push(tx.id.clone());
    }

    let reward_recipient = if chain.genesis_treasury.is_empty() {
        validator.clone()
    } else {
        chain.genesis_treasury.clone()
    };
    let reward = Transaction::new_reward(&reward_recipient, next_index);
    post_state
        .apply_verified(&reward, next_index)
        .map_err(|err| format!("Failed to apply reward: {}", err))?;
    transactions.push(
        serde_json::to_string(&reward)
            .map_err(|err| format!("Failed to serialize reward transaction: {}", err))?,
    );
    // Mirror consensus: block-boundary housekeeping before the root.
    post_state.end_block(next_index, &validator);

    Ok(BlockPlan {
        validator,
        public_key,
        slot_input,
        transactions,
        state_root: post_state.state_root(),
        included_ids,
    })
}

/// Construct (and PoW-mine) a block on the blocking thread pool so the
/// synchronous mining loop never stalls the async executor.
async fn build_block_off_thread(
    index: u64,
    transactions: Vec<String>,
    previous_hash: String,
    difficulty: usize,
    validator: String,
    public_key: String,
    state_root: String,
) -> Result<Block, String> {
    tokio::task::spawn_blocking(move || {
        Block::new(
            index,
            transactions,
            previous_hash,
            difficulty,
            Some(validator),
            Some(public_key),
            None,
            state_root,
        )
    })
    .await
    .map_err(|err| format!("Mining task failed: {}", err))
}

/// Remove pending transactions that were included in accepted blocks or can
/// no longer apply (their nonce was consumed on-chain).
pub(crate) async fn prune_pending(state: &AppState, accepted: &[Block]) {
    let included_ids: HashSet<String> = accepted
        .iter()
        .flat_map(|block| block.transactions.iter())
        .filter_map(|tx_str| serde_json::from_str::<Transaction>(tx_str).ok())
        .map(|tx| tx.id)
        .collect();

    let chain = state.chain.lock().await;
    let mut pending = state.pending_transactions.lock().await;
    pending.retain(|tx| {
        if included_ids.contains(&tx.id) {
            return false;
        }
        match (&tx.from, tx.nonce) {
            (Some(from), nonce) if nonce > 0 => nonce > chain.state.nonce_of(from),
            _ => true,
        }
    });
}

/// Sync with peers after observing a block that does not extend our tip:
/// fetch their chains and adopt the heaviest valid one (fork choice).
async fn sync_with_peers(state: AppState) {
    let peers = {
        let peers = state.peers.lock().await;
        peers.clone()
    };
    if peers.is_empty() {
        return;
    }

    let finality_depth = {
        let governance = state.governance.lock().await;
        governance.finality_depth
    };

    for peer in peers {
        let Some(remote_chain) = state.p2p_service.fetch_chain(&peer).await else {
            continue;
        };

        let adopted = {
            let mut chain = state.chain.lock().await;
            match chain.try_adopt_chain(&remote_chain) {
                Ok(true) => {
                    chain.apply_finality(finality_depth);
                    true
                }
                _ => false,
            }
        };

        if adopted {
            let mut metrics = state.metrics.lock().await;
            metrics.reorgs += 1;
            drop(metrics);
            prune_pending(&state, &[]).await;
            let _ = persist_state(&state).await;
        }
    }
}

/// Mine and sign a block with this node's own validator key. Only succeeds
/// when PoS selected this node's validator for the next slot.
async fn mine_block(State(state): State<AppState>) -> Json<MiningResponse> {
    let finality_depth = {
        let governance = state.governance.lock().await;
        governance.finality_depth
    };

    let validator_key = match &state.validator_key {
        Some(key) => key.clone(),
        None => {
            return Json(MiningResponse {
                status: "error".to_string(),
                message: "This node has no validator key (set VALIDATOR_PRIVATE_KEY). \
                          External validators can use POST /mine/propose and /mine/submit."
                    .to_string(),
                block_index: 0,
                transactions_count: 0,
            });
        }
    };

    let pending = state.pending_transactions.lock().await;
    let chain = state.chain.lock().await;

    // Plan for THIS node's validator: eligible at round 0 when it is the
    // primary leader, or at a later round once the slot timeout has rotated
    // leadership to it.
    let plan = match plan_block(&chain, &pending, Some(validator_key.address())) {
        Ok(plan) => plan,
        Err(message) => {
            drop(chain);
            drop(pending);
            let status =
                if message.contains("No pending") || message.contains("not an eligible leader") {
                    "info"
                } else {
                    "error"
                };
            return Json(MiningResponse {
                status: status.to_string(),
                message,
                block_index: 0,
                transactions_count: 0,
            });
        }
    };

    if plan.public_key != *validator_key.public_key() {
        drop(chain);
        drop(pending);
        return Json(MiningResponse {
            status: "error".to_string(),
            message: "Local validator key does not match this validator's registered public key"
                .to_string(),
            block_index: 0,
            transactions_count: 0,
        });
    }

    let transactions_count = plan.transactions.len();
    let mine_index = chain.next_index();
    let mine_prev_hash = chain.latest_hash();
    let mine_difficulty = chain.current_difficulty;
    // Release the locks while PoW runs on the blocking pool.
    drop(chain);
    drop(pending);

    let built = build_block_off_thread(
        mine_index,
        plan.transactions.clone(),
        mine_prev_hash.clone(),
        mine_difficulty,
        plan.validator.clone(),
        plan.public_key.clone(),
        plan.state_root.clone(),
    )
    .await;

    let mut pending = state.pending_transactions.lock().await;
    let mut chain = state.chain.lock().await;
    let mut block = match built {
        Ok(block) => block,
        Err(message) => {
            drop(chain);
            drop(pending);
            return Json(MiningResponse {
                status: "error".to_string(),
                message,
                block_index: 0,
                transactions_count: 0,
            });
        }
    };
    if chain.latest_hash() != mine_prev_hash {
        drop(chain);
        drop(pending);
        return Json(MiningResponse {
            status: "info".to_string(),
            message: "Chain tip moved while mining; retry".to_string(),
            block_index: 0,
            transactions_count: 0,
        });
    }

    // VRF contribution for this slot (unique — nothing to grind).
    match validator_key.keys().vrf_prove(&plan.slot_input) {
        Ok((output, proof)) => {
            block.vrf_output = Some(output);
            block.vrf_proof = Some(proof);
        }
        Err(message) => {
            drop(chain);
            drop(pending);
            return Json(MiningResponse {
                status: "error".to_string(),
                message: format!("Failed to compute VRF proof: {}", message),
                block_index: 0,
                transactions_count: 0,
            });
        }
    }

    // Both halves from one call: a hybrid validator's classical signature
    // has to be made with its *derived* secp256k1 key, and signing with the
    // master seed instead would produce a signature that does not match the
    // public key it registered. Resolving once removes that choice.
    let (signature, pq_signature) = match validator_key.keys().sign_block_hash(&block.hash) {
        Ok(value) => value,
        Err(message) => {
            drop(chain);
            drop(pending);
            return Json(MiningResponse {
                status: "error".to_string(),
                message: format!("Failed to sign block: {}", message),
                block_index: 0,
                transactions_count: 0,
            });
        }
    };
    block.validator_signature = Some(signature);

    // Whether the post-quantum half is required is decided by the key
    // registered on chain, so this mirrors exactly what `validate_block_at`
    // will check.
    let needs_pq = chain
        .state
        .stakers
        .get(&plan.validator)
        .map(|info| !info.pq_public_key.is_empty())
        .unwrap_or(false);
    if needs_pq {
        match pq_signature {
            Some(value) => block.validator_pq_signature = Some(value),
            None => {
                drop(chain);
                drop(pending);
                return Json(MiningResponse {
                    status: "error".to_string(),
                    message: "This validator is registered with a post-quantum key, but the \
                              node holds a classical key for it. Set the validator secret as a \
                              hybrid master seed."
                        .to_string(),
                    block_index: 0,
                    transactions_count: 0,
                });
            }
        }
    }

    let post_state = match chain.validate_block_candidate(&block) {
        Ok(post_state) => post_state,
        Err(message) => {
            drop(chain);
            drop(pending);
            return Json(MiningResponse {
                status: "error".to_string(),
                message: format!("Mined block failed validation: {}", message),
                block_index: 0,
                transactions_count: 0,
            });
        }
    };

    let accepted_block = block.clone();
    chain.commit_block(block, post_state);
    chain.apply_finality(finality_depth);
    let block_index = chain.tip_index();

    // Included transactions leave the pending pool.
    let included: HashSet<String> = plan.included_ids.into_iter().collect();
    pending.retain(|tx| !included.contains(&tx.id));

    drop(chain);
    drop(pending);

    let mut metrics = state.metrics.lock().await;
    metrics.blocks_mined += 1;
    drop(metrics);

    let _ = persist_state(&state).await;

    let state_clone = state.clone();
    tokio::spawn(async move {
        let _ = gossip_blocks(&state_clone, vec![accepted_block]).await;
    });

    Json(MiningResponse {
        status: "success".to_string(),
        message: format!(
            "Successfully mined block {} with {} transactions. Validator: {}",
            block_index,
            transactions_count,
            validator_key.address()
        ),
        block_index,
        transactions_count,
    })
}

/// Build (and PoW-mine) an unsigned block candidate for the PoS-selected
/// validator. The validator signs `block_hash` offline (hikma-wallet
/// sign-block) and submits the signed block to /mine/submit. Chain state is
/// not modified.
#[derive(Deserialize, Default)]
pub struct ProposeQuery {
    /// Optional validator address to plan for. Must be an eligible leader
    /// (primary, or a fallback whose round has opened). Defaults to the
    /// highest-priority currently-open leader.
    pub validator: Option<String>,
}

async fn propose_block(
    State(state): State<AppState>,
    Query(query): Query<ProposeQuery>,
) -> Json<ProposeBlockResponse> {
    let pending = state.pending_transactions.lock().await;
    let chain = state.chain.lock().await;

    let plan = match plan_block(&chain, &pending, query.validator.as_deref()) {
        Ok(plan) => plan,
        Err(message) => {
            return Json(ProposeBlockResponse {
                status: "error".to_string(),
                message,
                selected_validator: None,
                block: None,
                block_hash: None,
                vrf_input: None,
            });
        }
    };

    let block = chain.create_block(
        plan.transactions,
        Some(plan.validator.clone()),
        Some(plan.public_key),
        plan.state_root,
    );

    let block_hash = block.hash.clone();
    Json(ProposeBlockResponse {
        status: "success".to_string(),
        message: format!(
            "Block candidate created for validator {}. Sign block_hash with the validator's \
             private key (hikma-wallet sign-block), compute the VRF proof over vrf_input \
             (hikma-wallet vrf-prove), set validator_signature, vrf_output, and vrf_proof \
             on the block, and POST it to /mine/submit.",
            plan.validator
        ),
        selected_validator: Some(plan.validator),
        block: Some(block),
        block_hash: Some(block_hash),
        vrf_input: Some(plan.slot_input),
    })
}

/// Accept a fully signed block produced via /mine/propose (or by any
/// validator client). The block passes full consensus validation including
/// state-root verification.
async fn submit_block(
    State(state): State<AppState>,
    Json(block): Json<Block>,
) -> Json<MiningResponse> {
    let finality_depth = {
        let governance = state.governance.lock().await;
        governance.finality_depth
    };

    let mut chain = state.chain.lock().await;
    let post_state = match chain.validate_block_candidate(&block) {
        Ok(post_state) => post_state,
        Err(message) => {
            drop(chain);
            let mut metrics = state.metrics.lock().await;
            metrics.blocks_rejected += 1;
            drop(metrics);
            return Json(MiningResponse {
                status: "error".to_string(),
                message,
                block_index: 0,
                transactions_count: 0,
            });
        }
    };

    let accepted_block = block.clone();
    let transactions_count = block.transactions.len();
    chain.commit_block(block, post_state);
    chain.apply_finality(finality_depth);
    let block_index = chain.tip_index();
    drop(chain);

    prune_pending(&state, std::slice::from_ref(&accepted_block)).await;

    let mut metrics = state.metrics.lock().await;
    metrics.blocks_mined += 1;
    drop(metrics);

    let _ = persist_state(&state).await;

    let state_clone = state.clone();
    let gossip_block = accepted_block.clone();
    tokio::spawn(async move {
        let _ = gossip_blocks(&state_clone, vec![gossip_block]).await;
    });

    Json(MiningResponse {
        status: "success".to_string(),
        message: format!(
            "Signed block accepted at height {}. Validator: {}",
            block_index,
            accepted_block.validator.as_deref().unwrap_or("unknown")
        ),
        block_index,
        transactions_count,
    })
}

async fn get_mining_difficulty(State(state): State<AppState>) -> Json<DifficultyResponse> {
    let chain = state.chain.lock().await;
    Json(DifficultyResponse {
        current_difficulty: chain.current_difficulty,
    })
}

async fn set_mining_difficulty(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DifficultyRequest>,
) -> Json<ApiResponse> {
    if !authorize_admin(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized: this endpoint requires the admin token".to_string(),
        });
    }
    let _ = payload;
    let chain = state.chain.lock().await;
    Json(ApiResponse {
        status: "error".to_string(),
        message: format!(
            "Difficulty is consensus-derived: it retargets every {} blocks toward              {}s block time and is currently {}. Operators can no longer set it.",
            crate::blockchain::chain::RETARGET_INTERVAL,
            crate::blockchain::chain::TARGET_BLOCK_SECONDS,
            chain.current_difficulty
        ),
    })
}

// ===== STAKING ENDPOINTS =====

async fn stake_tokens(
    State(state): State<AppState>,
    Json(payload): Json<StakeRequest>,
) -> Json<StakeResponse> {
    if payload.amount == 0 {
        return Json(StakeResponse {
            status: "error".to_string(),
            message: "Stake amount must be greater than zero".to_string(),
            total_stake: 0,
        });
    }

    let mut tx = Transaction::new(
        Some(payload.address.clone()),
        crate::blockchain::state::STAKING_POOL_ACCOUNT.to_string(),
        payload.amount,
        TransactionType::Stake,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.vrf_public_key = payload.vrf_public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();

    match queue_transaction(&state, tx).await {
        Ok(()) => {
            let chain = state.chain.lock().await;
            let total_stake = chain
                .state
                .balance_of(crate::blockchain::state::STAKING_POOL_ACCOUNT);
            Json(StakeResponse {
                status: "success".to_string(),
                message: format!(
                    "Stake of {} for {} queued; the validator activates when the \
                     transaction is mined into a block",
                    payload.amount, payload.address
                ),
                total_stake,
            })
        }
        Err(message) => Json(StakeResponse {
            status: "error".to_string(),
            message,
            total_stake: 0,
        }),
    }
}

async fn withdraw_stake(
    State(state): State<AppState>,
    Json(payload): Json<StakeRequest>,
) -> Json<StakeResponse> {
    if payload.amount == 0 {
        return Json(StakeResponse {
            status: "error".to_string(),
            message: "Withdraw amount must be greater than zero".to_string(),
            total_stake: 0,
        });
    }

    let mut tx = Transaction::new(
        Some(payload.address.clone()),
        payload.address.clone(),
        payload.amount,
        TransactionType::Withdraw,
    );
    tx.nonce = payload.nonce;
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();

    match queue_transaction(&state, tx).await {
        Ok(()) => {
            let chain = state.chain.lock().await;
            let total_stake = chain
                .state
                .balance_of(crate::blockchain::state::STAKING_POOL_ACCOUNT);
            Json(StakeResponse {
                status: "success".to_string(),
                message: format!(
                    "Withdrawal of {} for {} queued; once mined it unbonds for {} blocks                      (still slashable) before releasing to the balance",
                    payload.amount,
                    payload.address,
                    crate::blockchain::state::UNBONDING_BLOCKS
                ),
                total_stake,
            })
        }
        Err(message) => Json(StakeResponse {
            status: "error".to_string(),
            message,
            total_stake: 0,
        }),
    }
}

#[derive(Serialize)]
pub struct UnbondingResponse {
    pub address: String,
    pub total_unbonding: u64,
    pub entries: Vec<crate::blockchain::state::UnbondingEntry>,
    pub current_height: u64,
}

#[derive(Serialize)]
pub struct VestingResponse {
    pub address: String,
    /// Tokens still locked (not yet released) across all schedules.
    pub total_locked: u64,
    pub entries: Vec<crate::blockchain::state::VestingEntry>,
    pub current_height: u64,
}

async fn get_unbonding(
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> Json<UnbondingResponse> {
    let chain = state.chain.lock().await;
    Json(UnbondingResponse {
        total_unbonding: chain.state.unbonding_total(&address),
        entries: chain
            .state
            .unbonding
            .get(&address)
            .cloned()
            .unwrap_or_default(),
        current_height: chain.tip_index(),
        address,
    })
}

/// Queue a signed vesting lockup: `amount` moves from the sender into the
/// vesting pool and releases to `to` on a cliff + linear schedule, enforced
/// by consensus. Built for team/investor lockups that must be provable
/// on-chain rather than promised off-chain.
async fn vest_tokens(
    State(state): State<AppState>,
    Json(payload): Json<VestRequest>,
) -> Json<ApiResponse> {
    if payload.amount == 0 || payload.to.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Vest requires a recipient and a non-zero amount".to_string(),
        });
    }

    let mut tx = Transaction::new(
        Some(payload.from.clone()),
        payload.to.clone(),
        payload.amount,
        TransactionType::Vest,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    tx.vesting_cliff_blocks = Some(payload.cliff_blocks);
    tx.vesting_duration_blocks = Some(payload.duration_blocks);

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Vest of {} from {} to {} queued (cliff {} blocks, full vest {} blocks); \
                 it locks when mined into a block",
                payload.amount,
                payload.from,
                payload.to,
                payload.cliff_blocks,
                payload.duration_blocks
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

async fn get_vesting(
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> Json<VestingResponse> {
    let chain = state.chain.lock().await;
    let entries = chain
        .state
        .vesting
        .get(&address)
        .cloned()
        .unwrap_or_default();
    let total_locked = entries
        .iter()
        .map(|entry| entry.total - entry.released)
        .sum();
    Json(VestingResponse {
        total_locked,
        entries,
        current_height: chain.tip_index(),
        address,
    })
}

// ===== NATIVE TOKEN STANDARD (HTS) — ecosystem assets for the DEX =====

/// Issue a new native fungible token. The full initial supply is minted to
/// the creator; supply is fixed thereafter (only reducible by burning). The
/// token id is derived deterministically from (creator, symbol, nonce), so
/// the caller can precompute it.
async fn create_token(
    State(state): State<AppState>,
    Json(payload): Json<TokenCreateRequest>,
) -> Json<ApiResponse> {
    if payload.symbol.trim().is_empty() || payload.initial_supply == 0 {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Token requires a symbol and a non-zero initial supply".to_string(),
        });
    }

    let mut tx = Transaction::new(
        Some(payload.creator.clone()),
        String::new(),
        payload.initial_supply,
        TransactionType::TokenCreate,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    tx.token = Some(crate::blockchain::transaction::TokenAction {
        token_id: String::new(),
        symbol: payload.symbol.clone(),
        name: payload.name.clone(),
        decimals: payload.decimals,
    });

    let token_id = crate::blockchain::transaction::derive_token_id(
        &payload.creator,
        &payload.symbol,
        payload.nonce,
    );

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Token {} ({}) with supply {} queued; it is created when mined. token_id={}",
                payload.symbol, payload.name, payload.initial_supply, token_id
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

/// Transfer native-token units between accounts.
async fn send_token(
    State(state): State<AppState>,
    Json(payload): Json<TokenSendRequest>,
) -> Json<ApiResponse> {
    if payload.amount == 0 || payload.to.trim().is_empty() || payload.token_id.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Token transfer requires token_id, recipient, and a non-zero amount"
                .to_string(),
        });
    }

    let mut tx = Transaction::new(
        Some(payload.from.clone()),
        payload.to.clone(),
        payload.amount,
        TransactionType::TokenTransfer,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    tx.token = Some(crate::blockchain::transaction::TokenAction {
        token_id: payload.token_id.clone(),
        ..Default::default()
    });

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Transfer of {} {} from {} to {} queued",
                payload.amount, payload.token_id, payload.from, payload.to
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

/// Burn native-token units held by the sender, reducing the token's supply.
async fn burn_token(
    State(state): State<AppState>,
    Json(payload): Json<TokenBurnRequest>,
) -> Json<ApiResponse> {
    if payload.amount == 0 || payload.token_id.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Token burn requires token_id and a non-zero amount".to_string(),
        });
    }

    let mut tx = Transaction::new(
        Some(payload.from.clone()),
        String::new(),
        payload.amount,
        TransactionType::TokenBurn,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    tx.token = Some(crate::blockchain::transaction::TokenAction {
        token_id: payload.token_id.clone(),
        ..Default::default()
    });

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Burn of {} {} by {} queued",
                payload.amount, payload.token_id, payload.from
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

async fn list_tokens(
    State(state): State<AppState>,
) -> Json<Vec<crate::blockchain::state::TokenInfo>> {
    let chain = state.chain.lock().await;
    Json(chain.state.tokens.values().cloned().collect())
}

async fn get_token(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
) -> Json<Option<crate::blockchain::state::TokenInfo>> {
    let chain = state.chain.lock().await;
    Json(chain.state.tokens.get(&token_id).cloned())
}

async fn get_token_holding(
    State(state): State<AppState>,
    Path((token_id, account)): Path<(String, String)>,
) -> Json<TokenBalanceResponse> {
    let chain = state.chain.lock().await;
    Json(TokenBalanceResponse {
        balance: chain.state.token_balance_of(&token_id, &account),
        token_id,
        account,
    })
}

// ===== NATIVE AMM DEX — constant-product HKM<->token pools =====

fn amm_action(token_id: String) -> crate::blockchain::transaction::AmmAction {
    crate::blockchain::transaction::AmmAction {
        token_id,
        ..Default::default()
    }
}

/// Deposit HKM + token into a pool (creating it on first provision) for LP
/// shares. `amount_hkm`/`amount_token` are the maximums offered; the pool
/// ratio decides the amounts actually used.
async fn add_liquidity(
    State(state): State<AppState>,
    Json(payload): Json<AddLiquidityRequest>,
) -> Json<ApiResponse> {
    if payload.amount_hkm == 0 || payload.amount_token == 0 || payload.token_id.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "AddLiquidity requires token_id and non-zero HKM + token amounts".to_string(),
        });
    }
    let mut tx = Transaction::new(
        Some(payload.provider.clone()),
        String::new(),
        0,
        TransactionType::AddLiquidity,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    let mut action = amm_action(payload.token_id.clone());
    action.amount_hkm = payload.amount_hkm;
    action.amount_token = payload.amount_token;
    action.min_shares = payload.min_shares;
    tx.amm = Some(action);

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Add-liquidity to {} queued ({} HKM + {} token, min {} shares)",
                payload.token_id, payload.amount_hkm, payload.amount_token, payload.min_shares
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

/// Burn LP shares and withdraw the proportional HKM + token.
async fn remove_liquidity(
    State(state): State<AppState>,
    Json(payload): Json<RemoveLiquidityRequest>,
) -> Json<ApiResponse> {
    if payload.shares == 0 || payload.token_id.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "RemoveLiquidity requires token_id and a non-zero share amount".to_string(),
        });
    }
    let mut tx = Transaction::new(
        Some(payload.provider.clone()),
        String::new(),
        0,
        TransactionType::RemoveLiquidity,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    let mut action = amm_action(payload.token_id.clone());
    action.shares = payload.shares;
    action.min_hkm = payload.min_hkm;
    action.min_token = payload.min_token;
    tx.amm = Some(action);

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Remove-liquidity from {} queued ({} shares)",
                payload.token_id, payload.shares
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

/// Swap HKM<->token against a pool along the constant-product curve.
async fn swap(
    State(state): State<AppState>,
    Json(payload): Json<SwapRequest>,
) -> Json<ApiResponse> {
    if payload.amount_in == 0 || payload.token_id.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Swap requires token_id and a non-zero input amount".to_string(),
        });
    }
    let mut tx = Transaction::new(
        Some(payload.trader.clone()),
        String::new(),
        0,
        TransactionType::Swap,
    );
    tx.nonce = payload.nonce;
    tx.public_key = payload.public_key.clone();
    tx.signature = payload.signature.clone();
    tx.pq_public_key = payload.pq_public_key.clone();
    tx.pq_signature = payload.pq_signature.clone();
    let mut action = amm_action(payload.token_id.clone());
    action.amount_in = payload.amount_in;
    action.hkm_to_token = payload.hkm_to_token;
    action.min_out = payload.min_out;
    tx.amm = Some(action);

    match queue_transaction(&state, tx).await {
        Ok(()) => Json(ApiResponse {
            status: "success".to_string(),
            message: format!(
                "Swap on {} queued ({} in, {}, min {} out)",
                payload.token_id,
                payload.amount_in,
                if payload.hkm_to_token {
                    "HKM->token"
                } else {
                    "token->HKM"
                },
                payload.min_out
            ),
        }),
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

async fn list_pools(State(state): State<AppState>) -> Json<Vec<crate::blockchain::state::Pool>> {
    let chain = state.chain.lock().await;
    Json(chain.state.pools.values().cloned().collect())
}

async fn get_pool(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
) -> Json<Option<crate::blockchain::state::Pool>> {
    let chain = state.chain.lock().await;
    Json(chain.state.pools.get(&token_id).cloned())
}

async fn get_lp_position(
    State(state): State<AppState>,
    Path((token_id, account)): Path<(String, String)>,
) -> Json<LpPositionResponse> {
    let chain = state.chain.lock().await;
    let total_shares = chain
        .state
        .pools
        .get(&token_id)
        .map(|p| p.total_shares)
        .unwrap_or(0);
    Json(LpPositionResponse {
        shares: chain.state.lp_shares_of(&token_id, &account),
        total_shares,
        token_id,
        account,
    })
}

/// Read-only price quote: the exact output for a hypothetical swap at the
/// current reserves (same math consensus applies), so a UI can show price
/// and set a slippage-bounded `min_out`.
async fn swap_quote(
    State(state): State<AppState>,
    Path((token_id, direction, amount_in)): Path<(String, String, u64)>,
) -> Json<Option<SwapQuoteResponse>> {
    let chain = state.chain.lock().await;
    let Some(pool) = chain.state.pools.get(&token_id) else {
        return Json(None);
    };
    if pool.reserve_hkm == 0 || pool.reserve_token == 0 || amount_in == 0 {
        return Json(None);
    }
    let hkm_to_token = direction == "hkm_to_token" || direction == "buy";
    let (reserve_in, reserve_out) = if hkm_to_token {
        (pool.reserve_hkm, pool.reserve_token)
    } else {
        (pool.reserve_token, pool.reserve_hkm)
    };
    let fee_num = crate::blockchain::transaction::AMM_FEE_DENOM
        - crate::blockchain::transaction::SWAP_FEE_BPS;
    let amount_in_with_fee = (amount_in as u128) * (fee_num as u128);
    let amount_out = (amount_in_with_fee * reserve_out as u128
        / ((reserve_in as u128) * crate::blockchain::transaction::AMM_FEE_DENOM as u128
            + amount_in_with_fee)) as u64;
    Json(Some(SwapQuoteResponse {
        token_id,
        hkm_to_token,
        amount_in,
        amount_out,
        reserve_hkm: pool.reserve_hkm,
        reserve_token: pool.reserve_token,
    }))
}

async fn list_validators(State(state): State<AppState>) -> Json<Vec<ValidatorInfo>> {
    let chain = state.chain.lock().await;
    let validators = chain
        .state
        .validator_set()
        .into_iter()
        .map(|staker| ValidatorInfo {
            address: staker.address,
            stake: staker.stake,
            public_key: staker.public_key,
        })
        .collect();
    Json(validators)
}

// ===== P2P ENDPOINTS =====

async fn list_peers(State(state): State<AppState>, headers: HeaderMap) -> Json<Vec<String>> {
    if !authorize_p2p(&headers, &state) {
        return Json(Vec::new());
    }
    let peers = state.peers.lock().await;
    Json(peers.clone())
}

async fn register_peer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<PeerRequest>,
) -> Json<ApiResponse> {
    if !authorize_p2p(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized peer request".to_string(),
        });
    }
    if payload.address.trim().is_empty() {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Peer address cannot be empty".to_string(),
        });
    }

    let mut peers = state.peers.lock().await;
    if !peers.contains(&payload.address) {
        peers.push(payload.address.clone());
        let mut metrics = state.metrics.lock().await;
        metrics.peers_registered += 1;
    }
    drop(peers);
    let _ = persist_state(&state).await;

    Json(ApiResponse {
        status: "success".to_string(),
        message: format!("Registered peer {}", payload.address),
    })
}

/// Serve the full chain to authenticated peers (used for fork choice).
async fn get_p2p_chain(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Blockchain>, StatusCode> {
    if !authorize_p2p(&headers, &state) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let chain = state.chain.lock().await;
    Ok(Json(chain.clone()))
}

/// Where this node's chain stands, without sending the chain.
///
/// The syncer polls this from every peer on every tick to decide whether it
/// is behind and whether the peer is even on the same network. Serving the
/// whole chain for that comparison would make background sync cost more than
/// the chain it is syncing.
async fn get_p2p_head(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<crate::blockchain::chain::ChainHead>, StatusCode> {
    if !authorize_p2p(&headers, &state) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let chain = state.chain.lock().await;
    Ok(Json(chain.head()))
}

/// Blocks from an absolute height onward, capped at `MAX_SYNC_BATCH`.
///
/// This is what lets a brand-new node reconstruct the full history on its
/// own: it walks the chain in bounded batches rather than asking for one
/// JSON document the size of the entire ledger. The cap is ours, not the
/// caller's — `?limit=` may only ask for *fewer* blocks, never more.
async fn get_p2p_blocks_from(
    State(state): State<AppState>,
    Path(from_height): Path<u64>,
    Query(params): Query<BlockRangeQuery>,
    headers: HeaderMap,
) -> Result<Json<Vec<Block>>, StatusCode> {
    if !authorize_p2p(&headers, &state) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let limit = params
        .limit
        .unwrap_or(MAX_SYNC_BATCH)
        .clamp(1, MAX_SYNC_BATCH);
    let chain = state.chain.lock().await;
    Ok(Json(chain.blocks_from(from_height, limit)))
}

/// Accept one block from a peer; on a tip mismatch, trigger fork-choice
/// sync in the background.
async fn accept_peer_block(
    state: &AppState,
    block: Block,
    finality_depth: u64,
) -> Result<u64, String> {
    let mut chain = state.chain.lock().await;

    let post_state = match chain.validate_block_candidate(&block) {
        Ok(post_state) => post_state,
        Err(message) => {
            drop(chain);
            if message.contains("chain tip") {
                let state_clone = state.clone();
                tokio::spawn(async move {
                    sync_with_peers(state_clone).await;
                });
            }
            return Err(message);
        }
    };

    let accepted = block.clone();
    chain.commit_block(block, post_state);
    chain.apply_finality(finality_depth);
    let height = chain.blocks.len() as u64 - 1;
    drop(chain);

    prune_pending(state, std::slice::from_ref(&accepted)).await;
    Ok(height)
}

async fn receive_block(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(block): Json<Block>,
) -> Json<ApiResponse> {
    if !authorize_p2p(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized peer request".to_string(),
        });
    }
    let finality_depth = {
        let governance = state.governance.lock().await;
        governance.finality_depth
    };

    match accept_peer_block(&state, block, finality_depth).await {
        Ok(_) => {
            let mut metrics = state.metrics.lock().await;
            metrics.blocks_received += 1;
            drop(metrics);
            let _ = persist_state(&state).await;
            Json(ApiResponse {
                status: "success".to_string(),
                message: "Block accepted".to_string(),
            })
        }
        Err(message) => {
            let mut metrics = state.metrics.lock().await;
            metrics.blocks_rejected += 1;
            drop(metrics);
            Json(ApiResponse {
                status: "error".to_string(),
                message,
            })
        }
    }
}

async fn receive_blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(blocks): Json<Vec<Block>>,
) -> Json<ApiResponse> {
    if !authorize_p2p(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized peer request".to_string(),
        });
    }
    let finality_depth = {
        let governance = state.governance.lock().await;
        governance.finality_depth
    };

    let mut accepted = 0u64;
    for block in blocks {
        if accept_peer_block(&state, block, finality_depth)
            .await
            .is_ok()
        {
            accepted += 1;
        } else {
            break;
        }
    }

    if accepted > 0 {
        let mut metrics = state.metrics.lock().await;
        metrics.blocks_received += accepted;
        drop(metrics);
        let _ = persist_state(&state).await;
    }

    Json(ApiResponse {
        status: "success".to_string(),
        message: format!("Accepted {} blocks", accepted),
    })
}

#[derive(Serialize)]
pub struct SnapshotResponse {
    pub height: u64,
    pub block_hash: String,
    pub state_root: String,
    pub randomness: String,
    pub current_difficulty: usize,
    pub total_supply: u64,
    pub finalized_height: u64,
    /// The full replicated state at the tip (for backup / fast inspection).
    pub state: crate::blockchain::state::ChainState,
}

/// Export a snapshot of the current tip: the committed state plus the
/// commitments that authenticate it (block hash, state root, beacon). An
/// operator can back this up, and a light client can pin it as a
/// weak-subjectivity checkpoint. Trust-minimizing full sync remains
/// available via GET /p2p/chain (replay from genesis).
async fn get_snapshot(State(state): State<AppState>) -> Json<SnapshotResponse> {
    let chain = state.chain.lock().await;
    Json(SnapshotResponse {
        height: chain.tip_index(),
        block_hash: chain.latest_hash(),
        state_root: chain.state.state_root(),
        randomness: chain.randomness.clone(),
        current_difficulty: chain.current_difficulty,
        total_supply: chain.state.total_supply,
        finalized_height: chain.finalized_height,
        state: chain.state.clone(),
    })
}

#[derive(Serialize)]
pub struct CheckpointResponse {
    pub finalized_height: u64,
    pub block_hash: String,
    pub state_root: String,
}

/// The current finalized checkpoint: a compact, pinnable
/// (height, block_hash, state_root) triple. Publishing this out-of-band lets
/// new nodes and light clients anchor to a trusted point.
async fn get_checkpoint(State(state): State<AppState>) -> Json<CheckpointResponse> {
    let chain = state.chain.lock().await;
    let local = (chain.finalized_height.saturating_sub(chain.base_height)) as usize;
    let block = chain
        .blocks
        .get(local)
        .cloned()
        .unwrap_or_else(|| chain.blocks[0].clone());
    Json(CheckpointResponse {
        finalized_height: chain.finalized_height,
        block_hash: block.hash.clone(),
        state_root: block.state_root.clone(),
    })
}

/// Export a fast-sync bundle (anchor checkpoint + forward blocks). P2P-gated
/// because it is heavy; a fresh node imports it via HIKMALAYER_CHECKPOINT.
async fn get_checkpoint_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<crate::blockchain::chain::CheckpointBundle>, (StatusCode, String)> {
    if !authorize_p2p(&headers, &state) {
        return Err((StatusCode::UNAUTHORIZED, "Unauthorized".to_string()));
    }
    let chain = state.chain.lock().await;
    chain
        .export_bundle()
        .map(Json)
        .map_err(|err| (StatusCode::BAD_REQUEST, err))
}

async fn get_peer_scores(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Json<Vec<crate::p2p::peerbook::PeerRecord>> {
    if !authorize_p2p(&headers, &state) {
        return Json(Vec::new());
    }
    let book = state.peer_book.lock().await;
    Json(book.snapshot())
}

async fn receive_protocol_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(envelope): Json<P2PEnvelope>,
) -> Json<ApiResponse> {
    if !authorize_p2p(&headers, &state) {
        let mut metrics = state.metrics.lock().await;
        metrics.protocol_messages_rejected += 1;
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized peer request".to_string(),
        });
    }

    if let Err(message) = envelope.validate_with_identity(300, state.p2p_require_identity) {
        // A malformed/mis-signed envelope is misbehavior (when we can
        // attribute it to an identity).
        penalize_peer(&state, &envelope.node_id).await;
        let mut metrics = state.metrics.lock().await;
        metrics.protocol_messages_rejected += 1;
        return Json(ApiResponse {
            status: "error".to_string(),
            message,
        });
    }

    // Reputation gate: refuse banned or allow-list-excluded peers.
    let node_id = envelope.node_id.clone();
    {
        let book = state.peer_book.lock().await;
        if !book.is_accepted(&node_id) {
            drop(book);
            let mut metrics = state.metrics.lock().await;
            metrics.protocol_messages_rejected += 1;
            return Json(ApiResponse {
                status: "error".to_string(),
                message: "Peer is banned or not permitted".to_string(),
            });
        }
    }

    // Replay protection: each envelope may only be processed once.
    {
        let mut seen = state.seen_messages.lock().await;
        if !seen.insert(&envelope.message_id) {
            drop(seen);
            let mut metrics = state.metrics.lock().await;
            metrics.protocol_messages_rejected += 1;
            return Json(ApiResponse {
                status: "error".to_string(),
                message: "Duplicate P2P message rejected".to_string(),
            });
        }
    }

    {
        let mut metrics = state.metrics.lock().await;
        metrics.protocol_messages_received += 1;
    }

    match envelope.payload {
        P2PPayload::Ping => Json(ApiResponse {
            status: "success".to_string(),
            message: "pong".to_string(),
        }),
        P2PPayload::PeerAnnounce { address } => {
            if address.trim().is_empty() {
                let mut metrics = state.metrics.lock().await;
                metrics.protocol_messages_rejected += 1;
                return Json(ApiResponse {
                    status: "error".to_string(),
                    message: "Peer address cannot be empty".to_string(),
                });
            }

            let mut peers = state.peers.lock().await;
            if !peers.contains(&address) {
                peers.push(address.clone());
                let mut metrics = state.metrics.lock().await;
                metrics.peers_registered += 1;
            }
            drop(peers);
            let _ = persist_state(&state).await;

            Json(ApiResponse {
                status: "success".to_string(),
                message: format!("Registered peer {}", address),
            })
        }
        P2PPayload::Transaction(transaction) => {
            // Gossiped transaction: validate and queue (no re-gossip — the
            // envelope cache already stops replay storms).
            let already_queued = {
                let pending = state.pending_transactions.lock().await;
                pending.iter().any(|tx| tx.id == transaction.id)
            };
            if already_queued {
                return Json(ApiResponse {
                    status: "success".to_string(),
                    message: "Transaction already queued".to_string(),
                });
            }

            let valid = transaction.verify_for_block("__queue__").is_ok()
                && transaction.transaction_type != TransactionType::Reward;
            if !valid {
                penalize_peer(&state, &node_id).await;
                let mut metrics = state.metrics.lock().await;
                metrics.protocol_messages_rejected += 1;
                return Json(ApiResponse {
                    status: "error".to_string(),
                    message: "Invalid gossiped transaction".to_string(),
                });
            }

            {
                let chain = state.chain.lock().await;
                let mut pending = state.pending_transactions.lock().await;
                let next_height = chain.next_index();
                let mut projected = project_pending_state(&chain.state, &pending, next_height);
                // Verified a few lines above; the network check still runs
                // inside `apply_verified`, so a peer cannot gossip us a
                // transaction signed for a different chain.
                if projected.apply_verified(&transaction, next_height).is_err() {
                    drop(pending);
                    drop(chain);
                    penalize_peer(&state, &node_id).await;
                    let mut metrics = state.metrics.lock().await;
                    metrics.protocol_messages_rejected += 1;
                    return Json(ApiResponse {
                        status: "error".to_string(),
                        message: "Gossiped transaction not applicable".to_string(),
                    });
                }
                pending.push(*transaction);
            }

            reward_peer(&state, &node_id).await;
            let mut metrics = state.metrics.lock().await;
            metrics.transactions_received += 1;
            drop(metrics);
            let _ = persist_state(&state).await;

            Json(ApiResponse {
                status: "success".to_string(),
                message: "Transaction queued".to_string(),
            })
        }
        P2PPayload::Block(block) => {
            let finality_depth = {
                let governance = state.governance.lock().await;
                governance.finality_depth
            };
            match accept_peer_block(&state, *block, finality_depth).await {
                Ok(_) => {
                    reward_peer(&state, &node_id).await;
                    let mut metrics = state.metrics.lock().await;
                    metrics.blocks_received += 1;
                    drop(metrics);
                    let _ = persist_state(&state).await;
                    Json(ApiResponse {
                        status: "success".to_string(),
                        message: "Block accepted".to_string(),
                    })
                }
                Err(message) => {
                    // A tip mismatch triggers sync and is not misbehavior;
                    // only genuinely invalid blocks are penalized.
                    if !message.contains("chain tip") {
                        penalize_peer(&state, &node_id).await;
                    }
                    let mut metrics = state.metrics.lock().await;
                    metrics.blocks_rejected += 1;
                    metrics.protocol_messages_rejected += 1;
                    drop(metrics);
                    Json(ApiResponse {
                        status: "error".to_string(),
                        message,
                    })
                }
            }
        }
        P2PPayload::BlockBatch(blocks) => {
            let finality_depth = {
                let governance = state.governance.lock().await;
                governance.finality_depth
            };
            let mut accepted = 0u64;
            for block in blocks {
                if accept_peer_block(&state, block, finality_depth)
                    .await
                    .is_ok()
                {
                    accepted += 1;
                } else {
                    break;
                }
            }
            if accepted > 0 {
                let mut metrics = state.metrics.lock().await;
                metrics.blocks_received += accepted;
                drop(metrics);
                let _ = persist_state(&state).await;
            }
            Json(ApiResponse {
                status: "success".to_string(),
                message: format!("Accepted {} blocks", accepted),
            })
        }
    }
}

// ===== GOVERNANCE & SLASHING ENDPOINTS =====

async fn get_governance(State(state): State<AppState>) -> Json<GovernanceResponse> {
    let governance = state.governance.lock().await;
    Json(GovernanceResponse {
        slash_percent: governance.slash_percent,
        finality_depth: governance.finality_depth,
    })
}

async fn update_governance(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<GovernanceRequest>,
) -> Json<ApiResponse> {
    if !authorize_admin(&headers, &state) {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "Unauthorized admin request".to_string(),
        });
    }
    if payload.slash_percent == 0 || payload.slash_percent > 100 {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "slash_percent must be between 1 and 100".to_string(),
        });
    }
    if payload.finality_depth == 0 || payload.finality_depth > 10_000 {
        return Json(ApiResponse {
            status: "error".to_string(),
            message: "finality_depth must be between 1 and 10,000".to_string(),
        });
    }

    let mut governance = state.governance.lock().await;
    governance.slash_percent = payload.slash_percent;
    governance.finality_depth = payload.finality_depth;
    drop(governance);
    let _ = persist_state(&state).await;

    Json(ApiResponse {
        status: "success".to_string(),
        message: format!(
            "Updated slash_percent to {} and finality_depth to {}",
            payload.slash_percent, payload.finality_depth
        ),
    })
}

/// Permissionless equivocation reporting: anyone holding a valid proof that
/// a validator signed two different blocks at the same height can submit it.
/// The slash executes on-chain when the transaction is mined.
async fn submit_equivocation(
    State(state): State<AppState>,
    Json(proof): Json<SlashProof>,
) -> Json<ApiResponse> {
    let offender = match proof.verify() {
        Ok(offender) => offender,
        Err(message) => {
            return Json(ApiResponse {
                status: "error".to_string(),
                message: format!("Invalid equivocation proof: {}", message),
            });
        }
    };

    let mut tx = Transaction::new(None, offender.clone(), 0, TransactionType::Slash);
    tx.slash_proof = Some(proof);

    match queue_transaction(&state, tx).await {
        Ok(()) => {
            let mut metrics = state.metrics.lock().await;
            metrics.slashes_submitted += 1;
            drop(metrics);
            Json(ApiResponse {
                status: "success".to_string(),
                message: format!(
                    "Equivocation proof against {} queued; the slash executes when mined",
                    offender
                ),
            })
        }
        Err(message) => Json(ApiResponse {
            status: "error".to_string(),
            message,
        }),
    }
}

/// Admin diagnostics: evaluate whether a block in the local chain contains
/// slashable behavior and log the evidence. (Stake changes only ever happen
/// on-chain via Slash transactions.)
async fn submit_slash_evidence(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<SlashEvidenceRequest>,
) -> Json<SlashEvidenceResponse> {
    if !authorize_admin(&headers, &state) {
        return Json(SlashEvidenceResponse {
            status: "error".to_string(),
            message: "Unauthorized admin request".to_string(),
            slashed_amount: 0,
        });
    }
    let chain = state.chain.lock().await;
    let evidence = match chain.evaluate_slash_evidence(payload.block_index) {
        Ok(evidence) => evidence,
        Err(message) => {
            return Json(SlashEvidenceResponse {
                status: "error".to_string(),
                message,
                slashed_amount: 0,
            });
        }
    };
    drop(chain);

    let mut evidence_log = state.slash_evidence.lock().await;
    evidence_log.push(crate::persistence::SlashEvidence {
        block_index: payload.block_index,
        reason: evidence.reason.clone(),
        reporter: payload.reporter,
        timestamp: evidence.timestamp,
        slashed_amount: 0,
    });
    drop(evidence_log);
    let _ = persist_state(&state).await;

    Json(SlashEvidenceResponse {
        status: "success".to_string(),
        message: format!(
            "Recorded evidence against validator {}: {}. Submit an equivocation proof \
             to /slashing/equivocation to slash on-chain.",
            evidence.validator, evidence.reason
        ),
        slashed_amount: 0,
    })
}

async fn list_slash_evidence(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Json<Vec<crate::persistence::SlashEvidence>> {
    if !authorize_admin(&headers, &state) {
        return Json(Vec::new());
    }
    let evidence = state.slash_evidence.lock().await;
    Json(evidence.clone())
}

async fn get_metrics(State(state): State<AppState>) -> Json<Metrics> {
    let metrics = state.metrics.lock().await;
    Json(metrics.clone())
}

// ===== VALIDATION ENDPOINTS =====

async fn validate_blockchain(State(state): State<AppState>) -> Json<ValidationResponse> {
    let chain = state.chain.lock().await;
    let (is_valid, details) = chain.validate_report();

    Json(ValidationResponse {
        is_valid,
        message: if is_valid {
            "Blockchain is valid".to_string()
        } else {
            "Blockchain validation failed".to_string()
        },
        details: if is_valid {
            Some("All blocks properly linked with valid PoW, PoS, and state execution".to_string())
        } else {
            details
        },
    })
}

async fn validate_block(
    State(state): State<AppState>,
    Path(index): Path<usize>,
) -> Json<ValidationResponse> {
    let chain = state.chain.lock().await;

    if index >= chain.blocks.len() {
        return Json(ValidationResponse {
            is_valid: false,
            message: "Block not found".to_string(),
            details: Some(format!("Block index {} does not exist", index)),
        });
    }

    if index == 0 {
        let genesis_valid = chain.blocks[0].has_valid_pow();
        return Json(ValidationResponse {
            is_valid: genesis_valid,
            message: if genesis_valid {
                "Genesis block is valid".to_string()
            } else {
                "Genesis block is invalid".to_string()
            },
            details: Some("Genesis block PoW validation".to_string()),
        });
    }

    let (is_valid, error) = match chain.evaluate_slash_evidence(index as u64) {
        Ok(evidence) => (false, Some(evidence.reason)),
        Err(message) if message.contains("does not contain slashable") => (true, None),
        Err(message) => (false, Some(message)),
    };

    Json(ValidationResponse {
        is_valid,
        message: if is_valid {
            format!("Block {} is valid", index)
        } else {
            format!("Block {} validation failed", index)
        },
        details: if is_valid {
            Some("Block is valid".to_string())
        } else {
            error
        },
    })
}

// Tutorial compatibility endpoint
async fn validate_chain(State(state): State<AppState>) -> Json<ApiResponse> {
    let chain = state.chain.lock().await;
    let is_valid = chain.is_valid();

    Json(ApiResponse {
        status: if is_valid { "success" } else { "error" }.to_string(),
        message: if is_valid {
            "Blockchain is valid.".to_string()
        } else {
            "Blockchain is invalid!".to_string()
        },
    })
}

// ===== TRANSACTION ENDPOINTS =====

async fn get_pending_transactions(State(state): State<AppState>) -> Json<Vec<String>> {
    let pending = state.pending_transactions.lock().await;
    let transaction_strings: Vec<String> = pending.iter().map(|tx| format!("{:?}", tx)).collect();
    Json(transaction_strings)
}

async fn get_pending_transactions_structured(
    State(state): State<AppState>,
) -> Json<Vec<Transaction>> {
    let pending = state.pending_transactions.lock().await;
    Json(pending.clone())
}

#[cfg(test)]
mod tests {
    /// A transaction scoped to this test network.
    ///
    /// Every real transaction names the network it is for, and the state
    /// machine refuses one that does not match. Tests build transactions by
    /// hand, so they use this instead of `Transaction::new` directly.
    fn test_tx(
        from: Option<String>,
        to: String,
        amount: u64,
        kind: TransactionType,
    ) -> Transaction {
        Transaction::new(from, to, amount, kind)
            .for_chain(crate::blockchain::state::DEFAULT_CHAIN_ID)
    }
    use super::*;
    use crate::blockchain::chain::dev_genesis_private_key;
    use crate::blockchain::transaction::BLOCK_REWARD;
    use crate::consensus::{pos, vrf};
    use axum::http::HeaderValue;

    const ADMIN_TOKEN: &str = "test-admin-token";
    const P2P_TOKEN: &str = "test-p2p-token";

    fn treasury_key() -> LocalValidatorKey {
        LocalValidatorKey::from_private_key(&dev_genesis_private_key()).unwrap()
    }

    /// A node must be able to say what it was built from.
    ///
    /// Before this endpoint existed, "is the security fix actually running?"
    /// could not be answered even with shell access to the server: there was
    /// no version endpoint and no commit compiled into the binary, so a
    /// running process could not be matched to a commit. The audit that
    /// found that recorded the honest answer as "cannot be determined".
    #[tokio::test]
    async fn the_version_endpoint_reports_what_the_binary_was_built_from() {
        let state = test_state(false);
        let chain_id = { state.chain.lock().await.state.chain_id.clone() };
        let Json(info) = get_build_info(State(state)).await;

        assert_eq!(info.name, "hikmalayer");
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            info.chain_id, chain_id,
            "a node on the wrong network is as wrong as one on the wrong commit"
        );
        assert!(!info.built_at.is_empty());

        // The commit is either a 40-character git object id — optionally
        // marked `-dirty` when the tree had uncommitted changes — or the
        // literal `unknown`. It must never be an empty string or some other
        // shape a deployment check could misread as a match.
        let commit = &info.commit;
        let core = commit.strip_suffix("-dirty").unwrap_or(commit);
        let looks_like_a_sha = core.len() == 40
            && core
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
        assert!(
            looks_like_a_sha || commit == "unknown",
            "commit is neither a git object id nor `unknown`: {:?}",
            commit
        );

        // `commit_is_exact` is the flag a deployment check should gate on,
        // so it must be false for anything that does not pin a commit.
        assert_eq!(
            info.commit_is_exact,
            looks_like_a_sha && !commit.ends_with("-dirty"),
            "commit_is_exact disagrees with the commit string it describes"
        );
        if info.commit_is_exact {
            assert!(!commit.ends_with("-dirty"));
            assert_ne!(commit, "unknown");
        }
    }

    fn test_state(with_local_validator: bool) -> AppState {
        std::env::set_var(
            "HIKMALAYER_STATE_PATH",
            format!(
                "{}/hikmalayer-test-state-{}.json",
                std::env::temp_dir().display(),
                uuid::Uuid::new_v4()
            ),
        );
        let treasury = treasury_key();
        AppState {
            chain: Arc::new(Mutex::new(Blockchain::new(2))),
            contracts: Arc::new(Mutex::new(ContractExecutor::new())),
            pending_transactions: Arc::new(Mutex::new(Vec::new())),
            peers: Arc::new(Mutex::new(Vec::new())),
            governance: Arc::new(Mutex::new(GovernanceConfig::default())),
            slash_evidence: Arc::new(Mutex::new(Vec::new())),
            metrics: Arc::new(Mutex::new(Metrics::default())),
            seen_messages: Arc::new(Mutex::new(SeenMessageCache::new(1024))),
            peer_book: Arc::new(Mutex::new(PeerBook::new())),
            p2p_tokens: vec![P2P_TOKEN.to_string()],
            admin_tokens: vec![ADMIN_TOKEN.to_string()],
            admin_signing_key: None,
            p2p_signing_key: None,
            p2p_service: Arc::new(P2PService::new("node-test".to_string(), None).unwrap()),
            p2p_require_identity: false,
            validator_key: with_local_validator.then(|| treasury.clone()),
            treasury_key: Some(treasury),
        }
    }

    fn admin_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-admin-token", HeaderValue::from_static(ADMIN_TOKEN));
        headers
    }

    fn p2p_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-p2p-token", HeaderValue::from_static(P2P_TOKEN));
        headers
    }

    #[test]
    fn signed_self_expiring_tokens_authorize_and_expire() {
        use crate::auth::token::{generate_token, Scope};

        let mut state = test_state(false);
        let key = vec![0x42u8; 32];
        state.admin_signing_key = Some(key.clone());
        state.p2p_signing_key = Some(key.clone());

        // A live signed admin token authorizes admin (not P2P) endpoints,
        // and static tokens keep working alongside it.
        let admin_token = generate_token(&key, Scope::Admin, 3600);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-admin-token",
            HeaderValue::from_str(&admin_token).unwrap(),
        );
        assert!(authorize_admin(&headers, &state));
        assert!(authorize_admin(&admin_headers(), &state));

        let mut cross = HeaderMap::new();
        cross.insert("x-p2p-token", HeaderValue::from_str(&admin_token).unwrap());
        assert!(
            !authorize_p2p(&cross, &state),
            "admin scope must not open P2P"
        );

        // An expired token is dead — automatic rotation.
        let expired = generate_token(&key, Scope::Admin, 0);
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mut stale = HeaderMap::new();
        stale.insert("x-admin-token", HeaderValue::from_str(&expired).unwrap());
        assert!(!authorize_admin(&stale, &state));

        // A signed P2P token authorizes P2P endpoints.
        let p2p_token = generate_token(&key, Scope::P2p, 3600);
        let mut p2p = HeaderMap::new();
        p2p.insert("x-p2p-token", HeaderValue::from_str(&p2p_token).unwrap());
        assert!(authorize_p2p(&p2p, &state));
    }

    fn test_wallet(seed: u8) -> (String, String, String) {
        let private_key = hex::encode([seed; 32]);
        let public_key = pos::derive_public_key(&private_key).unwrap();
        let address = pos::derive_address(&public_key).unwrap();
        (address, public_key, private_key)
    }

    /// Mine the next block regardless of which validator is selected, using
    /// the provided keyring.
    async fn mine_next(state: &AppState, keyring: &[(String, String)]) {
        let proposal = propose_block(State(state.clone()), Query(ProposeQuery::default())).await;
        assert_eq!(proposal.0.status, "success", "{}", proposal.0.message);
        let mut block = proposal.0.block.unwrap();
        let selected = proposal.0.selected_validator.unwrap();
        let vrf_input = proposal.0.vrf_input.unwrap();
        let key = keyring
            .iter()
            .find(|(addr, _)| *addr == selected)
            .map(|(_, key)| key.clone())
            .expect("no key for selected validator");
        // The validator's offline steps: VRF proof + block signature.
        let (vrf_output, vrf_proof) = vrf::prove(&vrf_input, &key).unwrap();
        block.vrf_output = Some(vrf_output);
        block.vrf_proof = Some(vrf_proof);
        block.validator_signature = Some(pos::sign_block_hash(&block.hash, &key).unwrap());
        let response = submit_block(State(state.clone()), Json(block)).await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);
    }

    fn base_keyring() -> Vec<(String, String)> {
        let treasury = treasury_key();
        vec![(
            treasury.address().to_string(),
            treasury.ecdsa_secret().to_string(),
        )]
    }

    async fn signed_transfer_request(
        state: &AppState,
        from: &(String, String, String),
        to: &str,
        amount: u64,
    ) -> Json<ApiResponse> {
        let nonce = get_account_nonce(State(state.clone()), Path(from.0.clone()))
            .await
            .0
            .next_nonce;
        let message = Transaction::transfer_signing_message(&from.0, to, amount, nonce);
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &from.2,
        )
        .unwrap();
        transfer_tokens(
            State(state.clone()),
            Json(TokenTransferRequest {
                from: from.0.clone(),
                to: to.to_string(),
                amount,
                nonce,
                public_key: Some(from.1.clone()),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await
    }

    /// Fund an account from treasury and mine the transfer on-chain.
    async fn fund(state: &AppState, to: &str, amount: u64) {
        let t = treasury_key();
        let from = (
            t.address().to_string(),
            t.public_key().to_string(),
            t.ecdsa_secret().to_string(),
        );
        let response = signed_transfer_request(state, &from, to, amount).await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);
        mine_next(state, &base_keyring()).await;
    }

    /// Fund and stake a new validator on-chain. Returns its wallet.
    async fn register_staker(state: &AppState, seed: u8, stake: u64) -> (String, String, String) {
        let (address, public_key, private_key) = test_wallet(seed);
        fund(state, &address, stake * 2).await;

        let nonce = get_account_nonce(State(state.clone()), Path(address.clone()))
            .await
            .0
            .next_nonce;
        let vrf_public_key = vrf::derive_vrf_public_key(&private_key).unwrap();
        let message = Transaction::stake_signing_message(&address, stake, nonce, &vrf_public_key);
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &private_key,
        )
        .unwrap();
        let response = stake_tokens(
            State(state.clone()),
            Json(StakeRequest {
                address: address.clone(),
                amount: stake,
                public_key: Some(public_key.clone()),
                vrf_public_key: Some(vrf_public_key),
                nonce,
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);

        let mut keyring = base_keyring();
        keyring.push((address.clone(), private_key.clone()));
        mine_next(state, &keyring).await;
        (address, public_key, private_key)
    }

    #[tokio::test]
    async fn transfer_without_signature_is_rejected() {
        let state = test_state(false);
        let response = transfer_tokens(
            State(state),
            Json(TokenTransferRequest {
                from: "hkm063456789abcdef0123456789abcdef012345678".to_string(),
                to: "hkm02789abcdef0123456789abcdef0123456789abc".to_string(),
                amount: 10,
                nonce: 1,
                public_key: None,
                signature: None,
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");
        assert!(
            response.0.message.contains("public key") || response.0.message.contains("signature"),
            "{}",
            response.0.message
        );
    }

    #[tokio::test]
    async fn signed_transfer_executes_on_chain_and_replay_fails() {
        let state = test_state(true);
        let t = treasury_key();
        let from = (
            t.address().to_string(),
            t.public_key().to_string(),
            t.ecdsa_secret().to_string(),
        );

        let response = signed_transfer_request(
            &state,
            &from,
            "hkm010123456789abcdef0123456789abcdef012345",
            40,
        )
        .await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);

        // Balance is unchanged until the transfer is mined.
        let balance = get_token_balance(
            State(state.clone()),
            Path("hkm010123456789abcdef0123456789abcdef012345".to_string()),
        )
        .await
        .0
        .balance;
        assert_eq!(balance, 0);

        mine_next(&state, &base_keyring()).await;
        let balance = get_token_balance(
            State(state.clone()),
            Path("hkm010123456789abcdef0123456789abcdef012345".to_string()),
        )
        .await
        .0
        .balance;
        assert_eq!(balance, 40);

        // Replaying the identical signed payload (same nonce) is rejected.
        let message = Transaction::transfer_signing_message(
            &from.0,
            "hkm010123456789abcdef0123456789abcdef012345",
            40,
            1,
        );
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &from.2,
        )
        .unwrap();
        let replay = transfer_tokens(
            State(state.clone()),
            Json(TokenTransferRequest {
                from: from.0.clone(),
                to: "hkm010123456789abcdef0123456789abcdef012345".to_string(),
                amount: 40,
                nonce: 1,
                public_key: Some(from.1.clone()),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(replay.0.status, "error");
        assert!(replay.0.message.contains("nonce"), "{}", replay.0.message);
    }

    #[tokio::test]
    async fn transfer_with_wrong_sender_binding_is_rejected() {
        let state = test_state(false);
        let attacker = test_wallet(12);
        let (victim, ..) = test_wallet(13);

        let message = Transaction::transfer_signing_message(
            &victim,
            "hkm03ef0123456789abcdef0123456789abcdef0123",
            40,
            1,
        );
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &attacker.2,
        )
        .unwrap();
        let response = transfer_tokens(
            State(state),
            Json(TokenTransferRequest {
                from: victim,
                to: "hkm03ef0123456789abcdef0123456789abcdef0123".to_string(),
                amount: 40,
                nonce: 1,
                public_key: Some(attacker.1),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");
    }

    #[tokio::test]
    async fn on_chain_staking_and_withdrawal_flow() {
        let state = test_state(true);
        let stake = crate::blockchain::state::MIN_VALIDATOR_STAKE;
        let (address, _, private_key) = register_staker(&state, 15, stake).await;

        let validators = list_validators(State(state.clone())).await;
        assert_eq!(validators.0.len(), 2);

        // Unsigned withdrawal never enters the pool.
        let response = withdraw_stake(
            State(state.clone()),
            Json(StakeRequest {
                address: address.clone(),
                amount: stake,
                public_key: None,
                vrf_public_key: None,
                nonce: 99,
                signature: None,
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");

        // Signed withdrawal queues and executes when mined.
        let nonce = get_account_nonce(State(state.clone()), Path(address.clone()))
            .await
            .0
            .next_nonce;
        let message = Transaction::withdraw_signing_message(&address, stake, nonce);
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &private_key,
        )
        .unwrap();
        let response = withdraw_stake(
            State(state.clone()),
            Json(StakeRequest {
                address: address.clone(),
                amount: stake,
                public_key: None,
                vrf_public_key: None,
                nonce,
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);

        let mut keyring = base_keyring();
        keyring.push((address.clone(), private_key));
        mine_next(&state, &keyring).await;

        let validators = list_validators(State(state.clone())).await;
        assert_eq!(validators.0.len(), 1);
    }

    #[tokio::test]
    async fn mine_with_local_validator_key_end_to_end() {
        let state = test_state(true);
        let treasury = treasury_key();

        let balance_before =
            get_token_balance(State(state.clone()), Path(treasury.address().to_string()))
                .await
                .0
                .balance;

        let response = mine_block(State(state.clone())).await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);
        assert_eq!(response.0.block_index, 1);

        let chain = state.chain.lock().await;
        assert_eq!(chain.blocks.len(), 2);
        assert!(chain.is_valid());
        drop(chain);

        let balance_after =
            get_token_balance(State(state.clone()), Path(treasury.address().to_string()))
                .await
                .0
                .balance;
        // With DEFAULT_GENESIS_SUPPLY at 15B against a 30B cap, there is
        // 15B of headroom — this fixture uses the no-Protocol-Treasury
        // fallback path (test_state passes no protocol treasury), so the
        // full, untruncated reward goes to the one treasury normally.
        assert_eq!(balance_after, balance_before + BLOCK_REWARD);
    }

    #[tokio::test]
    async fn propose_and_submit_flow_produces_valid_block() {
        let state = test_state(false);
        mine_next(&state, &base_keyring()).await;

        let chain = state.chain.lock().await;
        assert_eq!(chain.blocks.len(), 2);
        assert!(chain.is_valid());
    }

    #[tokio::test]
    async fn submit_rejects_unsigned_or_forged_blocks() {
        let state = test_state(false);

        let proposal = propose_block(State(state.clone()), Query(ProposeQuery::default())).await;
        let mut block = proposal.0.block.unwrap();

        // Unsigned submission fails.
        let response = submit_block(State(state.clone()), Json(block.clone())).await;
        assert_eq!(response.0.status, "error");

        // Signature from a non-registered key fails.
        let intruder_key = hex::encode([99u8; 32]);
        block.validator_signature = Some(pos::sign_block_hash(&block.hash, &intruder_key).unwrap());
        let response = submit_block(State(state.clone()), Json(block)).await;
        assert_eq!(response.0.status, "error");

        assert_eq!(state.chain.lock().await.blocks.len(), 1);
    }

    #[tokio::test]
    async fn submit_rejects_forged_state_root() {
        let state = test_state(false);
        let treasury = treasury_key();

        let proposal = propose_block(State(state.clone()), Query(ProposeQuery::default())).await;
        let mut block = proposal.0.block.unwrap();

        // Forge the state root, re-sign honestly — consensus must catch it.
        block.state_root = "forged".to_string();
        // Recompute the PoW so only the state execution check can fail.
        let rebuilt = Block::new(
            block.index,
            block.transactions.clone(),
            block.previous_hash.clone(),
            block.difficulty,
            block.validator.clone(),
            block.validator_public_key.clone(),
            None,
            block.state_root.clone(),
        );
        let mut forged = rebuilt;
        let vrf_input = state.chain.lock().await.next_slot_input();
        let (vrf_output, vrf_proof) = vrf::prove(&vrf_input, treasury.ecdsa_secret()).unwrap();
        forged.vrf_output = Some(vrf_output);
        forged.vrf_proof = Some(vrf_proof);
        forged.validator_signature =
            Some(pos::sign_block_hash(&forged.hash, treasury.ecdsa_secret()).unwrap());

        let response = submit_block(State(state.clone()), Json(forged)).await;
        assert_eq!(response.0.status, "error");
        assert!(
            response.0.message.contains("state root"),
            "{}",
            response.0.message
        );
    }

    #[tokio::test]
    async fn faucet_requires_admin_and_treasury_key() {
        let state = test_state(true);

        let response = faucet_tokens(
            State(state.clone()),
            HeaderMap::new(),
            Json(FaucetRequest {
                to: "hkm0456789abcdef0123456789abcdef0123456789a".to_string(),
                amount: 10,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");

        let response = faucet_tokens(
            State(state.clone()),
            admin_headers(),
            Json(FaucetRequest {
                to: "hkm0456789abcdef0123456789abcdef0123456789a".to_string(),
                amount: 10,
            }),
        )
        .await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);

        mine_next(&state, &base_keyring()).await;
        let balance = get_token_balance(
            State(state.clone()),
            Path("hkm0456789abcdef0123456789abcdef0123456789a".to_string()),
        )
        .await
        .0
        .balance;
        assert_eq!(balance, 10);

        // Without a treasury key the faucet is disabled.
        let mut no_treasury = test_state(false);
        no_treasury.treasury_key = None;
        let response = faucet_tokens(
            State(no_treasury),
            admin_headers(),
            Json(FaucetRequest {
                to: "hkm0456789abcdef0123456789abcdef0123456789a".to_string(),
                amount: 10,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");
        assert!(response.0.message.contains("treasury"));
    }

    #[tokio::test]
    async fn difficulty_is_consensus_derived_not_admin_set() {
        let state = test_state(false);

        // Unauthorized: rejected outright.
        let response = set_mining_difficulty(
            State(state.clone()),
            HeaderMap::new(),
            Json(DifficultyRequest { difficulty: 3 }),
        )
        .await;
        assert_eq!(response.0.status, "error");

        // Even with the admin token, difficulty cannot be set manually.
        let response = set_mining_difficulty(
            State(state.clone()),
            admin_headers(),
            Json(DifficultyRequest { difficulty: 3 }),
        )
        .await;
        assert_eq!(response.0.status, "error");
        assert!(response.0.message.contains("consensus-derived"));
        assert_eq!(state.chain.lock().await.current_difficulty, 2);
    }

    #[tokio::test]
    async fn p2p_endpoints_reject_missing_token_and_replays() {
        let state = test_state(false);

        let block = state.chain.lock().await.blocks[0].clone();
        let response = receive_block(State(state.clone()), HeaderMap::new(), Json(block)).await;
        assert_eq!(response.0.status, "error");

        let envelope = P2PEnvelope::new("node-a".to_string(), P2PPayload::Ping);
        let response =
            receive_protocol_message(State(state.clone()), p2p_headers(), Json(envelope.clone()))
                .await;
        assert_eq!(response.0.status, "success");

        let response =
            receive_protocol_message(State(state.clone()), p2p_headers(), Json(envelope)).await;
        assert_eq!(response.0.status, "error");
        assert!(response.0.message.contains("Duplicate"));
    }

    #[tokio::test]
    async fn gossiped_transactions_are_validated_and_queued() {
        let state = test_state(false);
        let t = treasury_key();

        let nonce = 1;
        let mut tx = test_tx(
            Some(t.address().to_string()),
            "hkm010123456789abcdef0123456789abcdef012345".to_string(),
            25,
            TransactionType::Transfer,
        );
        tx.nonce = nonce;
        tx.public_key = Some(t.public_key().to_string());
        let message = Transaction::transfer_signing_message(
            t.address(),
            "hkm010123456789abcdef0123456789abcdef012345",
            25,
            nonce,
        );
        tx.chain_id = crate::blockchain::state::DEFAULT_CHAIN_ID.to_string();
        tx.signature = Some(
            pos::sign_message(
                &Transaction::scoped_signing_message(
                    crate::blockchain::state::DEFAULT_CHAIN_ID,
                    &message,
                ),
                t.ecdsa_secret(),
            )
            .unwrap(),
        );

        let envelope = P2PEnvelope::new(
            "node-b".to_string(),
            P2PPayload::Transaction(Box::new(tx.clone())),
        );
        let response =
            receive_protocol_message(State(state.clone()), p2p_headers(), Json(envelope)).await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);
        assert_eq!(state.pending_transactions.lock().await.len(), 1);

        // A forged gossiped transaction is rejected.
        let mut forged = tx.clone();
        forged.id = "forged".to_string();
        forged.amount = 9999;
        let envelope = P2PEnvelope::new(
            "node-b".to_string(),
            P2PPayload::Transaction(Box::new(forged)),
        );
        let response =
            receive_protocol_message(State(state.clone()), p2p_headers(), Json(envelope)).await;
        assert_eq!(response.0.status, "error");
    }

    #[tokio::test]
    async fn fees_endpoint_and_nonce_expose_base_fee() {
        let state = test_state(false);
        let fees = get_fees(State(state.clone())).await.0;
        assert_eq!(fees.base_fee, crate::blockchain::state::TX_FEE);
        assert_eq!(
            fees.target_txs,
            crate::blockchain::state::BASE_FEE_TARGET_TXS
        );

        let nonce = get_account_nonce(
            State(state.clone()),
            Path("hkm07abcdef0123456789abcdef0123456789abcdef".to_string()),
        )
        .await
        .0;
        assert_eq!(nonce.base_fee, crate::blockchain::state::TX_FEE);
        assert_eq!(nonce.next_nonce, 1);
    }

    #[tokio::test]
    async fn snapshot_and_checkpoint_expose_consistent_commitments() {
        let state = test_state(true);
        mine_next(&state, &base_keyring()).await;

        let snap = get_snapshot(State(state.clone())).await.0;
        let chain = state.chain.lock().await;
        assert_eq!(snap.height, 1);
        assert_eq!(snap.block_hash, chain.latest_hash());
        assert_eq!(snap.state_root, chain.state.state_root());
        drop(chain);

        let cp = get_checkpoint(State(state.clone())).await.0;
        // Genesis is the finalized checkpoint under the default depth.
        assert_eq!(cp.finalized_height, 0);
        assert!(!cp.block_hash.is_empty());
        assert!(!cp.state_root.is_empty());
    }

    #[tokio::test]
    async fn repeated_invalid_gossip_bans_the_peer() {
        let state = test_state(false);
        let attacker = hex::encode([200u8; 32]);

        // Three malformed (unsigned-body / not-applicable) gossiped txs from
        // the same signed node identity trip the ban threshold.
        for i in 0..3 {
            let mut forged = test_tx(
                Some("hkm063456789abcdef0123456789abcdef012345678".to_string()),
                "hkm05cdef0123456789abcdef0123456789abcdef01".to_string(),
                9_999_999,
                TransactionType::Transfer,
            );
            forged.id = format!("forged-{}", i);
            forged.nonce = 1;
            // no signature → verify_for_block fails → penalized
            let envelope =
                P2PEnvelope::new("x".to_string(), P2PPayload::Transaction(Box::new(forged)))
                    .signed(&SigningKeys::classical(&attacker).unwrap())
                    .unwrap();
            let node_id = envelope.node_id.clone();
            let response =
                receive_protocol_message(State(state.clone()), p2p_headers(), Json(envelope)).await;
            assert_eq!(response.0.status, "error");
            let _ = node_id;
        }

        // The attacker's node is now banned: a fresh (even well-formed) Ping
        // is refused.
        let ping = P2PEnvelope::new("x".to_string(), P2PPayload::Ping)
            .signed(&SigningKeys::classical(&attacker).unwrap())
            .unwrap();
        let response =
            receive_protocol_message(State(state.clone()), p2p_headers(), Json(ping)).await;
        assert_eq!(response.0.status, "error");
        assert!(
            response.0.message.contains("banned"),
            "{}",
            response.0.message
        );

        let metrics = state.metrics.lock().await;
        assert!(metrics.peers_banned >= 1);
    }

    #[tokio::test]
    async fn mempool_rejects_when_full() {
        let state = test_state(false);
        {
            let mut pending = state.pending_transactions.lock().await;
            for i in 0..MAX_PENDING_TXS {
                let mut filler = test_tx(
                    Some("hkmfiller".to_string()),
                    "hkm05cdef0123456789abcdef0123456789abcdef01".to_string(),
                    1,
                    TransactionType::Transfer,
                );
                filler.id = format!("filler-{}", i);
                pending.push(filler);
            }
        }
        let t = treasury_key();
        let from = (
            t.address().to_string(),
            t.public_key().to_string(),
            t.ecdsa_secret().to_string(),
        );
        let message = Transaction::transfer_signing_message(
            &from.0,
            "hkm07abcdef0123456789abcdef0123456789abcdef",
            1,
            1,
        );
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &from.2,
        )
        .unwrap();
        let response = transfer_tokens(
            State(state.clone()),
            Json(TokenTransferRequest {
                from: from.0.clone(),
                to: "hkm07abcdef0123456789abcdef0123456789abcdef".to_string(),
                amount: 1,
                nonce: 1,
                public_key: Some(from.1.clone()),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");
        assert!(
            response.0.message.contains("Mempool"),
            "{}",
            response.0.message
        );
    }

    #[tokio::test]
    async fn credential_lifecycle_on_chain() {
        let state = test_state(true);
        let issuer = test_wallet(21);

        // Unsigned issuance never enters the pool.
        let response = issue_credential(
            State(state.clone()),
            Json(CredentialWriteRequest {
                id: "cred-1".to_string(),
                subject: "hkmsubject".to_string(),
                data_hash: "abc123".to_string(),
                revoke: false,
                issuer: issuer.0.clone(),
                nonce: 1,
                public_key: None,
                signature: None,
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error");

        // Signed issuance queues and executes on-chain.
        let action = CredentialAction {
            id: "cred-1".to_string(),
            subject: "hkmsubject".to_string(),
            data_hash: "abc123".to_string(),
            revoke: false,
        };
        let message = Transaction::credential_signing_message(&action, 1);
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &issuer.2,
        )
        .unwrap();
        let response = issue_credential(
            State(state.clone()),
            Json(CredentialWriteRequest {
                id: "cred-1".to_string(),
                subject: "hkmsubject".to_string(),
                data_hash: "abc123".to_string(),
                revoke: false,
                issuer: issuer.0.clone(),
                nonce: 1,
                public_key: Some(issuer.1.clone()),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);
        mine_next(&state, &base_keyring()).await;

        // Readable, with a portable proof bound to the state root.
        let lookup = get_credential(State(state.clone()), Path("cred-1".to_string())).await;
        assert_eq!(lookup.0.status, "success");
        assert!(!lookup.0.credential.as_ref().unwrap().revoked);

        let proof = get_credential_proof(State(state.clone()), Path("cred-1".to_string())).await;
        assert_eq!(proof.0.status, "success");
        let chain = state.chain.lock().await;
        assert_eq!(proof.0.state_root, chain.state.state_root());
        assert_eq!(proof.0.block_hash, chain.latest_hash());
        drop(chain);

        // Only the issuer can revoke: a stranger's signed revoke is queued
        // but rejected by the state machine (never applies).
        let stranger = test_wallet(22);
        let revoke_action = CredentialAction {
            id: "cred-1".to_string(),
            subject: String::new(),
            data_hash: String::new(),
            revoke: true,
        };
        let message = Transaction::credential_signing_message(&revoke_action, 1);
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &stranger.2,
        )
        .unwrap();
        let response = revoke_credential(
            State(state.clone()),
            Json(CredentialWriteRequest {
                id: "cred-1".to_string(),
                subject: String::new(),
                data_hash: String::new(),
                revoke: true,
                issuer: stranger.0.clone(),
                nonce: 1,
                public_key: Some(stranger.1.clone()),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "error", "{}", response.0.message);

        // The real issuer revokes (nonce 2).
        let message = Transaction::credential_signing_message(&revoke_action, 2);
        let signature = pos::sign_message(
            &Transaction::scoped_signing_message(
                crate::blockchain::state::DEFAULT_CHAIN_ID,
                &message,
            ),
            &issuer.2,
        )
        .unwrap();
        let response = revoke_credential(
            State(state.clone()),
            Json(CredentialWriteRequest {
                id: "cred-1".to_string(),
                subject: String::new(),
                data_hash: String::new(),
                revoke: true,
                issuer: issuer.0.clone(),
                nonce: 2,
                public_key: Some(issuer.1.clone()),
                signature: Some(signature),
                pq_public_key: None,
                pq_signature: None,
            }),
        )
        .await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);
        mine_next(&state, &base_keyring()).await;

        let lookup = get_credential(State(state.clone()), Path("cred-1".to_string())).await;
        assert!(lookup.0.credential.as_ref().unwrap().revoked);
        assert!(lookup.0.message.contains("REVOKED"));
    }

    #[tokio::test]
    async fn equivocation_endpoint_slashes_on_chain() {
        let state = test_state(true);
        let treasury = treasury_key();

        // Produce two conflicting signed blocks at the next height.
        let (block_a, block_b) = {
            let chain = state.chain.lock().await;
            let next_height = chain.blocks.len() as u64;
            let reward = Transaction::new_reward(treasury.address(), next_height);
            let mut post = chain.state.clone();
            post.apply_transaction(&reward, next_height).unwrap();
            post.end_block(next_height, treasury.address());
            let root = post.state_root();
            let make = |memo: &str| {
                let mut block = chain.create_block(
                    vec![serde_json::to_string(&reward).unwrap(), memo.to_string()],
                    Some(treasury.address().to_string()),
                    Some(treasury.public_key().to_string()),
                    root.clone(),
                );
                block.validator_signature =
                    Some(pos::sign_block_hash(&block.hash, treasury.ecdsa_secret()).unwrap());
                block
            };
            (make("fork-a"), make("fork-b"))
        };

        let response =
            submit_equivocation(State(state.clone()), Json(SlashProof { block_a, block_b })).await;
        assert_eq!(response.0.status, "success", "{}", response.0.message);

        let stake_before = {
            let chain = state.chain.lock().await;
            chain.state.stakers.get(treasury.address()).unwrap().stake
        };
        mine_next(&state, &base_keyring()).await;
        let chain = state.chain.lock().await;
        let stake_after = chain.state.stakers.get(treasury.address()).unwrap().stake;
        assert_eq!(stake_after, stake_before - stake_before / 10);
        assert!(chain.state.burned > 0);
        assert!(chain.is_valid());
    }
}

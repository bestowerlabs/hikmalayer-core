use std::time::Duration;

use reqwest::Client;

use crate::{
    blockchain::{block::Block, chain::Blockchain, chain::ChainHead},
    consensus::hybrid::{AccountScheme, SigningKeys},
    p2p::protocol::{P2PEnvelope, P2PPayload},
};

#[derive(Clone)]
pub struct P2PService {
    pub node_id: String,
    pub p2p_token: Option<String>,
    /// This node's identity key. When present, every outgoing envelope is
    /// signed and `node_id` is the address derived from it.
    /// Resolved identity keys. Holding `SigningKeys` rather than a secret
    /// means a hybrid node's master seed is never reachable from here.
    node_keys: Option<SigningKeys>,
    client: Client,
    max_retries: usize,
}

/// The identity this node signs P2P envelopes with.
///
/// A dedicated `NODE_PRIVATE_KEY` when one is set, otherwise the validator's
/// own identity.
///
/// Falling back to the validator's **resolved keys** rather than to the
/// secret it was configured with is the point. For a hybrid validator those
/// differ: the configured value is a master seed, and a node's identity
/// public key rides on every envelope it sends, so it is published
/// continuously. Signing envelopes with the seed would hand it to Shor's
/// algorithm and the validator's ML-DSA key with it — the account-layer fix
/// undone through the network layer.
///
/// Returning `SigningKeys` makes that mistake unavailable: the seed cannot
/// be reached from here, and a hybrid validator's envelopes carry ML-DSA
/// signatures under its `hkq…` address, so the identity is quantum-ready too.
pub fn node_identity_keys(
    explicit_secret: Option<&str>,
    explicit_scheme: AccountScheme,
    validator: Option<&SigningKeys>,
) -> Result<Option<SigningKeys>, String> {
    match explicit_secret.map(str::trim).filter(|key| !key.is_empty()) {
        Some(secret) => SigningKeys::for_scheme(explicit_scheme, secret).map(Some),
        None => Ok(validator.cloned()),
    }
}

impl P2PService {
    pub fn new(node_id: String, p2p_token: Option<String>) -> Result<Self, String> {
        Self::with_identity(node_id, p2p_token, None)
    }

    pub fn with_identity(
        node_id: String,
        p2p_token: Option<String>,
        node_keys: Option<SigningKeys>,
    ) -> Result<Self, String> {
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("Failed to build P2P client: {}", e))?;

        // A configured identity names the node: its address IS the node_id,
        // so peers cannot be told one thing and shown another.
        let node_id = match &node_keys {
            Some(keys) => keys.address.clone(),
            None => node_id,
        };

        Ok(Self {
            node_id,
            p2p_token,
            node_keys,
            client,
            max_retries: 2,
        })
    }

    /// Sign an envelope with the node identity when one is configured.
    fn finalize(&self, envelope: P2PEnvelope) -> P2PEnvelope {
        match &self.node_keys {
            Some(keys) => envelope
                .signed(keys)
                .unwrap_or_else(|_| P2PEnvelope::new(self.node_id.clone(), P2PPayload::Ping)),
            None => envelope,
        }
    }

    pub fn block_envelope(&self, block: Block) -> P2PEnvelope {
        self.finalize(P2PEnvelope::new(
            self.node_id.clone(),
            P2PPayload::Block(Box::new(block)),
        ))
    }

    pub async fn broadcast_block(&self, peers: Vec<String>, block: Block) -> (u64, u64) {
        self.broadcast_envelope(peers, self.block_envelope(block))
            .await
    }

    /// Gossip a pending transaction so any selected validator can mine it.
    pub async fn broadcast_transaction(
        &self,
        peers: Vec<String>,
        transaction: crate::blockchain::transaction::Transaction,
    ) -> (u64, u64) {
        let envelope = self.finalize(P2PEnvelope::new(
            self.node_id.clone(),
            P2PPayload::Transaction(Box::new(transaction)),
        ));
        self.broadcast_envelope(peers, envelope).await
    }

    async fn broadcast_envelope(&self, peers: Vec<String>, envelope: P2PEnvelope) -> (u64, u64) {
        let mut sent = 0u64;
        let mut failed = 0u64;

        for peer in peers {
            let ok = self.send_with_retry(&peer, &envelope).await;
            if ok {
                sent += 1;
            } else {
                failed += 1;
            }
        }

        (sent, failed)
    }

    async fn send_with_retry(&self, peer: &str, envelope: &P2PEnvelope) -> bool {
        for attempt in 0..=self.max_retries {
            if self.send_once(peer, envelope).await {
                return true;
            }

            if attempt < self.max_retries {
                tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
            }
        }

        false
    }

    /// Tell a peer we exist, so its gossip reaches us.
    ///
    /// Without this a fresh node is invisible: it knows its bootnode from
    /// configuration, but the bootnode has never heard of it, so no block is
    /// ever pushed its way. Announcing is what makes the link bidirectional.
    pub async fn announce_self(&self, peer: &str, our_address: &str) -> bool {
        let envelope = self.finalize(P2PEnvelope::new(
            self.node_id.clone(),
            P2PPayload::PeerAnnounce {
                address: our_address.to_string(),
            },
        ));
        self.send_once(peer, &envelope).await
    }

    /// Ask a peer which peers it knows, so the network can grow past the
    /// bootnodes a node happened to be configured with.
    pub async fn fetch_peers(&self, peer: &str) -> Option<Vec<String>> {
        let url = format!("{}/p2p/peers", peer.trim_end_matches('/'));
        let response = self.authorized(self.client.get(url)).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Vec<String>>().await.ok()
    }

    /// Where a peer's chain stands, without downloading it.
    pub async fn fetch_head(&self, peer: &str) -> Option<ChainHead> {
        let url = format!("{}/p2p/head", peer.trim_end_matches('/'));
        let response = self.authorized(self.client.get(url)).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<ChainHead>().await.ok()
    }

    /// Fetch a bounded run of blocks starting at an absolute height.
    ///
    /// The peer caps the count regardless of what we ask for, so a long
    /// history arrives as a sequence of bounded responses rather than one
    /// enormous one.
    pub async fn fetch_blocks_from(
        &self,
        peer: &str,
        from_height: u64,
        limit: usize,
    ) -> Option<Vec<Block>> {
        let url = format!(
            "{}/p2p/blocks/{}?limit={}",
            peer.trim_end_matches('/'),
            from_height,
            limit
        );
        // Block ranges are much larger than a head poll, so they get their
        // own, longer timeout rather than the default used for small calls.
        let response = self
            .authorized(self.client.get(url))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Vec<Block>>().await.ok()
    }

    /// Attach the P2P bearer token, when this node has one.
    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.p2p_token {
            Some(token) => request.header("x-p2p-token", token),
            None => request,
        }
    }

    /// Fetch a peer's full chain for fork-choice evaluation.
    pub async fn fetch_chain(&self, peer: &str) -> Option<Blockchain> {
        let url = format!("{}/p2p/chain", peer.trim_end_matches('/'));
        let mut request = self.client.get(url);

        if let Some(token) = &self.p2p_token {
            request = request.header("x-p2p-token", token);
        }

        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Blockchain>().await.ok()
    }

    async fn send_once(&self, peer: &str, envelope: &P2PEnvelope) -> bool {
        let url = format!("{}/p2p/protocol", peer.trim_end_matches('/'));
        let mut request = self.client.post(url).json(envelope);

        if let Some(token) = &self.p2p_token {
            request = request.header("x-p2p-token", token);
        }

        match request.send().await {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "80f91adc283392febbfc86b7327c055b8559373459040e07e78640e3ac592517";

    /// A hybrid validator's node identity must never be its master seed, and
    /// must itself be quantum-ready.
    ///
    /// The identity public key rides on every signed envelope, so it is
    /// published continuously. If it were the seed, Shor against it would
    /// hand over the ML-DSA key and the validator's blocks could be forged.
    /// If it were merely the derived secp256k1 key, the envelopes themselves
    /// would still be forgeable — the last classical signature in the system.
    #[test]
    fn a_hybrid_validators_node_identity_is_hybrid_and_not_its_seed() {
        let validator = SigningKeys::hybrid(SEED).unwrap();
        let keys = node_identity_keys(None, AccountScheme::Classical, Some(&validator))
            .unwrap()
            .expect("a validator should supply a node identity");

        assert_eq!(keys.scheme, AccountScheme::Hybrid);
        assert_eq!(keys.address, validator.address);
        assert!(keys.address.starts_with("hkq"));
        assert_ne!(
            keys.ecdsa_secret(),
            SEED,
            "the node identity key is the master seed"
        );
        assert!(
            keys.pq_public_key.is_some(),
            "node identity has no ML-DSA key"
        );

        // Its envelopes verify, and they carry both schemes.
        let envelope = P2PEnvelope::new("ignored".to_string(), P2PPayload::Ping)
            .signed(&keys)
            .unwrap();
        assert_eq!(envelope.node_id, validator.address);
        assert!(envelope.node_pq_public_key.is_some());
        assert!(envelope.pq_signature.is_some());
        envelope
            .verify_identity()
            .expect("hybrid envelope must verify");
    }

    /// A classical validator is unchanged.
    #[test]
    fn a_classical_validators_node_identity_is_classical() {
        let validator = SigningKeys::classical(SEED).unwrap();
        let keys = node_identity_keys(None, AccountScheme::Classical, Some(&validator))
            .unwrap()
            .unwrap();
        assert_eq!(keys.scheme, AccountScheme::Classical);
        assert_eq!(keys.ecdsa_secret(), SEED);

        let envelope = P2PEnvelope::new("ignored".to_string(), P2PPayload::Ping)
            .signed(&keys)
            .unwrap();
        assert!(envelope.node_pq_public_key.is_none());
        assert!(envelope.pq_signature.is_none());
        envelope.verify_identity().unwrap();
    }

    /// An explicit NODE_PRIVATE_KEY wins, honours its own scheme, and blank
    /// is treated as unset.
    #[test]
    fn an_explicit_node_key_takes_precedence() {
        let validator = SigningKeys::classical(SEED).unwrap();
        let explicit = "11".repeat(32);

        let hybrid_node =
            node_identity_keys(Some(&explicit), AccountScheme::Hybrid, Some(&validator))
                .unwrap()
                .unwrap();
        assert_eq!(hybrid_node.scheme, AccountScheme::Hybrid);
        assert_ne!(hybrid_node.address, validator.address);

        assert_eq!(
            node_identity_keys(Some("   "), AccountScheme::Classical, Some(&validator))
                .unwrap()
                .map(|keys| keys.address),
            Some(validator.address.clone())
        );
        assert!(node_identity_keys(None, AccountScheme::Classical, None)
            .unwrap()
            .is_none());
        assert!(node_identity_keys(Some("not-a-key"), AccountScheme::Classical, None).is_err());
    }
}

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};

use crate::blockchain::{block::Block, transaction::Transaction};
use crate::consensus::hybrid::{self, SigningKeys};
use crate::consensus::pos;

/// Bounded set of recently seen message IDs used to reject replayed P2P
/// envelopes. Oldest entries are evicted first.
#[derive(Debug, Default)]
pub struct SeenMessageCache {
    seen: HashSet<String>,
    order: VecDeque<String>,
    capacity: usize,
}

impl SeenMessageCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// Record a message ID. Returns false when the ID was already seen
    /// (i.e. the message is a replay).
    pub fn insert(&mut self, message_id: &str) -> bool {
        if self.seen.contains(message_id) {
            return false;
        }
        if self.order.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        self.seen.insert(message_id.to_string());
        self.order.push_back(message_id.to_string());
        true
    }
}

pub const P2P_PROTOCOL_VERSION: &str = "hikmalayer-p2p/1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P2PEnvelope {
    pub protocol_version: String,
    pub node_id: String,
    pub message_id: String,
    pub timestamp: DateTime<Utc>,
    pub payload: P2PPayload,
    /// Sender's node public key (hex secp256k1). `node_id` must be the
    /// address derived from it — this binds the envelope to a node identity.
    #[serde(default)]
    pub node_public_key: Option<String>,
    /// Signature over the canonical envelope digest by the node key.
    #[serde(default)]
    pub signature: Option<String>,
    /// Sender's ML-DSA-65 node key, for a quantum-ready (`hkq…`) node.
    ///
    /// A node's identity public key rides on every envelope it sends, so it
    /// is published continuously — which made it the last Shor-exposed key
    /// in the system once accounts and block signing went hybrid.
    #[serde(default)]
    pub node_pq_public_key: Option<String>,
    /// ML-DSA-65 signature over the same digest as `signature`.
    #[serde(default)]
    pub pq_signature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum P2PPayload {
    Ping,
    PeerAnnounce {
        address: String,
    },
    /// `Block` and `Transaction` are boxed so the enum is pointer-sized
    /// rather than as large as its biggest payload — otherwise every
    /// envelope, including a bare `Ping`, carries that cost. Boxing is
    /// invisible to serde, so the wire format is unchanged.
    Block(Box<Block>),
    BlockBatch(Vec<Block>),
    Transaction(Box<Transaction>),
}

impl P2PEnvelope {
    pub fn new(node_id: String, payload: P2PPayload) -> Self {
        Self {
            protocol_version: P2P_PROTOCOL_VERSION.to_string(),
            node_id,
            message_id: uuid::Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            payload,
            node_public_key: None,
            signature: None,
            node_pq_public_key: None,
            pq_signature: None,
        }
    }

    /// Canonical digest bound by the node signature: every header field plus
    /// the serialized payload. A change to any of them invalidates the
    /// signature.
    pub fn signing_digest(&self) -> String {
        let payload = serde_json::to_string(&self.payload).unwrap_or_default();
        let material = format!(
            "{}|{}|{}|{}|{}",
            self.protocol_version,
            self.node_id,
            self.message_id,
            self.timestamp.to_rfc3339(),
            payload
        );
        format!("{:x}", Sha256::digest(material.as_bytes()))
    }

    /// Sign the envelope with this node's identity, setting `node_id` to the
    /// signer's address and stamping its key(s) and signature(s).
    ///
    /// Takes resolved [`SigningKeys`] rather than a secret, so a hybrid
    /// node's master seed is structurally unreachable here: the only way to
    /// sign is through keys that have already been derived from it. A hybrid
    /// identity stamps both schemes and a classical one stamps neither extra
    /// field, exactly as transactions do.
    pub fn signed(mut self, keys: &SigningKeys) -> Result<Self, String> {
        // `node_id` is part of the signed digest, so it must be set BEFORE
        // the digest is computed — otherwise the signature covers a
        // different envelope than the one verification reconstructs.
        self.node_id = keys.address.clone();
        let (signature, pq_signature) = keys.sign_message(&self.signing_digest())?;
        self.node_public_key = Some(keys.public_key.clone());
        self.signature = Some(signature);
        self.node_pq_public_key = keys.pq_public_key.clone();
        self.pq_signature = pq_signature;
        Ok(self)
    }

    /// Verify the node handshake: the public key must derive to `node_id`
    /// and the signature must cover the canonical digest.
    pub fn verify_identity(&self) -> Result<(), String> {
        let public_key = self
            .node_public_key
            .as_ref()
            .ok_or_else(|| "Envelope missing node public key".to_string())?;
        let signature = self
            .signature
            .as_ref()
            .ok_or_else(|| "Envelope missing node signature".to_string())?;

        // The ADDRESS decides which scheme authorizes the envelope, never
        // what the envelope happens to carry — the same rule transactions
        // and blocks follow, for the same reason: otherwise a forger with a
        // broken secp256k1 could downgrade a quantum-ready node by simply
        // omitting the post-quantum half.
        match hybrid::scheme_of(&self.node_id) {
            Some(hybrid::AccountScheme::Hybrid) => {
                let pq_public_key = self
                    .node_pq_public_key
                    .as_ref()
                    .ok_or_else(|| "Quantum-ready node missing its ML-DSA key".to_string())?;
                let pq_signature = self
                    .pq_signature
                    .as_ref()
                    .ok_or_else(|| "Quantum-ready node missing its ML-DSA signature".to_string())?;
                hybrid::verify_hybrid(
                    &self.node_id,
                    &self.signing_digest(),
                    public_key,
                    pq_public_key,
                    signature,
                    pq_signature,
                )
                .map_err(|err| format!("Envelope identity verification failed: {}", err))
            }
            Some(hybrid::AccountScheme::Classical) => {
                // A classical node must not carry post-quantum fields, so one
                // authorized envelope has exactly one valid encoding.
                if self.node_pq_public_key.is_some() || self.pq_signature.is_some() {
                    return Err(
                        "Classical node must not carry post-quantum envelope fields".to_string()
                    );
                }
                if pos::derive_address(public_key)? != self.node_id {
                    return Err("Envelope node_id does not match node public key".to_string());
                }
                if !pos::verify_message(&self.signing_digest(), public_key, signature) {
                    return Err("Envelope signature verification failed".to_string());
                }
                Ok(())
            }
            None => Err(format!(
                "Envelope node_id '{}' is not an address",
                self.node_id
            )),
        }
    }

    /// Structural + freshness validation. When `require_identity` is set, the
    /// envelope must also carry a valid node handshake signature.
    pub fn validate(&self, max_clock_skew_seconds: i64) -> Result<(), String> {
        self.validate_with_identity(max_clock_skew_seconds, false)
    }

    pub fn validate_with_identity(
        &self,
        max_clock_skew_seconds: i64,
        require_identity: bool,
    ) -> Result<(), String> {
        if self.protocol_version != P2P_PROTOCOL_VERSION {
            return Err("Unsupported P2P protocol version".to_string());
        }

        if self.node_id.trim().is_empty() {
            return Err("Missing node_id in P2P envelope".to_string());
        }

        if self.message_id.trim().is_empty() {
            return Err("Missing message_id in P2P envelope".to_string());
        }

        let now = Utc::now();
        let skew = (now - self.timestamp).num_seconds().abs();
        if skew > max_clock_skew_seconds {
            return Err(format!(
                "P2P envelope timestamp exceeds allowed skew ({}s)",
                max_clock_skew_seconds
            ));
        }

        if require_identity || self.signature.is_some() {
            self.verify_identity()?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_cache_rejects_replays_and_evicts() {
        let mut cache = SeenMessageCache::new(2);
        assert!(cache.insert("a"));
        assert!(!cache.insert("a"));
        assert!(cache.insert("b"));
        assert!(cache.insert("c")); // evicts "a"
        assert!(cache.insert("a"));
        assert!(!cache.insert("c"));
    }

    #[test]
    fn validates_fresh_envelope() {
        let env = P2PEnvelope::new("node-a".to_string(), P2PPayload::Ping);
        assert!(env.validate(60).is_ok());
    }

    #[test]
    fn rejects_bad_version() {
        let mut env = P2PEnvelope::new("node-a".to_string(), P2PPayload::Ping);
        env.protocol_version = "bad/0".to_string();
        assert!(env.validate(60).is_err());
    }

    #[test]
    fn signed_envelope_roundtrips_and_binds_identity() {
        let private_key = hex::encode([4u8; 32]);
        let env = P2PEnvelope::new("placeholder".to_string(), P2PPayload::Ping)
            .signed(&SigningKeys::classical(&private_key).unwrap())
            .unwrap();
        // node_id was set to the derived address; identity verifies.
        assert!(env.verify_identity().is_ok());
        assert!(env.validate_with_identity(60, true).is_ok());

        // Tampering with the payload breaks the signature.
        let mut tampered = env.clone();
        tampered.payload = P2PPayload::PeerAnnounce {
            address: "evil".to_string(),
        };
        assert!(tampered.verify_identity().is_err());

        // Spoofing node_id (claiming another identity) is rejected.
        let mut spoofed = env.clone();
        spoofed.node_id = "hkmsomeoneelse".to_string();
        assert!(spoofed.verify_identity().is_err());
    }

    /// A quantum-ready node's envelope must not be downgradeable.
    ///
    /// This is the whole point of dispatching on the *address* rather than on
    /// the fields present. An attacker holding a broken secp256k1 can produce
    /// the classical half of any envelope; if stripping the two post-quantum
    /// fields made it verify as a classical envelope, the hybrid node
    /// identity would be decoration.
    #[test]
    fn a_hybrid_envelope_cannot_be_downgraded_or_have_its_pq_key_swapped() {
        let keys = SigningKeys::hybrid(&hex::encode([5u8; 32])).unwrap();
        let env = P2PEnvelope::new("placeholder".to_string(), P2PPayload::Ping)
            .signed(&keys)
            .unwrap();
        assert!(env.node_id.starts_with("hkq"));
        env.verify_identity()
            .expect("the honest envelope must verify");

        // Strip the post-quantum signature: the ECDSA half is still valid.
        let mut stripped = env.clone();
        stripped.pq_signature = None;
        assert!(stripped.verify_identity().is_err());

        // Strip the key as well, so it looks like a plain classical envelope.
        let mut both = stripped.clone();
        both.node_pq_public_key = None;
        assert!(both.verify_identity().is_err());

        // Substitute an ML-DSA key the attacker holds: the pair no longer
        // names this node_id.
        let attacker = SigningKeys::hybrid(&hex::encode([6u8; 32])).unwrap();
        let mut swapped = env.clone();
        swapped.node_pq_public_key = attacker.pq_public_key.clone();
        assert!(swapped.verify_identity().is_err());

        // And a classical node may not bolt post-quantum fields on, so one
        // authorized envelope has exactly one valid encoding.
        let classical = SigningKeys::classical(&hex::encode([5u8; 32])).unwrap();
        let mut dressed = P2PEnvelope::new("placeholder".to_string(), P2PPayload::Ping)
            .signed(&classical)
            .unwrap();
        dressed
            .verify_identity()
            .expect("honest classical envelope");
        dressed.pq_signature = env.pq_signature.clone();
        assert!(dressed.verify_identity().is_err());
    }

    #[test]
    fn require_identity_rejects_unsigned() {
        let env = P2PEnvelope::new("node-a".to_string(), P2PPayload::Ping);
        assert!(env.validate_with_identity(60, true).is_err());
    }
}

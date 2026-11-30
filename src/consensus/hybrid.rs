//! Hybrid classical + post-quantum account identity.
//!
//! # The property this buys
//!
//! A hybrid account is authorized by **two** signatures over the same
//! message: secp256k1 ECDSA and ML-DSA-65. Both must verify. So an attacker
//! must break *both* schemes to forge one transaction — the account stays
//! safe as long as *either* holds.
//!
//! That is the whole point of hybrid, and it is why it is the right thing to
//! deploy now rather than waiting. Nobody can honestly say when a
//! cryptographically relevant quantum computer arrives; equally, ML-DSA is
//! young enough that a classical break would not be shocking. Requiring both
//! means neither surprise is fatal.
//!
//! # Two signatures only help if the two keys are independent
//!
//! "Break both schemes" is a claim about the *keys*, not just the signature
//! checks. If the ML-DSA key can be computed from the secp256k1 key, then
//! breaking secp256k1 yields both, both signatures verify, and the second
//! scheme has added nothing against the one adversary it was added for.
//!
//! So a hybrid account's backup is a **master seed** that is not any
//! scheme's private key, and every key is a separate HKDF label over it:
//!
//! ```text
//! master seed ─┬── HKDF "…/secp256k1"   ──> ECDSA key    (published, Shor-breakable)
//!              ├── HKDF "…/ml-dsa-65"   ──> ML-DSA seed ξ
//!              └── HKDF "…/sr25519-vrf" ──> VRF key      (validators)
//! ```
//!
//! Recovering the ECDSA key reveals nothing about the master seed, so it
//! reveals nothing about ξ. [`crate::consensus::kdf`] documents the earlier
//! derivation that got this wrong and why it was a complete break of the
//! scheme's stated guarantee.
//!
//! A classical `hkm…` account still uses its secret directly as the ECDSA
//! key. Nothing is lost by that: it never claimed post-quantum protection,
//! so there is no second key to keep independent.
//!
//! # Two account types, one chain
//!
//! ```text
//! hkm…  classical  secret = ECDSA key
//!                  address = SHA256(secp_pub)[..20]
//!                  authorized by an ECDSA signature
//!
//! hkq…  hybrid     secret = master seed; both keys derived from it
//!                  address = SHA256(domain ‖ secp_pub ‖ mldsa_pub)[..20]
//!                  authorized by ECDSA *and* ML-DSA
//! ```
//!
//! The address **commits to both public keys**. This is not cosmetic: if the
//! address were derived from the classical key alone, an attacker who broke
//! secp256k1 could present their own ML-DSA key alongside the victim's
//! classical key, and the "hybrid" account would fall to a single break. By
//! hashing both, substituting either key produces a different address, which
//! is a different account.
//!
//! Existing `hkm…` accounts keep working exactly as before. Hybrid is opt-in
//! per account, and a network can require it for new activity via
//! `ChainState::require_hybrid_signatures` once its users have migrated.
//!
//! # Cost
//!
//! A hybrid transaction carries ~5.3 KB of key and signature material against
//! ~130 bytes classical. That is the price, it is unavoidable with today's
//! post-quantum signatures, and it is why hybrid is opt-in rather than forced
//! on every account from day one.

use sha2::{Digest, Sha256};

use crate::consensus::{kdf, pos, pq, vrf};

/// Address prefix for hybrid (quantum-ready) accounts.
pub const HYBRID_ADDRESS_PREFIX: &str = "hkq";

/// Domain separator for hybrid address derivation. Keeps a hybrid address
/// from ever colliding with a classical one derived from the same key.
const HYBRID_ADDRESS_DOMAIN: &[u8] = b"hikmalayer-hybrid-address-v1";

/// How an account authorizes itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountScheme {
    /// secp256k1 ECDSA only. Safe today; not safe against a quantum
    /// adversary that can run Shor's algorithm.
    Classical,
    /// secp256k1 ECDSA **and** ML-DSA-65. Both signatures required.
    Hybrid,
}

/// Which scheme an address commits to, decided by its prefix.
///
/// The address itself carries the answer, so the chain never has to guess
/// what a sender intended, and a hybrid account can never be spent by
/// presenting a classical signature and hoping.
pub fn scheme_of(address: &str) -> Option<AccountScheme> {
    if address.len() != 43 {
        return None;
    }
    let is_hex_lower = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    if let Some(rest) = address.strip_prefix(HYBRID_ADDRESS_PREFIX) {
        return is_hex_lower(rest).then_some(AccountScheme::Hybrid);
    }
    if let Some(rest) = address.strip_prefix(pos::ADDRESS_PREFIX) {
        return is_hex_lower(rest).then_some(AccountScheme::Classical);
    }
    None
}

/// Is this a hybrid (quantum-ready) address?
pub fn is_hybrid_address(address: &str) -> bool {
    scheme_of(address) == Some(AccountScheme::Hybrid)
}

/// Derive a hybrid address from both public keys.
///
/// Both keys are bound into the address, so neither can be swapped without
/// changing which account is being named.
pub fn derive_hybrid_address(
    classical_public_key_hex: &str,
    pq_public_key_hex: &str,
) -> Result<String, String> {
    // The ONE canonical spelling, for the same reason the classical path
    // insists on it: a compressed (or upper-case) encoding of the same key
    // would hash to the same hybrid address, giving one authorization two
    // valid on-wire forms and two transaction ids. This also rejects a
    // malformed point, which must never reach the hash and become an address
    // nobody can ever sign for.
    let parsed = pos::canonical_public_key(classical_public_key_hex.trim())
        .map_err(|err| format!("classical public key is not canonical: {}", err))?;
    let uncompressed = parsed.serialize_uncompressed();

    let pq_bytes = pq::canonical_pq_public_key(pq_public_key_hex.trim())?;

    let mut hasher = Sha256::new();
    hasher.update(HYBRID_ADDRESS_DOMAIN);
    hasher.update(uncompressed);
    hasher.update(&pq_bytes);
    let hash = hasher.finalize();
    Ok(format!(
        "{}{}",
        HYBRID_ADDRESS_PREFIX,
        hex::encode(&hash[..20])
    ))
}

/// Everything a hybrid account is, derived from the single 32-byte master
/// seed a user backs up. One thing to keep, two independent keys.
#[derive(Debug, Clone)]
pub struct HybridIdentity {
    pub address: String,
    pub public_key: String,
    pub pq_public_key: String,
}

/// Derive a hybrid identity from a master seed.
///
/// Note what this is *not*: `public_key` is not `pos::derive_public_key` of
/// the seed. The seed is not an ECDSA key — that is the point — so the
/// classical key is derived first.
pub fn derive_identity(master_seed_hex: &str) -> Result<HybridIdentity, String> {
    let seed = kdf::MasterSeed::from_hex(master_seed_hex)?;
    let public_key = pos::derive_public_key(&seed.secp256k1_secret_hex()?)?;
    let pq_public_key = pq::derive_pq_public_key_from_seed(&seed.ml_dsa_seed())?;
    let address = derive_hybrid_address(&public_key, &pq_public_key)?;
    Ok(HybridIdentity {
        address,
        public_key,
        pq_public_key,
    })
}

/// The secp256k1 private key of a hybrid account, as hex.
///
/// Exposed because the node has to sign with it, and because a test that
/// models a quantum adversary needs exactly this value and nothing more:
/// it is what Shor's algorithm recovers from a published public key. It must
/// not be a route back to the master seed or to ξ.
pub fn ecdsa_secret_hex(master_seed_hex: &str) -> Result<String, String> {
    kdf::MasterSeed::from_hex(master_seed_hex)?.secp256k1_secret_hex()
}

/// The sr25519 VRF secret of a hybrid account, as hex.
pub fn vrf_secret_hex(master_seed_hex: &str) -> Result<String, String> {
    Ok(kdf::MasterSeed::from_hex(master_seed_hex)?.vrf_secret_hex())
}

/// The VRF public key a hybrid validator registers on chain.
pub fn derive_vrf_public_key(master_seed_hex: &str) -> Result<String, String> {
    vrf::derive_vrf_public_key(&vrf_secret_hex(master_seed_hex)?)
}

/// Both signatures over one message.
#[derive(Debug, Clone)]
pub struct HybridSignature {
    pub signature: String,
    pub pq_signature: String,
}

/// Sign a message under both schemes.
pub fn sign_message(message: &str, master_seed_hex: &str) -> Result<HybridSignature, String> {
    let seed = kdf::MasterSeed::from_hex(master_seed_hex)?;
    Ok(HybridSignature {
        signature: pos::sign_message(message, &seed.secp256k1_secret_hex()?)?,
        pq_signature: pq::sign_message_with_seed(message, &seed.ml_dsa_seed())?,
    })
}

/// Sign a block hash under both schemes, as a hybrid validator must.
///
/// A single call for both halves on purpose: the classical half has to be
/// signed with the *derived* key, and a caller reaching for the master seed
/// instead would produce a signature that no longer matches the validator's
/// registered public key. One function removes the choice.
pub fn sign_block_hash(block_hash: &str, master_seed_hex: &str) -> Result<HybridSignature, String> {
    let seed = kdf::MasterSeed::from_hex(master_seed_hex)?;
    Ok(HybridSignature {
        signature: pos::sign_block_hash(block_hash, &seed.secp256k1_secret_hex()?)?,
        pq_signature: pq::sign_block_hash_with_seed(block_hash, &seed.ml_dsa_seed())?,
    })
}

/// The signing material for one account, resolved from the operator's stored
/// secret.
///
/// This type exists because "sign with the private key" is ambiguous for a
/// hybrid account and getting it wrong is silent. The stored secret of a
/// classical account *is* its ECDSA key; the stored secret of a hybrid
/// account is a master seed, and signing with it directly produces a
/// signature under a key the account does not have. Both look like 32 bytes
/// of hex. So the resolution happens once, here, and callers sign through
/// this type instead of choosing.
#[derive(Clone)]
pub struct SigningKeys {
    pub scheme: AccountScheme,
    pub address: String,
    pub public_key: String,
    pub vrf_public_key: String,
    /// The secp256k1 secret to actually sign with.
    ecdsa_secret: String,
    /// The sr25519 secret to actually prove VRF with.
    vrf_secret: String,
    /// Present only for a hybrid account.
    ml_dsa_seed: Option<[u8; 32]>,
    pub pq_public_key: Option<String>,
}

impl SigningKeys {
    /// A classical `hkm…` account: the secret is the secp256k1 key, and the
    /// VRF key is derived from it as it always has been.
    pub fn classical(secret_hex: &str) -> Result<Self, String> {
        let secret = secret_hex.trim().to_string();
        let public_key = pos::derive_public_key(&secret)?;
        Ok(Self {
            scheme: AccountScheme::Classical,
            address: pos::derive_address(&public_key)?,
            public_key,
            vrf_public_key: vrf::derive_vrf_public_key(&secret)?,
            ecdsa_secret: secret.clone(),
            vrf_secret: secret,
            ml_dsa_seed: None,
            pq_public_key: None,
        })
    }

    /// A hybrid `hkq…` account: every key derived from the master seed under
    /// its own label, so none is computable from another.
    pub fn hybrid(master_seed_hex: &str) -> Result<Self, String> {
        let seed = kdf::MasterSeed::from_hex(master_seed_hex)?;
        let ecdsa_secret = seed.secp256k1_secret_hex()?;
        let vrf_secret = seed.vrf_secret_hex();
        let ml_dsa_seed = seed.ml_dsa_seed();
        let identity = derive_identity(master_seed_hex)?;
        Ok(Self {
            scheme: AccountScheme::Hybrid,
            address: identity.address,
            public_key: identity.public_key,
            vrf_public_key: vrf::derive_vrf_public_key(&vrf_secret)?,
            ecdsa_secret,
            vrf_secret,
            ml_dsa_seed: Some(ml_dsa_seed),
            pq_public_key: Some(identity.pq_public_key),
        })
    }

    /// Resolve against an explicit scheme.
    pub fn for_scheme(scheme: AccountScheme, secret_hex: &str) -> Result<Self, String> {
        match scheme {
            AccountScheme::Classical => Self::classical(secret_hex),
            AccountScheme::Hybrid => Self::hybrid(secret_hex),
        }
    }

    /// Sign an account message. The post-quantum half is `None` for a
    /// classical account, which must not carry one.
    pub fn sign_message(&self, message: &str) -> Result<(String, Option<String>), String> {
        let classical = pos::sign_message(message, &self.ecdsa_secret)?;
        let pq = match &self.ml_dsa_seed {
            Some(seed) => Some(pq::sign_message_with_seed(message, seed)?),
            None => None,
        };
        Ok((classical, pq))
    }

    /// Sign a block hash, under both schemes when the account is hybrid.
    pub fn sign_block_hash(&self, block_hash: &str) -> Result<(String, Option<String>), String> {
        let classical = pos::sign_block_hash(block_hash, &self.ecdsa_secret)?;
        let pq = match &self.ml_dsa_seed {
            Some(seed) => Some(pq::sign_block_hash_with_seed(block_hash, seed)?),
            None => None,
        };
        Ok((classical, pq))
    }

    /// The secp256k1 secret this account actually signs with.
    ///
    /// For a classical account this is the stored secret; for a hybrid
    /// account it is the derived key — never the master seed. Prefer the
    /// `sign_*` methods; this is for callers that must hand the key to
    /// another signer.
    pub fn ecdsa_secret(&self) -> &str {
        &self.ecdsa_secret
    }

    /// Produce this account's VRF output and proof for a slot input.
    pub fn vrf_prove(&self, input: &str) -> Result<(String, String), String> {
        vrf::prove(input, &self.vrf_secret)
    }
}

/// Verify that `address` authorized `message`.
///
/// For a hybrid address this checks three things, and all three matter:
///
/// 1. the two public keys together derive to `address` — so neither key can
///    be substituted;
/// 2. the ECDSA signature verifies;
/// 3. the ML-DSA signature verifies.
///
/// Dropping any one of them collapses hybrid back to a single scheme.
pub fn verify_hybrid(
    address: &str,
    message: &str,
    classical_public_key_hex: &str,
    pq_public_key_hex: &str,
    signature_hex: &str,
    pq_signature_hex: &str,
) -> Result<(), String> {
    let derived = derive_hybrid_address(classical_public_key_hex, pq_public_key_hex)?;
    if derived != address {
        return Err("Sender address does not match the hybrid key pair".to_string());
    }
    if !pos::verify_message(message, classical_public_key_hex, signature_hex) {
        return Err("Classical signature verification failed".to_string());
    }
    if !pq::verify_message(message, pq_public_key_hex, pq_signature_hex) {
        return Err("Post-quantum signature verification failed".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "80f91adc283392febbfc86b7327c055b8559373459040e07e78640e3ac592517";
    const KEY_B: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn a_hybrid_identity_is_deterministic_and_well_formed() {
        let first = derive_identity(KEY_A).unwrap();
        let second = derive_identity(KEY_A).unwrap();
        assert_eq!(first.address, second.address);
        assert!(first.address.starts_with(HYBRID_ADDRESS_PREFIX));
        assert_eq!(first.address.len(), 43);
        assert_eq!(scheme_of(&first.address), Some(AccountScheme::Hybrid));
    }

    /// A hybrid address must be distinguishable from the classical address of
    /// the same secret — they are different accounts with different rules.
    #[test]
    fn hybrid_and_classical_addresses_of_one_secret_differ() {
        let hybrid = derive_identity(KEY_A).unwrap();
        let classical = pos::derive_address(&pos::derive_public_key(KEY_A).unwrap()).unwrap();
        assert_ne!(hybrid.address, classical);
        assert_eq!(scheme_of(&classical), Some(AccountScheme::Classical));
    }

    /// The seed is not an ECDSA key. Spelled out as an equality that must
    /// fail: reading the backup as a classical private key does not produce
    /// the hybrid account's classical public key.
    #[test]
    fn the_master_seed_is_not_the_accounts_ecdsa_key() {
        let hybrid = derive_identity(KEY_A).unwrap();
        let seed_as_ecdsa_key = pos::derive_public_key(KEY_A).unwrap();
        assert_ne!(
            hybrid.public_key, seed_as_ecdsa_key,
            "the master seed is still being used as the ECDSA private key"
        );
        assert_eq!(
            hybrid.public_key,
            pos::derive_public_key(&ecdsa_secret_hex(KEY_A).unwrap()).unwrap()
        );
    }

    /// **The attack the whole scheme exists to stop, run the way a real
    /// adversary would run it.**
    ///
    /// A quantum adversary does not politely omit the post-quantum
    /// signature. It runs Shor's algorithm on the secp256k1 public key that
    /// every transaction publishes, recovers that private key, and then tries
    /// to reach the ML-DSA key from it — including by running this crate's
    /// own derivation, which is public code.
    ///
    /// Under the first derivation this succeeded completely: the recovered
    /// key *was* the master seed, so `sign_message` with it produced a valid
    /// pair of signatures for the victim's address. The second signature was
    /// decoration.
    #[test]
    fn recovering_the_classical_key_does_not_yield_the_post_quantum_key() {
        let victim = derive_identity(KEY_A).unwrap();

        // Everything Shor's algorithm yields, and nothing else.
        let recovered = ecdsa_secret_hex(KEY_A).unwrap();
        assert_eq!(
            pos::derive_public_key(&recovered).unwrap(),
            victim.public_key,
            "the test is not modelling a real recovery"
        );

        // Route 1: treat the recovered key as the account's master seed —
        // what the old layout let an adversary do.
        let forged = derive_identity(&recovered).unwrap();
        assert_ne!(forged.pq_public_key, victim.pq_public_key);
        assert_ne!(forged.address, victim.address);

        // Route 2: feed it straight into the post-quantum derivation.
        assert_ne!(
            pq::derive_pq_public_key(&recovered).unwrap(),
            victim.pq_public_key
        );

        // So the best forgery available is the victim's real classical
        // signature beside an ML-DSA signature under a key the adversary
        // controls. It must not authorize the victim's address.
        let message = "drain the account";
        let classical = pos::sign_message(message, &recovered).unwrap();
        let pq_signature = pq::sign_message(message, &recovered).unwrap();
        assert!(
            verify_hybrid(
                &victim.address,
                message,
                &victim.public_key,
                &forged.pq_public_key,
                &classical,
                &pq_signature,
            )
            .is_err(),
            "a recovered secp256k1 key was enough to spend a hybrid account"
        );

        // And it cannot pass by naming the victim's real post-quantum key
        // either, because it cannot sign for it.
        assert!(verify_hybrid(
            &victim.address,
            message,
            &victim.public_key,
            &victim.pq_public_key,
            &classical,
            &pq_signature,
        )
        .is_err());
    }

    #[test]
    fn signs_and_verifies_under_both_schemes() {
        let id = derive_identity(KEY_A).unwrap();
        let sig = sign_message("pay alice 10", KEY_A).unwrap();
        assert!(verify_hybrid(
            &id.address,
            "pay alice 10",
            &id.public_key,
            &id.pq_public_key,
            &sig.signature,
            &sig.pq_signature,
        )
        .is_ok());
    }

    /// The point of the whole exercise: a valid ECDSA signature alone must
    /// not move a hybrid account. This is what an attacker holding a broken
    /// secp256k1 would have.
    #[test]
    fn a_classical_signature_alone_cannot_authorize_a_hybrid_account() {
        let id = derive_identity(KEY_A).unwrap();
        let classical_only =
            pos::sign_message("pay alice 10", &ecdsa_secret_hex(KEY_A).unwrap()).unwrap();
        // Genuine ECDSA signature, garbage where ML-DSA should be.
        let result = verify_hybrid(
            &id.address,
            "pay alice 10",
            &id.public_key,
            &id.pq_public_key,
            &classical_only,
            &"00".repeat(pq::PQ_SIGNATURE_LEN),
        );
        assert!(
            result.is_err(),
            "hybrid account fell to a classical signature"
        );
    }

    /// And the converse: breaking ML-DSA alone is not enough either.
    #[test]
    fn a_post_quantum_signature_alone_cannot_authorize_a_hybrid_account() {
        let id = derive_identity(KEY_A).unwrap();
        let pq_only = pq::sign_message("pay alice 10", KEY_A).unwrap();
        let result = verify_hybrid(
            &id.address,
            "pay alice 10",
            &id.public_key,
            &id.pq_public_key,
            &"00".repeat(64),
            &pq_only,
        );
        assert!(result.is_err());
    }

    /// An attacker who broke secp256k1 would hold the victim's classical key
    /// and could sign with it — but they do not have the victim's ML-DSA key,
    /// so they would substitute their own. Binding both keys into the address
    /// is what defeats that.
    #[test]
    fn substituting_the_post_quantum_key_changes_the_account() {
        let victim = derive_identity(KEY_A).unwrap();
        let attacker = derive_identity(KEY_B).unwrap();

        // Victim's classical key, attacker's PQ key, both signatures valid
        // for their respective keys.
        let classical = pos::sign_message("drain", &ecdsa_secret_hex(KEY_A).unwrap()).unwrap();
        let pq_sig = pq::sign_message("drain", KEY_B).unwrap();

        let result = verify_hybrid(
            &victim.address,
            "drain",
            &victim.public_key,
            &attacker.pq_public_key,
            &classical,
            &pq_sig,
        );
        assert!(
            result.is_err(),
            "a substituted post-quantum key was accepted for the victim's address"
        );
    }

    /// Symmetrically, substituting the classical key must fail too.
    #[test]
    fn substituting_the_classical_key_changes_the_account() {
        let victim = derive_identity(KEY_A).unwrap();
        let attacker = derive_identity(KEY_B).unwrap();
        let classical = pos::sign_message("drain", &ecdsa_secret_hex(KEY_B).unwrap()).unwrap();
        let pq_sig = pq::sign_message("drain", KEY_A).unwrap();

        assert!(verify_hybrid(
            &victim.address,
            "drain",
            &attacker.public_key,
            &victim.pq_public_key,
            &classical,
            &pq_sig,
        )
        .is_err());
    }

    /// A hybrid validator's block signatures must both check out against the
    /// keys its address commits to.
    #[test]
    fn a_validator_signs_blocks_under_both_schemes() {
        let id = derive_identity(KEY_A).unwrap();
        let block_hash = "a".repeat(64);
        let signed = sign_block_hash(&block_hash, KEY_A).unwrap();
        assert!(pos::verify_block_signature(
            &block_hash,
            &id.public_key,
            &signed.signature
        ));
        assert!(pq::verify_block_signature(
            &block_hash,
            &id.pq_public_key,
            &signed.pq_signature
        ));
        // And a recovered classical key does not produce the pair.
        let recovered = ecdsa_secret_hex(KEY_A).unwrap();
        let forged = sign_block_hash(&block_hash, &recovered).unwrap();
        assert!(!pq::verify_block_signature(
            &block_hash,
            &id.pq_public_key,
            &forged.pq_signature
        ));
    }

    /// A hybrid validator's VRF key comes from its own label, so Shor on the
    /// VRF key is no route to the post-quantum half either.
    #[test]
    fn the_vrf_key_is_derived_under_its_own_label() {
        let vrf_secret = vrf_secret_hex(KEY_A).unwrap();
        assert_ne!(vrf_secret, KEY_A);
        assert_ne!(vrf_secret, ecdsa_secret_hex(KEY_A).unwrap());
        assert_eq!(
            derive_vrf_public_key(KEY_A).unwrap(),
            vrf::derive_vrf_public_key(&vrf_secret).unwrap()
        );
        // The classical reading of the backup is a different VRF key.
        assert_ne!(
            derive_vrf_public_key(KEY_A).unwrap(),
            vrf::derive_vrf_public_key(KEY_A).unwrap()
        );
    }

    #[test]
    fn rejects_a_tampered_message() {
        let id = derive_identity(KEY_A).unwrap();
        let sig = sign_message("pay alice 10", KEY_A).unwrap();
        assert!(verify_hybrid(
            &id.address,
            "pay alice 1000",
            &id.public_key,
            &id.pq_public_key,
            &sig.signature,
            &sig.pq_signature,
        )
        .is_err());
    }

    /// The dispatch must not be able to sign a hybrid account's blocks with
    /// the master seed, which is the mistake it exists to prevent.
    #[test]
    fn signing_keys_resolve_per_scheme() {
        let classical = SigningKeys::classical(KEY_A).unwrap();
        assert_eq!(classical.scheme, AccountScheme::Classical);
        assert!(classical.pq_public_key.is_none());
        // Unchanged for classical accounts: the secret is the ECDSA key.
        assert_eq!(classical.public_key, pos::derive_public_key(KEY_A).unwrap());
        assert_eq!(
            classical.vrf_public_key,
            vrf::derive_vrf_public_key(KEY_A).unwrap()
        );
        let (sig, pq_sig) = classical.sign_message("m").unwrap();
        assert!(pq_sig.is_none());
        assert!(pos::verify_message("m", &classical.public_key, &sig));

        let hybrid = SigningKeys::hybrid(KEY_A).unwrap();
        assert_eq!(hybrid.scheme, AccountScheme::Hybrid);
        assert_eq!(hybrid.address, derive_identity(KEY_A).unwrap().address);
        assert_ne!(hybrid.public_key, classical.public_key);
        assert_ne!(hybrid.vrf_public_key, classical.vrf_public_key);
        let (sig, pq_sig) = hybrid.sign_message("m").unwrap();
        let pq_sig = pq_sig.expect("a hybrid account must sign both halves");
        assert!(verify_hybrid(
            &hybrid.address,
            "m",
            &hybrid.public_key,
            hybrid.pq_public_key.as_deref().unwrap(),
            &sig,
            &pq_sig,
        )
        .is_ok());

        // The VRF proof verifies against the key the validator registers.
        let (output, proof) = hybrid.vrf_prove("slot-7").unwrap();
        assert!(vrf::verify(
            "slot-7",
            &hybrid.vrf_public_key,
            &output,
            &proof
        ));
    }

    #[test]
    fn address_classification_rejects_malformed_input() {
        assert_eq!(scheme_of(""), None);
        assert_eq!(scheme_of("hkq"), None);
        assert_eq!(scheme_of(&format!("hkq{}", "z".repeat(40))), None);
        // Uppercase hex would give one key two spellings.
        let id = derive_identity(KEY_A).unwrap();
        assert_eq!(scheme_of(&id.address.to_uppercase()), None);
        assert_eq!(scheme_of(&id.address[..42]), None);
    }

    #[test]
    fn rejects_malformed_keys_when_deriving() {
        let id = derive_identity(KEY_A).unwrap();
        assert!(derive_hybrid_address("not-hex", &id.pq_public_key).is_err());
        assert!(derive_hybrid_address(&id.public_key, "not-hex").is_err());
        // A syntactically fine but invalid curve point must not become an
        // address nobody could ever sign for.
        assert!(derive_hybrid_address(&"04".repeat(65), &id.pq_public_key).is_err());
    }
}

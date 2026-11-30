//! Key derivation for hybrid (quantum-ready) accounts.
//!
//! # The problem this solves
//!
//! A hybrid account is authorized by two signatures — secp256k1 and
//! ML-DSA-65 — and the promise is that it stays safe while *either* scheme
//! holds. That promise is only real if the two private keys are
//! **independent**.
//!
//! The first implementation broke it. It took the 32-byte secret a user
//! already backed up, used it directly as the secp256k1 private key, and
//! derived the ML-DSA seed from it:
//!
//! ```text
//!   secret ───────────────────────────────> secp256k1 private key
//!          └── SHA256("…pq-key-v1" ‖ secret) ──> ML-DSA seed
//! ```
//!
//! Every transaction publishes the secp256k1 *public* key. An adversary with
//! Shor's algorithm recovers the private key from it — and under that layout
//! the private key **is** the secret, which is the input to the ML-DSA
//! derivation. The adversary then runs this crate's own public derivation and
//! holds both keys. Both signatures verify, the address matches, and the
//! second scheme has contributed nothing against the exact adversary it was
//! added for. The domain separator did stop the two keys being the same
//! bytes; it could not stop one being computable from the other.
//!
//! # The fix
//!
//! The backup is a **master seed** that is not any scheme's private key. Each
//! scheme's key is a separate HKDF-SHA256 (RFC 5869) output under its own
//! label:
//!
//! ```text
//!   master seed ─┬── HKDF(info="…/secp256k1")   ──> secp256k1 private key
//!                ├── HKDF(info="…/ml-dsa-65")   ──> ML-DSA seed ξ
//!                └── HKDF(info="…/sr25519-vrf") ──> VRF secret
//! ```
//!
//! HKDF-Expand is a PRF, so each output is independent of the others: an
//! adversary who recovers the secp256k1 private key learns nothing about the
//! master seed, and therefore nothing about the ML-DSA seed. Recovering the
//! master seed from one 32-byte output means inverting HMAC-SHA256, which is
//! not something Shor or Grover offers a useful advantage against.
//!
//! The derivation is one-way in the direction that matters. It is *not* a
//! claim that the secp256k1 key is independently safe — it is still ECDSA,
//! still breakable by Shor. The claim is narrower and is the one hybrid
//! needs: breaking it does not reach the other half.
//!
//! # Compatibility
//!
//! This changes every `hkq…` address, because the classical public key bound
//! into the address changes. There is deliberately **no v1 compatibility
//! path**: offering one would leave a derivation in the codebase under which
//! the attack above still works, and an attacker gets to pick which path to
//! attack. Classical `hkm…` accounts are untouched — their secret is still
//! the secp256k1 private key, exactly as before, because a classical account
//! never claimed post-quantum protection in the first place.

use hkdf::Hkdf;
use secp256k1::SecretKey;
use sha2::Sha256;

/// HKDF salt. Fixed and public — the salt anchors the derivation to this
/// chain and this version; secrecy lives entirely in the master seed.
const KDF_SALT: &[u8] = b"hikmalayer-hybrid-kdf-v2";

/// Label for the secp256k1 account key.
const LABEL_SECP256K1: &[u8] = b"hikmalayer-hybrid-v2/secp256k1";

/// Label for the ML-DSA-65 seed (FIPS 204 keygen input ξ).
const LABEL_ML_DSA: &[u8] = b"hikmalayer-hybrid-v2/ml-dsa-65";

/// Label for the sr25519 VRF secret used by hybrid validators.
const LABEL_VRF: &[u8] = b"hikmalayer-hybrid-v2/sr25519-vrf";

/// How many counter values to try before giving up on a valid scalar.
///
/// Each try fails with probability under 2^-128, so one is always enough in
/// practice. The loop exists so the derivation is *total* and specified
/// rather than relying on that — and the bound keeps it from spinning if a
/// future curve change made failures common.
const MAX_SCALAR_ATTEMPTS: u8 = 64;

/// A master seed: 32 bytes that are not, by themselves, any scheme's key.
#[derive(Clone)]
pub struct MasterSeed([u8; 32]);

impl MasterSeed {
    /// Parse a 32-byte master seed from hex.
    pub fn from_hex(value: &str) -> Result<Self, String> {
        let bytes =
            hex::decode(value.trim()).map_err(|_| "master seed is not valid hex".to_string())?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "master seed must be 32 bytes".to_string())?;
        // All-zero is not a secret anybody meant to use, and it is the
        // classic uninitialised-buffer value. Refuse it rather than mint an
        // account every such buffer shares.
        if bytes.iter().all(|byte| *byte == 0) {
            return Err("master seed must not be all zero".to_string());
        }
        Ok(Self(bytes))
    }

    /// Expand to 32 bytes under `label` and `counter`.
    fn expand(&self, label: &[u8], counter: u8) -> [u8; 32] {
        let mut info = Vec::with_capacity(label.len() + 1);
        info.extend_from_slice(label);
        info.push(counter);

        let mut out = [0u8; 32];
        Hkdf::<Sha256>::new(Some(KDF_SALT), &self.0)
            .expand(&info, &mut out)
            // 32 bytes is far below HKDF-SHA256's 255·32-byte ceiling, so
            // this cannot fail for any input.
            .expect("HKDF output length is within bounds");
        out
    }

    /// The secp256k1 private key for this account, as hex.
    ///
    /// Derived, never the backup: this is the value an adversary running
    /// Shor's algorithm on a published public key recovers, and recovering it
    /// must not reach [`Self::ml_dsa_seed`].
    pub fn secp256k1_secret_hex(&self) -> Result<String, String> {
        for counter in 0..MAX_SCALAR_ATTEMPTS {
            let candidate = self.expand(LABEL_SECP256K1, counter);
            // Rejection sampling, deterministic: 32 uniform bytes are a valid
            // scalar unless they are zero or at least the group order.
            if SecretKey::from_slice(&candidate).is_ok() {
                return Ok(hex::encode(candidate));
            }
        }
        Err("could not derive a valid secp256k1 key from this master seed".to_string())
    }

    /// The ML-DSA-65 seed ξ for this account (FIPS 204 Algorithm 1 input).
    ///
    /// Any 32 bytes are a valid ξ, so there is nothing to reject.
    pub fn ml_dsa_seed(&self) -> [u8; 32] {
        self.expand(LABEL_ML_DSA, 0)
    }

    /// The sr25519 VRF secret for this account, as hex.
    ///
    /// Any 32 bytes are a valid schnorrkel mini secret key.
    pub fn vrf_secret_hex(&self) -> String {
        hex::encode(self.expand(LABEL_VRF, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "80f91adc283392febbfc86b7327c055b8559373459040e07e78640e3ac592517";
    const OTHER: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    /// The whole point. Under the v1 derivation the master seed *was* the
    /// secp256k1 private key, so Shor handed the adversary the input to the
    /// ML-DSA derivation. Now it does not.
    #[test]
    fn the_master_seed_is_not_the_secp256k1_private_key() {
        let seed = MasterSeed::from_hex(SEED).unwrap();
        assert_ne!(seed.secp256k1_secret_hex().unwrap(), SEED);
    }

    /// Each scheme's key must be independent of the others — no label's
    /// output may be computable from another's.
    #[test]
    fn the_three_keys_are_distinct() {
        let seed = MasterSeed::from_hex(SEED).unwrap();
        let secp = seed.secp256k1_secret_hex().unwrap();
        let ml_dsa = hex::encode(seed.ml_dsa_seed());
        let vrf = seed.vrf_secret_hex();
        assert_ne!(secp, ml_dsa);
        assert_ne!(secp, vrf);
        assert_ne!(ml_dsa, vrf);
        // And none of them is the seed itself.
        for key in [&secp, &ml_dsa, &vrf] {
            assert_ne!(key.as_str(), SEED);
        }
    }

    /// Deriving from the recovered secp256k1 key — treating it as a master
    /// seed, which is what the v1 layout effectively allowed — must not
    /// reproduce the account's ML-DSA seed.
    #[test]
    fn the_recovered_classical_key_does_not_regenerate_the_ml_dsa_seed() {
        let seed = MasterSeed::from_hex(SEED).unwrap();
        let recovered = seed.secp256k1_secret_hex().unwrap();
        let as_seed = MasterSeed::from_hex(&recovered).unwrap();
        assert_ne!(as_seed.ml_dsa_seed(), seed.ml_dsa_seed());
        assert_ne!(as_seed.vrf_secret_hex(), seed.vrf_secret_hex());
    }

    #[test]
    fn derivation_is_deterministic_and_seed_specific() {
        let a = MasterSeed::from_hex(SEED).unwrap();
        let b = MasterSeed::from_hex(SEED).unwrap();
        let other = MasterSeed::from_hex(OTHER).unwrap();
        assert_eq!(
            a.secp256k1_secret_hex().unwrap(),
            b.secp256k1_secret_hex().unwrap()
        );
        assert_eq!(a.ml_dsa_seed(), b.ml_dsa_seed());
        assert_eq!(a.vrf_secret_hex(), b.vrf_secret_hex());
        assert_ne!(
            a.secp256k1_secret_hex().unwrap(),
            other.secp256k1_secret_hex().unwrap()
        );
        assert_ne!(a.ml_dsa_seed(), other.ml_dsa_seed());
    }

    /// Whitespace is tolerated; anything else about the shape is not.
    #[test]
    fn rejects_a_malformed_master_seed() {
        assert!(MasterSeed::from_hex("").is_err());
        assert!(MasterSeed::from_hex("not-hex").is_err());
        assert!(MasterSeed::from_hex(&"ab".repeat(31)).is_err());
        assert!(MasterSeed::from_hex(&"ab".repeat(33)).is_err());
        assert!(MasterSeed::from_hex(&"00".repeat(32)).is_err());
        assert!(MasterSeed::from_hex(&format!("  {}  ", SEED)).is_ok());
    }

    /// A derived scalar must be usable as a secp256k1 key for every seed, not
    /// just the convenient one.
    #[test]
    fn every_seed_yields_a_usable_scalar() {
        for index in 0u8..64 {
            let seed_hex = hex::encode([index.wrapping_add(1); 32]);
            let seed = MasterSeed::from_hex(&seed_hex).unwrap();
            let secret = seed.secp256k1_secret_hex().unwrap();
            let bytes = hex::decode(&secret).unwrap();
            assert!(
                SecretKey::from_slice(&bytes).is_ok(),
                "seed {} gave an unusable scalar",
                index
            );
        }
    }
}

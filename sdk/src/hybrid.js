// Hybrid (quantum-ready) accounts.
//
// Mirrors `src/consensus/kdf.rs`, `src/consensus/pq.rs` and
// `src/consensus/hybrid.rs` exactly. A hybrid account is authorized by TWO
// signatures over the same message — secp256k1 ECDSA and ML-DSA-65
// (FIPS 204) — and both must verify. An attacker therefore has to break both
// schemes to forge one transaction.
//
//   hkm…  classical  secret = ECDSA key
//                    address = SHA256(secp_pub)[..20]
//   hkq…  hybrid     secret = master seed; both keys derived from it
//                    address = SHA256(domain ‖ secp_pub ‖ mldsa_pub)[..20]
//
// The hybrid address commits to BOTH public keys. That is what stops an
// attacker who broke secp256k1 from presenting the victim's classical key
// alongside an ML-DSA key of their own: substituting either key names a
// different account.
//
// # Why the master seed is not the ECDSA key
//
// Two signatures only help if the two KEYS are independent. The first
// version of this scheme used the user's 32-byte secret directly as the
// secp256k1 private key and derived the ML-DSA seed from it by hashing. Every
// transaction publishes the secp256k1 public key, so an adversary running
// Shor's algorithm recovered that secret — and the secret was the input to
// the ML-DSA derivation, which is public code. Both keys fell to one break
// and the post-quantum half protected nothing.
//
// So a hybrid account's secret is a **master seed**, and each key is a
// separate HKDF-SHA256 (RFC 5869) label over it:
//
//   master seed ─┬── HKDF "…/secp256k1" ──> ECDSA key (published, breakable)
//                └── HKDF "…/ml-dsa-65" ──> ML-DSA seed ξ
//
// Recovering the ECDSA key reveals nothing about the master seed, so nothing
// about ξ. Never use one 32-byte value as both a classical private key and a
// hybrid master seed: that reintroduces exactly the break above.
//
// # Determinism, and why it has to be exact
//
// Keys and signatures are both derived deterministically, so this file and
// the Rust node produce byte-identical output from the same inputs.
// `test/hybrid.test.mjs` asserts that against the `hikma-wallet` CLI. If it
// ever drifts, hybrid transactions signed here stop verifying on chain —
// there is no partial failure mode to debug, just "signature verification
// failed".

import { ml_dsa65 } from "@noble/post-quantum/ml-dsa.js";
import { hkdf } from "@noble/hashes/hkdf";
import { sha256 } from "@noble/hashes/sha256";
import { bytesToHex, concatBytes, hexToBytes, utf8ToBytes } from "@noble/hashes/utils";
import { secp256k1 } from "@noble/curves/secp256k1";
import {
  derivePublicKey,
  normalizeHex,
  signMessage,
  verifyMessage,
} from "./signer.js";

/// Address prefix for hybrid accounts.
export const HYBRID_ADDRESS_PREFIX = "hkq";

/// ML-DSA-65 sizes, in bytes. Honest cost: ~5.3 KB of key and signature
/// material per hybrid transaction, against ~130 bytes classical.
export const PQ_PUBLIC_KEY_LEN = 1952;
export const PQ_SIGNATURE_LEN = 3309;

// Domain separators. Each keeps one set of 32 bytes from keying two
// different things — the reuse that turns one break into two.
const PQ_SIGN_DOMAIN = utf8ToBytes("hikmalayer-pq-sign-v1");
const HYBRID_ADDRESS_DOMAIN = utf8ToBytes("hikmalayer-hybrid-address-v1");

/// HKDF salt and labels. Public values: all secrecy is in the master seed.
/// These must match `src/consensus/kdf.rs` byte for byte.
const KDF_SALT = utf8ToBytes("hikmalayer-hybrid-kdf-v2");
const LABEL_SECP256K1 = utf8ToBytes("hikmalayer-hybrid-v2/secp256k1");
const LABEL_ML_DSA = utf8ToBytes("hikmalayer-hybrid-v2/ml-dsa-65");

/// Counter values tried before giving up on a valid scalar. Each fails with
/// probability under 2^-128, so one is always enough in practice; the bound
/// makes the derivation total rather than relying on that.
const MAX_SCALAR_ATTEMPTS = 64;

/// FIPS 204's application context string. Names the chain, so an ML-DSA
/// signature made for Hikmalayer cannot be lifted into another protocol.
const PQ_CONTEXT = utf8ToBytes("hikmalayer");

/// Generate a master seed with the platform CSPRNG.
///
/// Unlike a private key this needs no curve-order check — it is not a
/// scalar. Use this, not `generatePrivateKey`, for a hybrid account: the two
/// are different kinds of secret and one value must never be both.
export function generateMasterSeed() {
  return bytesToHex(crypto.getRandomValues(new Uint8Array(32)));
}

/// A master seed is 32 bytes. It is deliberately NOT required to be a valid
/// secp256k1 scalar, because it is not an ECDSA key — that is the whole
/// point. All-zero is refused: it is the classic uninitialised buffer, not a
/// secret anyone meant to use.
function requireMasterSeed(masterSeedHex) {
  const hex = normalizeHex(masterSeedHex);
  let bytes;
  try {
    bytes = hexToBytes(hex);
  } catch {
    throw new Error("master seed is not valid hex");
  }
  if (bytes.length !== 32) throw new Error("master seed must be 32 bytes");
  if (bytes.every((byte) => byte === 0)) throw new Error("master seed must not be all zero");
  return bytes;
}

/// HKDF-SHA256 to 32 bytes under `label` and `counter`.
function expand(masterSeed, label, counter) {
  return hkdf(sha256, masterSeed, KDF_SALT, concatBytes(label, Uint8Array.of(counter)), 32);
}

/// The account's secp256k1 private key, as hex.
///
/// Derived, never the backup: this is the value an adversary running Shor's
/// algorithm on a published public key recovers, and it must not be a route
/// back to the master seed or to ξ.
export function deriveEcdsaSecret(masterSeedHex) {
  const masterSeed = requireMasterSeed(masterSeedHex);
  for (let counter = 0; counter < MAX_SCALAR_ATTEMPTS; counter += 1) {
    // Rejection sampling, deterministic and identical to the Rust: 32
    // uniform bytes are a valid scalar unless zero or >= the group order.
    const candidate = expand(masterSeed, LABEL_SECP256K1, counter);
    if (secp256k1.utils.isValidPrivateKey(candidate)) return bytesToHex(candidate);
  }
  throw new Error("could not derive a valid secp256k1 key from this master seed");
}

/// The ML-DSA seed (FIPS 204's ξ) for an account.
export function derivePqSeed(masterSeedHex) {
  return expand(requireMasterSeed(masterSeedHex), LABEL_ML_DSA, 0);
}

/// The account's ML-DSA-65 public key, as hex.
export function derivePqPublicKey(masterSeedHex) {
  return derivePqPublicKeyFromSeed(derivePqSeed(masterSeedHex));
}

/// The ML-DSA-65 public key for a ξ you already hold.
export function derivePqPublicKeyFromSeed(seed) {
  return bytesToHex(ml_dsa65.keygen(seed).publicKey);
}

export function isValidPqPublicKey(value) {
  try {
    return hexToBytes(normalizeHex(value)).length === PQ_PUBLIC_KEY_LEN;
  } catch {
    return false;
  }
}

/// Sign under ML-DSA-65.
///
/// The signing randomness is a seed derived from (key, message) instead of
/// fresh entropy. This is FIPS 204's hedged variant with `rnd` pinned: it is
/// conforming, it makes signatures reproducible across implementations, and
/// it means a broken RNG on the user's machine cannot leak the key.
export function pqSignMessage(message, masterSeedHex) {
  return pqSignMessageWithSeed(message, derivePqSeed(masterSeedHex));
}

/// Sign under ML-DSA-65 with a ξ you already hold.
export function pqSignMessageWithSeed(message, seed) {
  const body = utf8ToBytes(message);
  return bytesToHex(
    ml_dsa65.sign(body, ml_dsa65.keygen(seed).secretKey, {
      context: PQ_CONTEXT,
      extraEntropy: sha256(concatBytes(PQ_SIGN_DOMAIN, seed, body)),
    })
  );
}

/// Verify an ML-DSA signature. Returns false for malformed input rather than
/// throwing, so a caller cannot mistake "could not check" for "valid".
export function pqVerifyMessage(message, pqPublicKeyHex, pqSignatureHex) {
  try {
    const publicKey = hexToBytes(normalizeHex(pqPublicKeyHex));
    const signature = hexToBytes(normalizeHex(pqSignatureHex));
    if (publicKey.length !== PQ_PUBLIC_KEY_LEN) return false;
    if (signature.length !== PQ_SIGNATURE_LEN) return false;
    return ml_dsa65.verify(signature, utf8ToBytes(message), publicKey, { context: PQ_CONTEXT });
  } catch {
    return false;
  }
}

/// A public key's ONE canonical spelling: uncompressed, 65 bytes, `04`-
/// prefixed, lower-case hex.
///
/// secp256k1 accepts a 33-byte compressed encoding of the same key, and hex
/// accepts upper case. Both hash to the same address and verify the same
/// signatures, so allowing them would give one authorized transaction more
/// than one valid on-wire form — and therefore more than one transaction id.
/// The node rejects them; mirrors `pos::canonical_public_key`.
export function isCanonicalPublicKey(value) {
  const hex = String(value ?? "").trim();
  if (!/^04[0-9a-f]{128}$/.test(hex)) return false;
  try {
    return bytesToHex(secp256k1.ProjectivePoint.fromHex(hex).toRawBytes(false)) === hex;
  } catch {
    return false;
  }
}

/// The same rule for an ML-DSA key: lower-case hex, exact length.
export function isCanonicalPqPublicKey(value) {
  return /^[0-9a-f]+$/.test(String(value ?? "")) && isValidPqPublicKey(value);
}

/// Derive a hybrid address from both public keys.
export function deriveHybridAddress(publicKeyHex, pqPublicKeyHex) {
  const publicKey = String(publicKeyHex ?? "").trim();
  const pqPublicKey = String(pqPublicKeyHex ?? "").trim();
  // Canonical only — and a malformed point is rejected on the way, so it can
  // never reach the hash and become an address nobody could ever sign for.
  if (!isCanonicalPublicKey(publicKey)) {
    throw new Error(
      "classical public key must be the canonical uncompressed form (04 + 128 lower-case hex)"
    );
  }
  if (!isCanonicalPqPublicKey(pqPublicKey)) {
    throw new Error("post-quantum public key must be 1952 bytes of lower-case hex");
  }
  const hash = sha256(
    concatBytes(
      HYBRID_ADDRESS_DOMAIN,
      secp256k1.ProjectivePoint.fromHex(publicKey).toRawBytes(false),
      hexToBytes(pqPublicKey)
    )
  );
  return HYBRID_ADDRESS_PREFIX + bytesToHex(hash.slice(0, 20));
}

export function isHybridAddress(value) {
  return /^hkq[0-9a-f]{40}$/.test(String(value ?? "").trim());
}

/// Everything a hybrid account is, from its master seed.
///
/// Note what this is *not*: `publicKey` is not `derivePublicKey(masterSeed)`.
/// The seed is not an ECDSA key, so the classical key is derived first.
export function deriveHybridIdentity(masterSeedHex) {
  const publicKey = derivePublicKey(deriveEcdsaSecret(masterSeedHex));
  const pqPublicKey = derivePqPublicKey(masterSeedHex);
  return {
    address: deriveHybridAddress(publicKey, pqPublicKey),
    publicKey,
    pqPublicKey,
  };
}

/// Verify that `address` authorized `message` under both schemes.
///
/// All three checks matter; dropping any one collapses hybrid back to a
/// single scheme:
///   1. the two keys together derive to `address`
///   2. the ECDSA signature verifies
///   3. the ML-DSA signature verifies
export function verifyHybrid(
  address,
  message,
  publicKeyHex,
  pqPublicKeyHex,
  signatureHex,
  pqSignatureHex
) {
  let derived;
  try {
    derived = deriveHybridAddress(publicKeyHex, pqPublicKeyHex);
  } catch {
    return false;
  }
  if (derived !== String(address ?? "").trim()) return false;
  if (!verifyMessage(message, publicKeyHex, signatureHex)) return false;
  return pqVerifyMessage(message, pqPublicKeyHex, pqSignatureHex);
}

/// A local signer for a hybrid (`hkq…`) account.
///
/// Takes a **master seed**, not a classical private key. `LocalSigner` takes
/// a secp256k1 private key and controls an `hkm…` address; this takes a
/// master seed and controls an `hkq…` address. They are different accounts
/// with separate balances, and the two secrets must be different values —
/// see the note at the top of this file.
///
/// `sign()` returns both signatures. The client detects that shape and puts
/// the post-quantum half on the wire alongside the classical one.
export class HybridSigner {
  #masterSeed;
  #ecdsaSecret;
  #pqSeed;

  constructor(masterSeedHex) {
    requireMasterSeed(masterSeedHex);
    this.#masterSeed = normalizeHex(masterSeedHex);
    // Resolved once. Signing must never reach for the master seed directly:
    // it would produce a signature under a key this account does not have.
    this.#ecdsaSecret = deriveEcdsaSecret(this.#masterSeed);
    this.#pqSeed = derivePqSeed(this.#masterSeed);
    this.publicKey = derivePublicKey(this.#ecdsaSecret);
    this.pqPublicKey = derivePqPublicKeyFromSeed(this.#pqSeed);
    this.address = deriveHybridAddress(this.publicKey, this.pqPublicKey);
  }

  /// The scheme this signer authorizes for. The client reads it to decide
  /// which fields a request needs.
  get scheme() {
    return "hybrid";
  }

  async sign(message) {
    return {
      signature: signMessage(message, this.#ecdsaSecret),
      pqSignature: pqSignMessageWithSeed(message, this.#pqSeed),
    };
  }

  /// Deliberately explicit: reading the secret back is a decision, not a
  /// getter. This is the master seed — the thing to back up.
  exportPrivateKey() {
    return this.#masterSeed;
  }

  /// Alias that names what is actually returned.
  exportMasterSeed() {
    return this.#masterSeed;
  }
}

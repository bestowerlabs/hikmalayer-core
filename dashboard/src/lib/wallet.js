// Hikmalayer browser wallet — key handling, native signing, encrypted vault.
//
// SECURITY MODEL
// --------------
// * The private key is generated in the browser and NEVER leaves it. It is
//   never sent to the node, never put in a URL, never logged.
// * At rest it is stored only as AES-256-GCM ciphertext, under a key derived
//   from the user's password with PBKDF2-SHA256 (high iteration count).
//   Without the password the stored blob is useless.
// * While unlocked the key lives in memory only, and is wiped on lock,
//   on an inactivity timeout, and when the tab is closed.
// * Signing reproduces the chain's native scheme exactly (see below), so the
//   node verifies browser signatures identically to `hikma-wallet` ones.
//
// Everything here mirrors src/consensus/pos.rs:
//   address  = "hkm" + hex(SHA256(uncompressed_pubkey)[..20])
//   digest   = SHA256("\x19Hikmalayer Signed Message:\n" + len(msg) + msg)
//   signature= hex(compact ECDSA r||s), low-S normalized
import { secp256k1 } from "@noble/curves/secp256k1";
import { hkdf } from "@noble/hashes/hkdf";
import { sha256 } from "@noble/hashes/sha256";
import { bytesToHex, concatBytes, hexToBytes, utf8ToBytes } from "@noble/hashes/utils";

export const ADDRESS_PREFIX = "hkm";
export const MESSAGE_PREFIX = "\x19Hikmalayer Signed Message:\n";

const VAULT_KEY = "hikmalayer.wallet.v1";
const PBKDF2_ITERATIONS = 310_000; // OWASP guidance for PBKDF2-SHA256
export const AUTO_LOCK_MS = 15 * 60 * 1000;

// ===== Keys and addresses =====

/// Generate a new private key (32 bytes) using the platform CSPRNG.
export function generatePrivateKey() {
  return bytesToHex(secp256k1.utils.randomPrivateKey());
}

export function isValidPrivateKey(hex) {
  try {
    const bytes = hexToBytes(normalizeHex(hex));
    return bytes.length === 32 && secp256k1.utils.isValidPrivateKey(bytes);
  } catch {
    return false;
  }
}

export function normalizeHex(value) {
  return String(value ?? "").trim().replace(/^0x/i, "").toLowerCase();
}

// ===== Secret kinds, and why a vault has to say which it holds =====
//
// A vault's 32 bytes are read one of two ways, and they are NOT
// interchangeable:
//
//   "private-key"  the bytes ARE the secp256k1 private key. This is what an
//                  imported key is, and what the chain's classical `hkm…`
//                  accounts have always been.
//   "master-seed"  the bytes are a seed that is not any scheme's key. Every
//                  key is an HKDF label over it.
//
// A master-seed vault can offer BOTH a classical and a quantum-ready
// account, safely, because neither account's published key is the seed —
// recovering either with Shor's algorithm yields an HKDF output and stops
// there. A private-key vault cannot: its classical public key IS the secret,
// so deriving a hybrid account from the same bytes would mean one break
// takes both accounts. That is why the kind is recorded rather than guessed.
export const SECRET_PRIVATE_KEY = "private-key";
export const SECRET_MASTER_SEED = "master-seed";

/// Vaults written before secret kinds existed hold a raw private key.
export function secretKindOf(vault) {
  return vault?.secretKind === SECRET_MASTER_SEED ? SECRET_MASTER_SEED : SECRET_PRIVATE_KEY;
}

/// Can this vault offer a quantum-ready account?
export function supportsHybrid(vault) {
  return secretKindOf(vault) === SECRET_MASTER_SEED;
}

// ===== Key derivation for master seeds (RFC 5869 HKDF-SHA256) =====
//
// Must match `src/consensus/kdf.rs` byte for byte. Public values: all
// secrecy is in the seed.
const KDF_SALT = utf8ToBytes("hikmalayer-hybrid-kdf-v2");
const LABEL_SECP256K1 = utf8ToBytes("hikmalayer-hybrid-v2/secp256k1");
const MAX_SCALAR_ATTEMPTS = 64;

/// HKDF-SHA256 to 32 bytes under `label` and `counter`.
export function hkdfExpand32(masterSeedBytes, label, counter) {
  return hkdf(sha256, masterSeedBytes, KDF_SALT, concatBytes(label, Uint8Array.of(counter)), 32);
}

/// Generate a master seed (32 bytes) using the platform CSPRNG.
///
/// Unlike a private key this needs no curve-order check — it is not a
/// scalar. Only all-zero is excluded, and the CSPRNG will not produce it.
export function generateMasterSeed() {
  return bytesToHex(crypto.getRandomValues(new Uint8Array(32)));
}

export function isValidMasterSeed(hex) {
  try {
    const bytes = hexToBytes(normalizeHex(hex));
    return bytes.length === 32 && !bytes.every((byte) => byte === 0);
  } catch {
    return false;
  }
}

/// The secp256k1 private key BYTES for a master seed. Caller wipes.
///
/// This is the value Shor's algorithm recovers from a published public key,
/// so it must not be a route back to the seed — hence an HKDF output rather
/// than the seed itself.
export function ecdsaSecretFromBytes(masterSeedBytes) {
  for (let counter = 0; counter < MAX_SCALAR_ATTEMPTS; counter += 1) {
    // Deterministic rejection sampling, identical to the Rust.
    const candidate = hkdfExpand32(masterSeedBytes, LABEL_SECP256K1, counter);
    if (secp256k1.utils.isValidPrivateKey(candidate)) return candidate;
    candidate.fill(0);
  }
  throw new Error("could not derive a valid secp256k1 key from this master seed");
}

/// The secp256k1 key bytes to actually sign with, for either secret kind.
/// Caller wipes the result; for a private-key vault that is the input copy.
export function signingKeyFromBytes(secretBytes, secretKind) {
  return secretKind === SECRET_MASTER_SEED
    ? ecdsaSecretFromBytes(secretBytes)
    : Uint8Array.from(secretBytes);
}

/// Is this 32-byte hex usable as the given kind of secret?
export function isValidSecret(hex, secretKind) {
  return secretKind === SECRET_MASTER_SEED ? isValidMasterSeed(hex) : isValidPrivateKey(hex);
}

/// The classical public key and address a secret controls under `secretKind`.
///
/// For a master seed this is the DERIVED key, not the seed's own — the seed
/// is not a private key. Used for vault metadata and for the integrity
/// checks, so both agree with what signing will actually produce.
export function classicalIdentityOf(secretHex, secretKind) {
  const bytes = hexToBytes(normalizeHex(secretHex));
  try {
    const signingKey = signingKeyFromBytes(bytes, secretKind);
    try {
      const publicKey = bytesToHex(secp256k1.getPublicKey(signingKey, false));
      return { publicKey, address: deriveAddress(publicKey) };
    } finally {
      signingKey.fill(0);
    }
  } finally {
    bytes.fill(0);
  }
}

/// Refuse to read a secret as a master seed once it has served as a classical
/// private key. That account publishes its public key, Shor turns it back into
/// these same 32 bytes, and every key derived from the "seed" falls with it —
/// the quantum-ready account would be protected by secp256k1 alone.
/// `lookup(address)` returns the chain's `{ next_nonce, balance }`, or null when
/// there is no node to ask. An answer it cannot read is an error, not a pass.
export async function assertFreshSeed(secretHex, vault, lookup) {
  if (!isValidPrivateKey(secretHex)) return;
  const { address } = classicalIdentityOf(secretHex, SECRET_PRIVATE_KEY);
  const held = vaultAccounts(vault).some((account) => account.address === address);
  const seen = await lookup(address);
  if (seen && !(seen.next_nonce >= 1 && seen.balance >= 0)) {
    throw new Error("Could not check this secret against the chain. Try again.");
  }
  if (held || seen?.next_nonce > 1 || seen?.balance > 0) {
    throw new Error(
      `This is the private key of ${address}, not a master seed. Reusing it would make ` +
        "the quantum-ready account unsafe. Create a new wallet and transfer the balance to it."
    );
  }
}

/// Uncompressed (65-byte, 0x04-prefixed) public key hex — the form the chain
/// hashes for addresses and uses for signature verification.
export function derivePublicKey(privateKeyHex) {
  const bytes = hexToBytes(normalizeHex(privateKeyHex));
  return bytesToHex(secp256k1.getPublicKey(bytes, false));
}

/// hkm + first 20 bytes of SHA-256 over the uncompressed public key.
export function deriveAddress(publicKeyHex) {
  const pub = hexToBytes(normalizeHex(publicKeyHex));
  const hash = sha256(pub);
  return ADDRESS_PREFIX + bytesToHex(hash.slice(0, 20));
}

/// Either account type is a payable destination.
///
/// `hkm…` is classical (ECDSA), `hkq…` is hybrid (ECDSA *and* ML-DSA-65 —
/// see lib/hybrid.js). The prefix decides what the OWNER must present to
/// spend, not who may pay in. Mirrors `hybrid::scheme_of` in the node.
export function isValidAddress(value) {
  return /^(hkm|hkq)[0-9a-f]{40}$/i.test(String(value ?? "").trim());
}

// ===== Native signing =====

/// The digest the chain signs: domain prefix + byte length + message.
/// Length is the UTF-8 BYTE length (Rust `str::len()`), not the char count.
export function messageDigest(message) {
  const body = utf8ToBytes(message);
  const prefixed = utf8ToBytes(`${MESSAGE_PREFIX}${body.length}`);
  const combined = new Uint8Array(prefixed.length + body.length);
  combined.set(prefixed, 0);
  combined.set(body, prefixed.length);
  return sha256(combined);
}

/// Sign a message under the native domain. Returns compact r||s hex, low-S
/// normalized — exactly what `pos::verify_message` accepts.
export function signMessage(message, privateKeyHex) {
  const digest = messageDigest(message);
  const signature = secp256k1.sign(digest, hexToBytes(normalizeHex(privateKeyHex)));
  return signature.toCompactHex();
}

/// Sign directly from raw key BYTES. Preferred at runtime: no private-key
/// string is ever materialized (JS strings are immutable and cannot be
/// wiped), so the only copy is a buffer the caller zeroizes immediately.
export function signMessageFromBytes(message, privateKeyBytes) {
  return secp256k1.sign(messageDigest(message), privateKeyBytes).toCompactHex();
}

/// Overwrite a byte buffer in place. Not a guarantee against a determined
/// attacker (the JS engine may still hold copies), but it removes the
/// obvious long-lived one.
export function wipe(bytes) {
  if (bytes && typeof bytes.fill === "function") bytes.fill(0);
}

// ===== Session protection for the unlocked key =====
//
// While unlocked, the key is NOT kept as a plain string. It is held encrypted
// under a per-session AES-GCM key that is generated non-extractable: even
// script running in this page cannot read that key out of WebCrypto. The
// private key is decrypted to a short-lived buffer only for the instant of
// signing, and wiped straight after.
//
// Honest limit: script executing in the page can still *call* the signer.
// This narrows the window and defeats passive scraping of memory/state — it
// is not a substitute for the CSP, and not equal to a hardware signer.

export async function createSessionKey() {
  return subtle().generateKey({ name: "AES-GCM", length: 256 }, false, [
    "encrypt",
    "decrypt",
  ]);
}

export async function protectKey(sessionKey, privateKeyHex) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const raw = hexToBytes(normalizeHex(privateKeyHex));
  try {
    const ciphertext = await subtle().encrypt({ name: "AES-GCM", iv }, sessionKey, raw);
    return { iv, ciphertext };
  } finally {
    wipe(raw);
  }
}

/// Decrypt the protected key, hand the raw bytes to `consumer`, then wipe
/// them. The bytes never escape this function.
export async function withProtectedKey(sessionKey, protectedKey, consumer) {
  const plaintext = new Uint8Array(
    await subtle().decrypt(
      { name: "AES-GCM", iv: protectedKey.iv },
      sessionKey,
      protectedKey.ciphertext
    )
  );
  try {
    return consumer(plaintext);
  } finally {
    wipe(plaintext);
  }
}

export function verifyMessage(message, publicKeyHex, signatureHex) {
  try {
    return secp256k1.verify(
      normalizeHex(signatureHex),
      messageDigest(message),
      hexToBytes(normalizeHex(publicKeyHex))
    );
  } catch {
    return false;
  }
}

// ===== Encrypted vault (AES-256-GCM + PBKDF2) =====

const subtle = () => {
  const c = globalThis.crypto?.subtle;
  if (!c) throw new Error("WebCrypto unavailable — use a secure (https/localhost) context");
  return c;
};

async function deriveVaultKey(password, salt, iterations) {
  const material = await subtle().importKey(
    "raw",
    utf8ToBytes(password),
    "PBKDF2",
    false,
    ["deriveKey"]
  );
  return subtle().deriveKey(
    { name: "PBKDF2", salt, iterations, hash: "SHA-256" },
    material,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"]
  );
}

const b64 = (bytes) => btoa(String.fromCharCode(...new Uint8Array(bytes)));
const unb64 = (text) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0));

/// Encrypt a private key under a password. The result is safe to persist:
/// it reveals nothing without the password.
export async function encryptVault(secretHex, password, options = {}) {
  const secretKind =
    options.secretKind === SECRET_MASTER_SEED ? SECRET_MASTER_SEED : SECRET_PRIVATE_KEY;
  if (!isValidSecret(secretHex, secretKind)) {
    throw new Error(
      secretKind === SECRET_MASTER_SEED ? "Invalid master seed" : "Invalid private key"
    );
  }
  if (!password || password.length < 8) {
    throw new Error("Password must be at least 8 characters");
  }
  const salt = crypto.getRandomValues(new Uint8Array(16));
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const key = await deriveVaultKey(password, salt, PBKDF2_ITERATIONS);
  const ciphertext = await subtle().encrypt(
    { name: "AES-GCM", iv },
    key,
    utf8ToBytes(normalizeHex(secretHex))
  );
  // The classical public key of a master-seed vault is the DERIVED one, not
  // the seed's: the seed is not a private key.
  const { publicKey, address } = classicalIdentityOf(secretHex, secretKind);
  return {
    // Still 1: `version: 2` is how `decryptKeyring` recognises a multi-key
    // KEYRING, so this must not borrow that number. The secret kind is its
    // own field, and its absence means a raw private key.
    version: 1,
    kdf: "PBKDF2-SHA256",
    iterations: PBKDF2_ITERATIONS,
    salt: b64(salt),
    iv: b64(iv),
    ciphertext: b64(ciphertext),
    secretKind,
    // Public metadata only — lets the UI show the address while locked. The
    // ML-DSA key is deliberately NOT stored: it is ~2 KB that the seed
    // already determines, and it is derived on unlock instead.
    address,
    publicKey,
  };
}

/// Decrypt a vault. A wrong password fails AES-GCM authentication and throws.
export async function decryptVault(vault, password) {
  const key = await deriveVaultKey(
    password,
    unb64(vault.salt),
    vault.iterations || PBKDF2_ITERATIONS
  );
  let plaintext;
  try {
    plaintext = await subtle().decrypt(
      { name: "AES-GCM", iv: unb64(vault.iv) },
      key,
      unb64(vault.ciphertext)
    );
  } catch {
    throw new Error("Incorrect password");
  }
  const secretHex = new TextDecoder().decode(plaintext);
  const secretKind = secretKindOf(vault);
  if (!isValidSecret(secretHex, secretKind)) throw new Error("Vault is corrupt");
  // Defence in depth: the decrypted secret must derive to the vault's stated
  // address under its OWN kind, so a tampered `address` or `secretKind`
  // field can never mislead the UI or get the wrong key used for signing.
  if (classicalIdentityOf(secretHex, secretKind).address !== vault.address) {
    throw new Error("Vault integrity check failed");
  }
  return secretHex;
}

// ===== Multi-account keyring (vault v2) =====
//
// A v1 vault holds exactly one key. A keyring holds several, encrypted
// together under one password, with public-only metadata alongside so the UI
// can list accounts while locked. One password and one KDF run for the whole
// set: adding an account must never mean a second thing to remember.
//
// `decryptKeyring` also reads a v1 vault, so an existing single-key install
// keeps working and is upgraded in place the next time it is written.

export const MAX_ACCOUNTS = 20;

const defaultLabel = (index) => `Account ${index + 1}`;

/// Public metadata for one key. Contains nothing secret.
function accountMetadata(secretHex, label, index, secretKind) {
  const { publicKey, address } = classicalIdentityOf(secretHex, secretKind);
  return {
    address,
    publicKey,
    secretKind,
    label: String(label || defaultLabel(index)).slice(0, 40),
  };
}

/// Each account records how its secret is read; absent means a raw key.
export function accountSecretKind(account) {
  return account?.secretKind === SECRET_MASTER_SEED ? SECRET_MASTER_SEED : SECRET_PRIVATE_KEY;
}

/// Encrypt a set of private keys under one password.
export async function encryptKeyring(privateKeys, password, options = {}) {
  const keys = privateKeys.map(normalizeHex);
  if (keys.length === 0) throw new Error("A keyring needs at least one key");
  if (keys.length > MAX_ACCOUNTS) {
    throw new Error(`At most ${MAX_ACCOUNTS} accounts per wallet`);
  }
  // Per account, because a keyring can mix imported private keys with
  // master seeds and the two are read differently.
  const kinds = keys.map((_, i) =>
    (options.secretKinds || [])[i] === SECRET_MASTER_SEED
      ? SECRET_MASTER_SEED
      : SECRET_PRIVATE_KEY
  );
  if (keys.some((key, i) => !isValidSecret(key, kinds[i]))) {
    throw new Error("Invalid private key");
  }
  if (new Set(keys).size !== keys.length) {
    throw new Error("That key is already in this wallet");
  }
  if (!password || password.length < 8) {
    throw new Error("Password must be at least 8 characters");
  }

  const salt = crypto.getRandomValues(new Uint8Array(16));
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const key = await deriveVaultKey(password, salt, PBKDF2_ITERATIONS);
  const ciphertext = await subtle().encrypt(
    { name: "AES-GCM", iv },
    key,
    utf8ToBytes(JSON.stringify(keys))
  );

  const labels = options.labels || [];
  const accounts = keys.map((k, i) => accountMetadata(k, labels[i], i, kinds[i]));
  const activeIndex = Math.min(Math.max(options.activeIndex ?? 0, 0), keys.length - 1);

  return {
    version: 2,
    kdf: "PBKDF2-SHA256",
    iterations: PBKDF2_ITERATIONS,
    salt: b64(salt),
    iv: b64(iv),
    ciphertext: b64(ciphertext),
    accounts,
    activeIndex,
  };
}

/// Decrypt a keyring to its private keys, in account order.
/// Accepts a v1 (single-key) vault and returns a one-element array.
export async function decryptKeyring(vault, password) {
  if (!vault) throw new Error("No wallet on this device");
  if (vault.version !== 2) {
    // Legacy single-key vault: reuse its verified path verbatim.
    return [await decryptVault(vault, password)];
  }

  const key = await deriveVaultKey(
    password,
    unb64(vault.salt),
    vault.iterations || PBKDF2_ITERATIONS
  );
  let plaintext;
  try {
    plaintext = await subtle().decrypt(
      { name: "AES-GCM", iv: unb64(vault.iv) },
      key,
      unb64(vault.ciphertext)
    );
  } catch {
    throw new Error("Incorrect password");
  }

  let keys;
  try {
    keys = JSON.parse(new TextDecoder().decode(plaintext));
  } catch {
    throw new Error("Vault is corrupt");
  }
  if (!Array.isArray(keys) || keys.length === 0) throw new Error("Vault is corrupt");

  // Same defence in depth as v1: the stored public metadata must match what
  // the decrypted keys actually derive to, so tampering with `accounts`
  // cannot make the UI show — or sign for — the wrong address. Each account
  // is checked under its own secret kind.
  const accounts = vault.accounts || [];
  if (accounts.length !== keys.length) throw new Error("Vault integrity check failed");
  keys.forEach((k, i) => {
    const kind = accountSecretKind(accounts[i]);
    if (!isValidSecret(k, kind)) throw new Error("Vault is corrupt");
    if (classicalIdentityOf(k, kind).address !== accounts[i].address) {
      throw new Error("Vault integrity check failed");
    }
  });

  return keys.map(normalizeHex);
}

/// Index of the active account, clamped into range.
export function activeAccountIndex(vault) {
  const count = vault?.accounts?.length ?? 0;
  if (count === 0) return 0;
  return Math.min(Math.max(vault.activeIndex ?? 0, 0), count - 1);
}

/// Read a vault's accounts as public metadata, upgrading a v1 vault's shape
/// on the fly so callers only ever deal with one format.
export function vaultAccounts(vault) {
  if (!vault) return [];
  if (vault.version === 2) return vault.accounts ?? [];
  return [{ address: vault.address, publicKey: vault.publicKey, label: defaultLabel(0) }];
}

// ===== Persistence (ciphertext only) =====

export function loadVault() {
  try {
    const raw = localStorage.getItem(VAULT_KEY);
    return raw ? JSON.parse(raw) : null;
  } catch {
    return null;
  }
}

export function saveVault(vault) {
  localStorage.setItem(VAULT_KEY, JSON.stringify(vault));
}

export function clearVault() {
  localStorage.removeItem(VAULT_KEY);
}

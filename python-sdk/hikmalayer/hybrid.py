"""
Hybrid (quantum-ready) accounts.

Mirrors `sdk/src/hybrid.js`, `src/consensus/kdf.rs` and
`src/consensus/pq.rs`. A hybrid account is authorised by TWO signatures over
the same message — secp256k1 ECDSA and ML-DSA-65 (FIPS 204) — and both must
verify. An attacker therefore has to break both schemes to forge one
transaction.

    hkm…  classical  secret = ECDSA key
                     address = SHA256(secp_pub)[:20]
    hkq…  hybrid     secret = master seed; both keys derived from it
                     address = SHA256(domain ‖ secp_pub ‖ mldsa_pub)[:20]

The hybrid address commits to BOTH public keys. That is what stops an
attacker who broke secp256k1 from presenting the victim's classical key
alongside an ML-DSA key of their own: substituting either key names a
different account.


KEY INDEPENDENCE
----------------
Two signatures only help if the two KEYS are independent. If the ML-DSA key
can be computed from the secp256k1 key — which every transaction publishes —
then Shor's algorithm yields both, both signatures verify, and the second
scheme has added nothing.

A hybrid account's secret is therefore a MASTER SEED that is not any
scheme's private key, and each key is a separate HKDF-SHA256 (RFC 5869)
label over it:

    master seed ─┬── HKDF "…/secp256k1" ──> ECDSA key (published, breakable)
                 └── HKDF "…/ml-dsa-65" ──> ML-DSA seed xi

The first version of this scheme used the secret directly as the ECDSA key
and hashed it for xi, so one break gave both; see finding 14 in
docs/security_assessment.md. Never use one 32-byte value as both a classical
private key and a master seed — that reintroduces the same problem.


WHAT THIS MODULE DOES NOT DO
----------------------------
It derives hybrid addresses and verifies hybrid signatures. It does not
sign for them.

Signing requires FIPS 204's `rnd` parameter to be supplied by the caller.
The chain pins it to SHA256(domain ‖ seed ‖ message) so that signatures are
reproducible and a broken RNG on the user's machine cannot leak the key —
`fips204::try_sign_with_seed` in Rust, `extraEntropy` in @noble/post-quantum.

No Python ML-DSA implementation exposes that parameter:

  * pyca/cryptography      sign(data, context) and sign_mu(mu) — no rnd
  * dilithium-py           author states it is educational and not
                           constant-time, so unsuitable for secret material
  * pqcrypto               0.4.0 accepted a tampered ML-DSA-65 message as
                           valid; a signature library cannot have that bug
  * liboqs-python          upstream documents it as prototypical

Signing with hedged randomness would produce valid signatures the chain
accepts, but they would not be byte-identical to the CLI, and Python would
be the one client whose signatures depend on the local RNG. That asymmetry
is invisible in the API and only shows up when someone's entropy is poor,
so this module does not offer it.

To sign for a hybrid account, use the JavaScript SDK or `hikma-wallet`.
"""

import hashlib
import hmac
import re
from typing import Optional

from ecdsa import SECP256k1, VerifyingKey
from ecdsa.ellipticcurve import Point

from .signer import derive_public_key, normalise_hex

# ── constants ────────────────────────────────────────────────────────────

HYBRID_ADDRESS_PREFIX = "hkq"

# ML-DSA-65 sizes, in bytes. Honest cost: ~5.3 KB of key and signature
# material per hybrid transaction, against ~130 bytes classical.
PQ_PUBLIC_KEY_LEN = 1952
PQ_SIGNATURE_LEN = 3309

# Domain separators. Each keeps one set of 32 bytes from keying two
# different things — the reuse that turns one break into two.
PQ_SIGN_DOMAIN = b"hikmalayer-pq-sign-v1"
HYBRID_ADDRESS_DOMAIN = b"hikmalayer-hybrid-address-v1"

# HKDF salt and labels for hybrid key derivation. Public values — all the
# secrecy is in the master seed. These must match src/consensus/kdf.rs byte
# for byte, or every address computed here is wrong.
KDF_SALT = b"hikmalayer-hybrid-kdf-v2"
LABEL_SECP256K1 = b"hikmalayer-hybrid-v2/secp256k1"
LABEL_ML_DSA = b"hikmalayer-hybrid-v2/ml-dsa-65"

# Counter values tried before giving up on a valid scalar. Each fails with
# probability under 2^-128, so one is always enough in practice.
MAX_SCALAR_ATTEMPTS = 64

# FIPS 204's application context string. Names the chain, so an ML-DSA
# signature made for Hikmalayer cannot be lifted into another protocol.
PQ_CONTEXT = b"hikmalayer"

# The secp256k1 group order, for the rejection sampling above.
_SECP256K1_ORDER = SECP256k1.order

_HYBRID_ADDRESS_RE = re.compile(r"^hkq[0-9a-f]{40}$")
_CANONICAL_PUB_RE = re.compile(r"^04[0-9a-f]{128}$")
_LOWER_HEX_RE = re.compile(r"^[0-9a-f]+$")


class HybridSigningUnavailable(NotImplementedError):
    """
    Raised when hybrid signing is attempted from Python.

    Carries the reason rather than failing opaquely — see the module
    docstring for why no Python ML-DSA implementation is suitable.
    """

    def __init__(self, message: Optional[str] = None):
        super().__init__(message or (
            "Hybrid signing is not available in the Python SDK. Signing a "
            "hybrid (hkq) account needs FIPS 204's rnd parameter, which the "
            "chain pins to a derived value so signatures do not depend on "
            "the local RNG. No Python ML-DSA library exposes it. Use the "
            "JavaScript SDK or `hikma-wallet` to sign; this SDK derives "
            "hybrid addresses and verifies hybrid signatures."
        ))


# ── ML-DSA availability ──────────────────────────────────────────────────

def _mldsa():
    """
    The ML-DSA-65 implementation, or None.

    pyca/cryptography gained ML-DSA in version 46. Verification needs no
    secret material, so its lack of an rnd parameter does not matter here.
    """
    try:
        from cryptography.hazmat.primitives.asymmetric import mldsa
        return mldsa
    except ImportError:
        return None


def pq_available() -> bool:
    """
    True if this environment can derive and verify post-quantum keys.

    Callers that must handle hkq accounts should check this at startup
    rather than discovering it at the first verification.
    """
    return _mldsa() is not None


def _require_mldsa():
    mldsa = _mldsa()
    if mldsa is None:
        raise RuntimeError(
            "Post-quantum support needs `cryptography` 46 or later with "
            "ML-DSA. Install it with: pip install 'cryptography>=46'"
        )
    return mldsa


# ── seed and key derivation ──────────────────────────────────────────────
#
# A hybrid account's secret is a MASTER SEED, not a private key, and each
# scheme's key is a separate HKDF-SHA256 (RFC 5869) label over it. The
# reason is in the module docstring: deriving the ML-DSA key from the
# secp256k1 key meant one Shor run yielded both, and the post-quantum half
# protected nothing.

def _master_seed_bytes(master_seed_hex: str) -> bytes:
    raw = bytes.fromhex(normalise_hex(master_seed_hex))
    if len(raw) != 32:
        raise ValueError("Master seed must be 32 bytes")
    if not any(raw):
        raise ValueError("Master seed must not be all zero")
    return raw


def hkdf_sha256(salt: bytes, ikm: bytes, info: bytes, length: int = 32) -> bytes:
    """
    HKDF-SHA256 (RFC 5869): extract-then-expand.

    Written out rather than pulled from a dependency so this module needs
    nothing beyond hashlib and hmac. That is a deliberate trade and it is
    worth being explicit about the risk: hand-rolled key derivation is
    exactly the kind of code that looks right and is subtly wrong.

    So it is the full construction with a real ``length`` parameter, not a
    single-block special case, and it is checked against RFC 5869's own test
    vectors in ``tests/test_hybrid.py``. The earlier version computed one
    block and ignored the requested length, which was correct for the
    32-byte outputs it was used for but would have silently truncated any
    future caller asking for more.
    """
    if length < 1 or length > 255 * hashlib.sha256().digest_size:
        raise ValueError("HKDF output length is out of range")
    # Extract. RFC 5869 §2.2: a zero-length salt is HashLen zero bytes.
    prk = hmac.new(salt or bytes(hashlib.sha256().digest_size), ikm, hashlib.sha256).digest()
    # Expand. RFC 5869 §2.3: T(n) = HMAC(PRK, T(n-1) ‖ info ‖ n).
    okm = b""
    block = b""
    counter = 1
    while len(okm) < length:
        block = hmac.new(prk, block + info + bytes([counter]), hashlib.sha256).digest()
        okm += block
        counter += 1
    return okm[:length]


def _expand(master_seed: bytes, label: bytes, counter: int) -> bytes:
    """32 bytes for one purpose, under this chain's salt."""
    return hkdf_sha256(KDF_SALT, master_seed, label + bytes([counter]), 32)


def derive_ecdsa_secret(master_seed_hex: str) -> str:
    """
    The account's secp256k1 private key, as lower-case hex.

    Derived, never the backup: this is the value Shor's algorithm recovers
    from a published public key, and it must not be a route back to the
    master seed or to the ML-DSA seed.
    """
    master_seed = _master_seed_bytes(master_seed_hex)
    for counter in range(MAX_SCALAR_ATTEMPTS):
        # Deterministic rejection sampling, identical to the Rust: 32
        # uniform bytes are a valid scalar unless zero or >= the order.
        candidate = _expand(master_seed, LABEL_SECP256K1, counter)
        value = int.from_bytes(candidate, "big")
        if 0 < value < _SECP256K1_ORDER:
            return candidate.hex()
    raise ValueError("Could not derive a valid secp256k1 key from this master seed")


def derive_pq_seed(master_seed_hex: str) -> bytes:
    """The ML-DSA seed (FIPS 204's xi) for an account's master seed."""
    return _expand(_master_seed_bytes(master_seed_hex), LABEL_ML_DSA, 0)


def derive_pq_public_key(master_seed_hex: str) -> str:
    """The account's ML-DSA-65 public key, as lower-case hex."""
    mldsa = _require_mldsa()
    seed = derive_pq_seed(master_seed_hex)
    private = mldsa.MLDSA65PrivateKey.from_seed_bytes(seed)
    return private.public_key().public_bytes_raw().hex()


# ── validation ───────────────────────────────────────────────────────────

def is_valid_pq_public_key(value: str) -> bool:
    """True if the value is 1952 bytes of hex."""
    try:
        return len(bytes.fromhex(normalise_hex(value))) == PQ_PUBLIC_KEY_LEN
    except (ValueError, TypeError):
        return False


def is_canonical_public_key(value: str) -> bool:
    """
    A public key's ONE canonical spelling: uncompressed, 65 bytes,
    04-prefixed, lower-case hex.

    secp256k1 accepts a 33-byte compressed encoding of the same key, and
    hex accepts upper case. Both hash to the same address and verify the
    same signatures, so allowing them would give one authorised
    transaction more than one valid on-wire form — and therefore more than
    one transaction id. The node rejects them; mirrors
    `pos::canonical_public_key`.
    """
    text = str(value or "").strip()
    if not _CANONICAL_PUB_RE.match(text):
        return False
    try:
        # Reject a well-formed string that is not actually on the curve.
        VerifyingKey.from_string(bytes.fromhex(text[2:]), curve=SECP256k1)
        return True
    except Exception:
        return False


def is_canonical_pq_public_key(value: str) -> bool:
    """The same rule for an ML-DSA key: lower-case hex, exact length."""
    text = str(value or "").strip()
    return bool(_LOWER_HEX_RE.match(text)) and is_valid_pq_public_key(text)


def is_hybrid_address(value: str) -> bool:
    """True if the value is a well-formed hkq address."""
    return bool(_HYBRID_ADDRESS_RE.match(str(value or "").strip()))


# ── address derivation ───────────────────────────────────────────────────

def derive_hybrid_address(public_key_hex: str, pq_public_key_hex: str) -> str:
    """
    Derive a hybrid address from both public keys.

    Canonical forms only — and a malformed point is rejected on the way, so
    it can never reach the hash and become an address nobody could ever
    sign for.
    """
    public_key = str(public_key_hex or "").strip()
    pq_public_key = str(pq_public_key_hex or "").strip()

    if not is_canonical_public_key(public_key):
        raise ValueError(
            "classical public key must be the canonical uncompressed form "
            "(04 + 128 lower-case hex)"
        )
    if not is_canonical_pq_public_key(pq_public_key):
        raise ValueError(
            "post-quantum public key must be 1952 bytes of lower-case hex"
        )

    digest = hashlib.sha256(
        HYBRID_ADDRESS_DOMAIN
        + bytes.fromhex(public_key)
        + bytes.fromhex(pq_public_key)
    ).digest()
    return HYBRID_ADDRESS_PREFIX + digest[:20].hex()


def derive_hybrid_identity(master_seed_hex: str) -> dict:
    """
    Everything a hybrid account is, from its master seed.

        {"address": "hkq…", "public_key": "04…", "pq_public_key": "…"}

    Note what this is *not*: ``public_key`` is not ``derive_public_key`` of
    the seed. The seed is not an ECDSA key — that is the point — so the
    classical key is derived first.
    """
    public_key = derive_public_key(derive_ecdsa_secret(master_seed_hex))
    pq_public_key = derive_pq_public_key(master_seed_hex)
    return {
        "address": derive_hybrid_address(public_key, pq_public_key),
        "public_key": public_key,
        "pq_public_key": pq_public_key,
    }


# ── verification ─────────────────────────────────────────────────────────

def pq_verify_message(message: str, pq_public_key_hex: str,
                      pq_signature_hex: str) -> bool:
    """
    Verify an ML-DSA signature. Returns False for malformed input rather
    than raising, so a caller cannot mistake "could not check" for "valid".
    """
    mldsa = _mldsa()
    if mldsa is None:
        raise RuntimeError(
            "Post-quantum verification needs `cryptography` 46 or later. "
            "Refusing to return False, which would read as 'invalid "
            "signature' rather than 'could not check'."
        )
    try:
        public_key = bytes.fromhex(normalise_hex(pq_public_key_hex))
        signature = bytes.fromhex(normalise_hex(pq_signature_hex))
        if len(public_key) != PQ_PUBLIC_KEY_LEN:
            return False
        if len(signature) != PQ_SIGNATURE_LEN:
            return False

        verifier = mldsa.MLDSA65PublicKey.from_public_bytes(public_key)
        verifier.verify(signature, message.encode("utf-8"), context=PQ_CONTEXT)
        return True
    except Exception:
        return False


def verify_hybrid(message: str, address: str, public_key_hex: str,
                  signature_hex: str, pq_public_key_hex: str,
                  pq_signature_hex: str) -> bool:
    """
    Verify a hybrid transaction, in full. All three must hold:

      1. the address is the one both public keys derive to
      2. the ECDSA signature verifies
      3. the ML-DSA signature verifies

    Checking the address first is what makes the pair binding: without it,
    an attacker who broke secp256k1 could pair the victim's classical key
    with an ML-DSA key of their own and both signatures would verify.
    """
    from .signer import verify_message

    try:
        expected = derive_hybrid_address(public_key_hex, pq_public_key_hex)
    except ValueError:
        return False

    if expected != str(address or "").strip():
        return False
    if not verify_message(message, signature_hex, public_key_hex):
        return False
    return pq_verify_message(message, pq_public_key_hex, pq_signature_hex)


# ── signing: deliberately unavailable ────────────────────────────────────

def pq_sign_message(message: str, master_seed_hex: str) -> str:
    """Not available in Python — see the module docstring."""
    raise HybridSigningUnavailable()


def sign_hybrid(message: str, master_seed_hex: str) -> dict:
    """Not available in Python — see the module docstring."""
    raise HybridSigningUnavailable()

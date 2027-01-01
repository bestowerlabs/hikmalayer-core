// Wallet secret handling — the code that holds users' actual keys.
//
// WHY THIS FILE EXISTS
// --------------------
// It did not, until a security audit pointed that out. Finding 15
// (docs/security_assessment.md) was fixed across wallet.js, useSigner.jsx,
// background.js and popup.js with **no automated test of any kind**: the
// dashboard and extension had no test suite. So the fix for a High-severity
// key-handling flaw rested entirely on someone having read it carefully.
//
// That is the same position the original flaw was in. Finding 14 sat behind
// forty passing tests because every one of them modelled a convenient
// attacker; this code had no tests at all. Neither is a defensible place for
// the component that stores a user's master seed.
//
// WHAT IT GUARDS
// --------------
// The distinction a wallet vault has to keep straight, and cannot recover
// from getting wrong:
//
//   secretKind "private-key"   the 32 bytes ARE the secp256k1 key
//   secretKind "master-seed"   the 32 bytes are a seed; every key is an
//                              HKDF label over it, and the seed is never
//                              used as a key itself
//
// Confusing them is finding 15. A classical account publishes its public key
// when it spends, so if that same value were also a master seed, recovering
// it with Shor's algorithm would yield the ML-DSA key too and the
// quantum-ready account would fall with the classical one.
//
// These tests need no DOM. They avoid loadVault/saveVault (localStorage) and
// exercise the cryptographic layer directly.

import { test, describe } from "node:test";
import assert from "node:assert/strict";

import {
  MAX_ACCOUNTS,
  SECRET_MASTER_SEED,
  SECRET_PRIVATE_KEY,
  accountSecretKind,
  assertFreshSeed,
  classicalIdentityOf,
  decryptKeyring,
  decryptVault,
  derivePublicKey,
  ecdsaSecretFromBytes,
  encryptKeyring,
  encryptVault,
  generateMasterSeed,
  generatePrivateKey,
  isValidMasterSeed,
  isValidPrivateKey,
  isValidSecret,
  secretKindOf,
  signMessageFromBytes,
  signingKeyFromBytes,
  supportsHybrid,
  verifyMessage,
} from "../src/lib/wallet.js";
import {
  derivePqPublicKey,
  deriveHybridIdentity,
  signHybridFromBytes,
  verifyHybrid,
} from "../src/lib/hybrid.js";
import { hexToBytes } from "@noble/hashes/utils";

// A deliberately awkward seed: as a raw integer this is ABOVE the secp256k1
// group order, so it is not a valid private key. It is a perfectly good
// master seed, and anything that rejects it is still treating seeds as
// scalars.
const SEED_ABOVE_ORDER = "f".repeat(64);
const SEED = "80f91adc283392febbfc86b7327c055b8559373459040e07e78640e3ac592517";
const PASSWORD = "correct horse battery";

describe("secret kinds", () => {
  test("a master seed is not the account's ECDSA key", () => {
    // The whole of finding 14, restated at the wallet layer.
    const derived = classicalIdentityOf(SEED, SECRET_MASTER_SEED);
    const asKey = classicalIdentityOf(SEED, SECRET_PRIVATE_KEY);
    assert.notEqual(derived.publicKey, asKey.publicKey);
    assert.notEqual(derived.address, asKey.address);
    // And the derived key is reproducible from the documented derivation.
    assert.equal(derived.publicKey, derivePublicKey(
      Buffer.from(ecdsaSecretFromBytes(hexToBytes(SEED))).toString("hex")
    ));
  });

  test("signing material is resolved per kind", () => {
    const seedBytes = hexToBytes(SEED);
    const asSeed = signingKeyFromBytes(seedBytes, SECRET_MASTER_SEED);
    const asKey = signingKeyFromBytes(seedBytes, SECRET_PRIVATE_KEY);
    assert.notDeepEqual(asSeed, asKey);
    // The private-key reading is the bytes themselves, but a COPY — the
    // caller wipes what it gets back, and wiping the input would destroy a
    // secret the caller still owns.
    assert.deepEqual(Buffer.from(asKey), Buffer.from(seedBytes));
    assert.notEqual(asKey, seedBytes);
    asKey.fill(0);
    assert.notDeepEqual(Buffer.from(seedBytes), Buffer.alloc(32));
  });

  test("a seed above the group order is a valid seed and an invalid key", () => {
    assert.ok(isValidMasterSeed(SEED_ABOVE_ORDER));
    assert.ok(!isValidPrivateKey(SEED_ABOVE_ORDER));
    assert.ok(isValidSecret(SEED_ABOVE_ORDER, SECRET_MASTER_SEED));
    assert.ok(!isValidSecret(SEED_ABOVE_ORDER, SECRET_PRIVATE_KEY));
    // It must still produce a usable account.
    const id = deriveHybridIdentity(SEED_ABOVE_ORDER);
    assert.ok(id.address.startsWith("hkq"));
  });

  test("all-zero is refused as a seed", () => {
    assert.ok(!isValidMasterSeed("00".repeat(32)));
  });

  test("a vault with no secretKind is read as a raw private key", () => {
    // Back-compatibility: vaults written before kinds existed hold a key.
    assert.equal(secretKindOf({}), SECRET_PRIVATE_KEY);
    assert.equal(secretKindOf(undefined), SECRET_PRIVATE_KEY);
    assert.equal(secretKindOf({ secretKind: "nonsense" }), SECRET_PRIVATE_KEY);
    assert.equal(secretKindOf({ secretKind: SECRET_MASTER_SEED }), SECRET_MASTER_SEED);
  });

  test("only a master-seed vault can offer a quantum-ready account", () => {
    // The gate that stops finding 15 recurring through the UI: an imported
    // private key is already a published ECDSA secret, so deriving an
    // ML-DSA key from it would protect nothing.
    assert.ok(supportsHybrid({ secretKind: SECRET_MASTER_SEED }));
    assert.ok(!supportsHybrid({ secretKind: SECRET_PRIVATE_KEY }));
    assert.ok(!supportsHybrid({}));
    assert.ok(!supportsHybrid(null));
  });
});

describe("vault round-trip and integrity", () => {
  for (const [kind, secret] of [
    [SECRET_PRIVATE_KEY, SEED],
    [SECRET_MASTER_SEED, SEED],
    [SECRET_MASTER_SEED, SEED_ABOVE_ORDER],
  ]) {
    test(`${kind} vault encrypts, decrypts and records its kind (${secret.slice(0, 6)}…)`, async () => {
      const vault = await encryptVault(secret, PASSWORD, { secretKind: kind });
      assert.equal(vault.secretKind, kind);
      // v1: `version: 2` means a KEYRING, so a single vault must not use it.
      assert.equal(vault.version, 1);
      assert.equal(vault.address, classicalIdentityOf(secret, kind).address);
      assert.equal(await decryptVault(vault, PASSWORD), secret);
    });
  }

  test("a wrong password fails authentication", async () => {
    const vault = await encryptVault(SEED, PASSWORD, { secretKind: SECRET_MASTER_SEED });
    await assert.rejects(() => decryptVault(vault, "wrong"), /Incorrect password/);
  });

  test("a tampered address is refused", async () => {
    const vault = await encryptVault(SEED, PASSWORD, { secretKind: SECRET_MASTER_SEED });
    vault.address = "hkm" + "0".repeat(40);
    await assert.rejects(() => decryptVault(vault, PASSWORD), /integrity/i);
  });

  test("a tampered secretKind is refused", async () => {
    // The adversarial case for finding 15. Flipping the kind would make the
    // wallet sign with the wrong key — a master-seed vault relabelled as a
    // private key would sign with the SEED, publishing it. The integrity
    // check validates the address against the derivation for the stated
    // kind, so the two can never disagree silently.
    const vault = await encryptVault(SEED, PASSWORD, { secretKind: SECRET_MASTER_SEED });
    vault.secretKind = SECRET_PRIVATE_KEY;
    await assert.rejects(() => decryptVault(vault, PASSWORD), /integrity/i);

    const other = await encryptVault(SEED, PASSWORD, { secretKind: SECRET_PRIVATE_KEY });
    other.secretKind = SECRET_MASTER_SEED;
    await assert.rejects(() => decryptVault(other, PASSWORD), /integrity/i);
  });

  test("a seed cannot be stored as a private key when it is not one", async () => {
    await assert.rejects(
      () => encryptVault(SEED_ABOVE_ORDER, PASSWORD, { secretKind: SECRET_PRIVATE_KEY }),
      /Invalid private key/
    );
  });

  test("a short password is refused", async () => {
    await assert.rejects(() => encryptVault(SEED, "short", {}), /at least 8/);
  });
});

describe("keyring with mixed secret kinds", () => {
  const keyA = "11".repeat(32);
  const keyB = "22".repeat(32);

  test("each account keeps its own kind through a round-trip", async () => {
    const kinds = [SECRET_PRIVATE_KEY, SECRET_MASTER_SEED];
    const vault = await encryptKeyring([keyA, keyB], PASSWORD, { secretKinds: kinds });
    assert.equal(vault.version, 2);
    assert.deepEqual(vault.accounts.map(accountSecretKind), kinds);
    // Each account's stored address must match its own derivation.
    assert.equal(vault.accounts[0].address, classicalIdentityOf(keyA, SECRET_PRIVATE_KEY).address);
    assert.equal(vault.accounts[1].address, classicalIdentityOf(keyB, SECRET_MASTER_SEED).address);
    assert.deepEqual(await decryptKeyring(vault, PASSWORD), [keyA, keyB]);
  });

  test("the two readings of one secret are different accounts", () => {
    // They are different accounts with unrelated keys. Nobody can rely on
    // one being recoverable from the other, which is the property finding
    // 14 restored.
    const asKey = classicalIdentityOf(keyA, SECRET_PRIVATE_KEY);
    const asSeed = classicalIdentityOf(keyA, SECRET_MASTER_SEED);
    assert.notEqual(asKey.address, asSeed.address);
    assert.notEqual(asKey.publicKey, asSeed.publicKey);
  });

  test("one secret cannot be held under both kinds at once", async () => {
    // Discovered by writing this suite: the duplicate check is by VALUE, so
    // it refuses the same 32 bytes even when the two entries would be
    // different accounts because their kinds differ.
    //
    // That is exactly the right behaviour and it is worth a test of its own,
    // because it is finding 15 blocked at the storage layer rather than in
    // the UI. A wallet holding one value as both a published classical key
    // and a master seed re-creates the break: spending from the classical
    // account publishes the value, and Shor's algorithm then yields the
    // hybrid account's ML-DSA key. The keyring will not store that shape.
    await assert.rejects(
      () =>
        encryptKeyring([keyA, keyA], PASSWORD, {
          secretKinds: [SECRET_PRIVATE_KEY, SECRET_MASTER_SEED],
        }),
      /already in this wallet/
    );
  });

  test("dropping an account preserves the survivors' kinds", async () => {
    // The bug this guards: re-encrypting without restating the kinds
    // relabelled every master-seed account as a private key, and the next
    // unlock then failed its integrity check — a wallet that would not open.
    const kinds = [SECRET_MASTER_SEED, SECRET_PRIVATE_KEY, SECRET_MASTER_SEED];
    const keys = [keyA, keyB, "33".repeat(32)];
    const vault = await encryptKeyring(keys, PASSWORD, { secretKinds: kinds });

    const keptKeys = keys.filter((_, i) => i !== 1);
    const keptKinds = kinds.filter((_, i) => i !== 1);
    const next = await encryptKeyring(keptKeys, PASSWORD, { secretKinds: keptKinds });
    assert.deepEqual(next.accounts.map(accountSecretKind), keptKinds);
    assert.deepEqual(await decryptKeyring(next, PASSWORD), keptKeys);
  });

  test("a tampered account kind is refused", async () => {
    const vault = await encryptKeyring([keyA], PASSWORD, {
      secretKinds: [SECRET_MASTER_SEED],
    });
    vault.accounts[0].secretKind = SECRET_PRIVATE_KEY;
    await assert.rejects(() => decryptKeyring(vault, PASSWORD), /integrity|corrupt/i);
  });

  test("a legacy single-key vault still opens, as a private key", async () => {
    const legacy = await encryptVault(keyA, PASSWORD, {});
    delete legacy.secretKind;
    assert.deepEqual(await decryptKeyring(legacy, PASSWORD), [keyA]);
  });

  test("duplicate keys and over-long keyrings are refused", async () => {
    await assert.rejects(() => encryptKeyring([keyA, keyA], PASSWORD, {}), /already in this wallet/);
    const many = Array.from({ length: MAX_ACCOUNTS + 1 }, (_, i) =>
      i.toString(16).padStart(2, "0").repeat(32)
    );
    await assert.rejects(() => encryptKeyring(many, PASSWORD, {}), /At most/);
  });
});

describe("the wallet signs with the key the account actually has", () => {
  test("a classical signature from a master-seed vault verifies against the DERIVED key", () => {
    // Signing with the seed would produce a signature under a key the
    // account does not own; the node would refuse it, and the user would
    // see an unexplained rejection.
    const seedBytes = hexToBytes(SEED);
    const signingKey = signingKeyFromBytes(seedBytes, SECRET_MASTER_SEED);
    const signature = signMessageFromBytes("pay alice 10", signingKey);
    const { publicKey } = classicalIdentityOf(SEED, SECRET_MASTER_SEED);
    assert.ok(verifyMessage("pay alice 10", publicKey, signature));
    // And NOT against the seed read as a key.
    assert.ok(
      !verifyMessage("pay alice 10", classicalIdentityOf(SEED, SECRET_PRIVATE_KEY).publicKey, signature)
    );
  });

  test("a hybrid signature verifies against the account's own two keys", () => {
    const id = deriveHybridIdentity(SEED);
    const both = signHybridFromBytes("drain", hexToBytes(SEED));
    assert.ok(
      verifyHybrid(id.address, "drain", id.publicKey, id.pqPublicKey, both.signature, both.pqSignature)
    );
  });

  test("a private key that was ever in use is refused as a master seed", async () => {
    const key = generatePrivateKey();
    const { address } = classicalIdentityOf(key, SECRET_PRIVATE_KEY);
    const chain = (next_nonce, balance) => async () => ({ next_nonce, balance });
    const unseen = chain(1, 0);
    const vault = await encryptKeyring([key], PASSWORD, { secretKinds: [SECRET_PRIVATE_KEY] });
    // Held on this device, or known to the chain: either is enough.
    await assert.rejects(assertFreshSeed(key, vault, unseen), /not a master seed/);
    await assert.rejects(assertFreshSeed(key, vault, async () => null), /not a master seed/);
    await assert.rejects(assertFreshSeed(key, null, chain(2, 0)), new RegExp(address));
    await assert.rejects(assertFreshSeed(key, null, chain(1, 5)), /not a master seed/);
    // An answer that cannot be read must stop the import, not wave it through.
    await assert.rejects(assertFreshSeed(key, null, async () => ({ data: {} })), /Could not check/);
    // A genuine seed restores normally, even over its own existing vault.
    const seed = generateMasterSeed();
    const own = await encryptKeyring([seed], PASSWORD, { secretKinds: [SECRET_MASTER_SEED] });
    await assertFreshSeed(seed, own, unseen);
  });

  test("a recovered classical key does not reach the post-quantum half", () => {
    // Finding 14 as a wallet-level assertion: what Shor's algorithm yields
    // must not regenerate the account.
    const victim = deriveHybridIdentity(SEED);
    const recovered = Buffer.from(ecdsaSecretFromBytes(hexToBytes(SEED))).toString("hex");
    assert.equal(derivePublicKey(recovered), victim.publicKey, "not a real recovery");
    assert.notEqual(derivePqPublicKey(recovered), victim.pqPublicKey);
    assert.notEqual(deriveHybridIdentity(recovered).address, victim.address);
  });
});

describe("generated secrets", () => {
  test("a master seed is 32 bytes, distinct each time, and need not be a scalar", () => {
    const seeds = new Set(Array.from({ length: 32 }, () => generateMasterSeed()));
    assert.equal(seeds.size, 32);
    for (const seed of seeds) {
      assert.equal(seed.length, 64);
      assert.ok(isValidMasterSeed(seed));
    }
  });

  test("a generated private key is a valid scalar", () => {
    for (let i = 0; i < 16; i += 1) {
      assert.ok(isValidPrivateKey(generatePrivateKey()));
    }
  });
});

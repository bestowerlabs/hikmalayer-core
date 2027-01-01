//! Offline wallet and validator signing tool.
//!
//! Keys generated here never touch a node: block proposals and account
//! operations are signed locally and only the signatures are submitted.
//!
//! Every command takes one 32-byte secret. With `HIKMALAYER_HYBRID=1` that
//! secret is read as a **hybrid master seed** and every key is derived from
//! it; without it the secret is read as a **classical secp256k1 private
//! key**. These are two different accounts — see `keygen`, which generates a
//! separate secret for each and explains why sharing one is unsafe.
//!
//! Usage:
//!   hikma-wallet keygen
//!   hikma-wallet address <public_key_hex>
//!   hikma-wallet sign-block <block_hash_hex> <private_key_hex>
//!   hikma-wallet vrf-prove <slot_input> <private_key_hex>
//!   hikma-wallet migrate <amount> <nonce> <classical_private_key_hex> [<master_seed_hex>]
//!   hikma-wallet sign-transfer <from> <to> <amount> <nonce> <private_key_hex>
//!   hikma-wallet sign-stake <address> <amount> <nonce> <private_key_hex>
//!   hikma-wallet sign-withdraw <address> <amount> <nonce> <private_key_hex>
//!   hikma-wallet sign-vest <from> <to> <amount> <cliff_blocks> <duration_blocks> <nonce> <private_key_hex>
//!   hikma-wallet sign-token-create <symbol> <name> <decimals> <initial_supply> <nonce> <private_key_hex>
//!   hikma-wallet sign-token-transfer <token_id> <to> <amount> <nonce> <private_key_hex>
//!   hikma-wallet sign-token-burn <token_id> <amount> <nonce> <private_key_hex>
//!   hikma-wallet sign-amm-add <token_id> <amount_hkm> <amount_token> <min_shares> <nonce> <private_key_hex>
//!   hikma-wallet sign-amm-remove <token_id> <shares> <min_hkm> <min_token> <nonce> <private_key_hex>
//!   hikma-wallet sign-amm-swap <token_id> <hkm_to_token> <amount_in> <min_out> <nonce> <private_key_hex>
//!   hikma-wallet sign-credential <id> <subject> <data_hash> <revoke> <nonce> <private_key_hex>

use hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
use hikmalayer::blockchain::transaction::{CredentialAction, Transaction};
use hikmalayer::consensus::hybrid::{AccountScheme, SigningKeys};
use hikmalayer::consensus::pos;
use rand::RngCore;
use secp256k1::SecretKey;

fn generate_private_key() -> String {
    let mut rng = rand::rng();
    loop {
        let mut bytes = [0u8; 32];
        rng.fill_bytes(&mut bytes);
        if SecretKey::from_slice(&bytes).is_ok() {
            return hex::encode(bytes);
        }
    }
}

/// Generate a classical account and a quantum-ready account.
///
/// **Two separate secrets, deliberately.** It is tempting to print one
/// 32-byte value and show both accounts derived from it — one thing to back
/// up. That is unsafe. A classical account publishes its secp256k1 public
/// key, and that key *is* the secret; an adversary running Shor's algorithm
/// recovers those 32 bytes. If the same 32 bytes were also a hybrid master
/// seed, recovering them would hand over the hybrid account's ML-DSA key as
/// well, and the hybrid account would fall with the classical one.
///
/// So: the classical private key and the hybrid master seed are independent
/// random values. Back up both, or pick one scheme and keep only its secret.
fn keygen() -> Result<(), String> {
    let private_key = generate_private_key();
    let classical = SigningKeys::classical(&private_key)?;

    let master_seed = generate_private_key();
    let hybrid_keys = SigningKeys::hybrid(&master_seed)?;

    println!("Classical account (hkm…) — one secp256k1 signature authorizes it.");
    println!("private_key:     {}", private_key);
    println!("public_key:      {}", classical.public_key);
    println!("vrf_public_key:  {}", classical.vrf_public_key);
    println!("address:         {}", classical.address);
    println!();
    println!("Quantum-ready account (hkq…) — secp256k1 AND ML-DSA-65 both required.");
    println!("master_seed:     {}", master_seed);
    println!("public_key:      {}", hybrid_keys.public_key);
    println!("vrf_public_key:  {}", hybrid_keys.vrf_public_key);
    println!(
        "pq_public_key:   {}",
        hybrid_keys.pq_public_key.clone().unwrap_or_default()
    );
    println!("hybrid_address:  {}", hybrid_keys.address);
    println!();
    println!("Keep both secrets offline; only public keys and addresses are shared.");
    println!("The master seed is NOT a secp256k1 private key — every key above is");
    println!("derived from it under its own HKDF label, so recovering the secp256k1");
    println!("key does not reveal the ML-DSA key. Do not reuse one secret as both a");
    println!("private key and a master seed: that is exactly what breaks the scheme.");
    println!("Sign for the hkq account with HIKMALAYER_HYBRID=1.");
    Ok(())
}

/// Show the account a secret controls under each reading.
///
/// A secret is 32 bytes either way, and only you know which account you
/// opened, so both readings are printed. They are *different accounts* with
/// unrelated keys — see `keygen` for why using one secret as both is unsafe.
fn show_identity(secret: &str) -> Result<(), String> {
    let classical = SigningKeys::classical(secret)?;
    let hybrid_keys = SigningKeys::hybrid(secret)?;
    println!("read as a classical private key:");
    println!("public_key:      {}", classical.public_key);
    println!("vrf_public_key:  {}", classical.vrf_public_key);
    println!("address:         {}", classical.address);
    println!();
    println!("read as a hybrid master seed:");
    println!("hybrid_public_key: {}", hybrid_keys.public_key);
    println!("hybrid_vrf_public_key: {}", hybrid_keys.vrf_public_key);
    println!(
        "pq_public_key:   {}",
        hybrid_keys.pq_public_key.clone().unwrap_or_default()
    );
    println!("hybrid_address:  {}", hybrid_keys.address);
    println!();
    println!("Use ONE of these, never both. If the classical account has ever been used,");
    println!("its key is published and the hybrid account above is NOT quantum-safe.");
    Ok(())
}

/// Sign a canonical message, scoped to a network.
///
/// The network comes from `HIKMALAYER_CHAIN_ID` (default the dev network).
/// It is part of what gets signed, so a signature produced for one network
/// is inert on every other — set it to match the chain you are signing for,
/// or the node will reject the signature.
/// Whether to emit the post-quantum half, set with `HIKMALAYER_HYBRID=1`.
///
/// Opt-in rather than always: an ML-DSA signature is ~6.6 KB of hex, and a
/// classical account has no use for one — the chain rejects a classical
/// transaction that carries it.
fn hybrid_output() -> bool {
    std::env::var("HIKMALAYER_HYBRID")
        .map(|v| v == "1")
        .unwrap_or(false)
}

fn chain_id() -> String {
    std::env::var("HIKMALAYER_CHAIN_ID")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_CHAIN_ID.to_string())
}

fn sign_and_print(message: &str, private_key: &str) -> Result<(), String> {
    let chain_id = chain_id();
    let message = &Transaction::scoped_signing_message(&chain_id, message);
    // Resolve the scheme first: under `HIKMALAYER_HYBRID=1` the secret is a
    // master seed, so even the *classical* public key and signature are the
    // derived ones. Printing the secret's own secp256k1 key here would hand
    // the user a signature that does not match their account.
    let keys = signing_keys(private_key)?;
    let (signature, pq_signature) = keys.sign_message(message)?;
    println!("chain_id:   {}", chain_id);
    println!("message:    {}", message);
    println!("public_key: {}", keys.public_key);
    println!("signature:  {}", signature);

    // A hybrid (hkq) account needs both halves. Emitted on request rather
    // than always, because the post-quantum signature is ~3.3 KB of hex and
    // a classical account has no use for it — the chain rejects a classical
    // transaction that carries one.
    if let Some(pq_signature) = pq_signature {
        println!(
            "pq_public_key: {}",
            keys.pq_public_key.clone().unwrap_or_default()
        );
        println!("pq_signature:  {}", pq_signature);
        println!("hybrid_address: {}", keys.address);
    }
    Ok(())
}

/// Resolve a secret into signing material for the scheme the caller chose.
fn signing_keys(secret: &str) -> Result<SigningKeys, String> {
    SigningKeys::for_scheme(
        if hybrid_output() {
            AccountScheme::Hybrid
        } else {
            AccountScheme::Classical
        },
        secret,
    )
}

/// Move a classical (`hkm…`) balance into a quantum-ready (`hkq…`) account.
///
/// No protocol migration exists or is needed: the chain checks an address
/// against the public keys a transaction carries, so a `hkq…` address is
/// just an address and the move is an ordinary transfer authorized by the
/// **old** key. That is also the whole risk window — until the transfer is
/// final, the balance is still protected by secp256k1 alone.
///
/// The one mistake this command exists to prevent is reusing the classical
/// private key as the new master seed. The old account has published its
/// secp256k1 public key; Shor's algorithm turns that into its 32 bytes. If
/// those bytes were also the master seed, the attacker would derive the new
/// account's ML-DSA key from them and the migration would buy nothing. So
/// the seed is independent, and generated here unless supplied.
fn migrate(
    amount: u64,
    nonce: u64,
    private_key: &str,
    master_seed: Option<&str>,
) -> Result<(), String> {
    let old = SigningKeys::classical(private_key)?;
    let generated = master_seed.is_none();
    let seed = master_seed.map_or_else(generate_private_key, str::to_string);
    if seed.trim().eq_ignore_ascii_case(private_key.trim()) {
        return Err("the master seed must not be the classical private key: \
                    the old key is recoverable from its published public key, \
                    which would expose the new account's ML-DSA key too"
            .to_string());
    }
    let new = SigningKeys::hybrid(&seed)?;

    let chain_id = chain_id();
    let message = Transaction::scoped_signing_message(
        &chain_id,
        &Transaction::transfer_signing_message(&old.address, &new.address, amount, nonce),
    );
    // Signed classically on purpose: the account being emptied is classical,
    // and the chain rejects a classical transaction carrying a PQ signature.
    let (signature, _) = old.sign_message(&message)?;

    if generated {
        println!("master_seed:        {}  <-- BACK THIS UP FIRST", seed);
        println!();
    }
    println!("from (classical):   {}", old.address);
    println!("to (quantum-ready): {}", new.address);
    println!("new_public_key:     {}", new.public_key);
    println!("new_vrf_public_key: {}", new.vrf_public_key);
    println!(
        "new_pq_public_key:  {}",
        new.pq_public_key.clone().unwrap_or_default()
    );
    println!();
    println!("chain_id:   {}", chain_id);
    println!("message:    {}", message);
    println!("public_key: {}", old.public_key);
    println!("signature:  {}", signature);
    println!();
    println!("Submit this as a transfer from the classical account. Afterwards sign");
    println!("for the new account with HIKMALAYER_HYBRID=1 and this master seed. A");
    println!("validator must also re-stake under the new address: a stake entry is");
    println!("bound to the account that made it, and is not carried across.");
    Ok(())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "Commands:\n  keygen\n  address <public_key_hex>\n  identity <private_key_hex>\n  sign-block <block_hash_hex> <private_key_hex>\n  vrf-prove <slot_input> <private_key_hex>\n  migrate <amount> <nonce> <classical_private_key_hex> [<master_seed_hex>]\n  sign-transfer <from> <to> <amount> <nonce> <private_key_hex>\n  sign-stake <address> <amount> <nonce> <private_key_hex>\n  sign-withdraw <address> <amount> <nonce> <private_key_hex>\n  sign-vest <from> <to> <amount> <cliff_blocks> <duration_blocks> <nonce> <private_key_hex>\n  sign-token-create <symbol> <name> <decimals> <initial_supply> <nonce> <private_key_hex>\n  sign-token-transfer <token_id> <to> <amount> <nonce> <private_key_hex>\n  sign-token-burn <token_id> <amount> <nonce> <private_key_hex>\n  sign-amm-add <token_id> <amount_hkm> <amount_token> <min_shares> <nonce> <private_key_hex>\n  sign-amm-remove <token_id> <shares> <min_hkm> <min_token> <nonce> <private_key_hex>\n  sign-amm-swap <token_id> <hkm_to_token> <amount_in> <min_out> <nonce> <private_key_hex>\n  sign-credential <id> <subject> <data_hash> <revoke> <nonce> <private_key_hex>";

    match args.first().map(String::as_str) {
        Some("keygen") => keygen(),
        Some("identity") => {
            let private_key = args.get(1).ok_or(usage)?;
            show_identity(private_key)
        }
        Some("address") => {
            let public_key = args.get(1).ok_or(usage)?;
            println!("address: {}", pos::derive_address(public_key)?);
            Ok(())
        }
        Some("sign-block") => {
            let block_hash = args.get(1).ok_or(usage)?;
            let private_key = args.get(2).ok_or(usage)?;
            // A validator registered under a hybrid (hkq) account must sign
            // blocks under both schemes: its key sits in the on-chain staker
            // set permanently, which is the most exposed key on the chain.
            let keys = signing_keys(private_key)?;
            let (signature, pq_signature) = keys.sign_block_hash(block_hash)?;
            println!("block_hash: {}", block_hash);
            println!("public_key: {}", keys.public_key);
            println!("signature:  {}", signature);
            if let Some(pq_signature) = pq_signature {
                println!("pq_signature: {}", pq_signature);
            }
            Ok(())
        }
        Some("migrate") => {
            let amount: u64 = args
                .get(1)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let nonce: u64 = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(3).ok_or(usage)?;
            migrate(amount, nonce, private_key, args.get(4).map(String::as_str))
        }
        Some("sign-transfer") => {
            let (from, to) = (args.get(1).ok_or(usage)?, args.get(2).ok_or(usage)?);
            let amount: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let nonce: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(5).ok_or(usage)?;
            let message = Transaction::transfer_signing_message(from, to, amount, nonce);
            sign_and_print(&message, private_key)
        }
        Some("sign-vest") => {
            let (from, to) = (args.get(1).ok_or(usage)?, args.get(2).ok_or(usage)?);
            let amount: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let cliff: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "cliff_blocks must be a number".to_string())?;
            let duration: u64 = args
                .get(5)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "duration_blocks must be a number".to_string())?;
            let nonce: u64 = args
                .get(6)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(7).ok_or(usage)?;
            let message =
                Transaction::vest_signing_message(from, to, amount, cliff, duration, nonce);
            sign_and_print(&message, private_key)
        }
        Some("sign-token-create") => {
            let symbol = args.get(1).ok_or(usage)?;
            let name = args.get(2).ok_or(usage)?;
            let decimals: u32 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "decimals must be a number".to_string())?;
            let initial_supply: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "initial_supply must be a number".to_string())?;
            let nonce: u64 = args
                .get(5)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(6).ok_or(usage)?;
            let message = Transaction::token_create_signing_message(
                symbol,
                name,
                decimals,
                initial_supply,
                nonce,
            );
            sign_and_print(&message, private_key)
        }
        Some("sign-token-transfer") => {
            let (token_id, to) = (args.get(1).ok_or(usage)?, args.get(2).ok_or(usage)?);
            let amount: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let nonce: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(5).ok_or(usage)?;
            let message = Transaction::token_transfer_signing_message(token_id, to, amount, nonce);
            sign_and_print(&message, private_key)
        }
        Some("sign-token-burn") => {
            let token_id = args.get(1).ok_or(usage)?;
            let amount: u64 = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let nonce: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(4).ok_or(usage)?;
            let message = Transaction::token_burn_signing_message(token_id, amount, nonce);
            sign_and_print(&message, private_key)
        }
        Some("sign-amm-add") => {
            let token_id = args.get(1).ok_or(usage)?;
            let amount_hkm: u64 = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount_hkm must be a number".to_string())?;
            let amount_token: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount_token must be a number".to_string())?;
            let min_shares: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "min_shares must be a number".to_string())?;
            let nonce: u64 = args
                .get(5)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(6).ok_or(usage)?;
            let message = Transaction::amm_add_signing_message(
                token_id,
                amount_hkm,
                amount_token,
                min_shares,
                nonce,
            );
            sign_and_print(&message, private_key)
        }
        Some("sign-amm-remove") => {
            let token_id = args.get(1).ok_or(usage)?;
            let shares: u64 = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "shares must be a number".to_string())?;
            let min_hkm: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "min_hkm must be a number".to_string())?;
            let min_token: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "min_token must be a number".to_string())?;
            let nonce: u64 = args
                .get(5)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(6).ok_or(usage)?;
            let message = Transaction::amm_remove_signing_message(
                token_id, shares, min_hkm, min_token, nonce,
            );
            sign_and_print(&message, private_key)
        }
        Some("sign-amm-swap") => {
            let token_id = args.get(1).ok_or(usage)?;
            let hkm_to_token: bool = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "hkm_to_token must be true or false".to_string())?;
            let amount_in: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount_in must be a number".to_string())?;
            let min_out: u64 = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "min_out must be a number".to_string())?;
            let nonce: u64 = args
                .get(5)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(6).ok_or(usage)?;
            let message = Transaction::amm_swap_signing_message(
                token_id,
                hkm_to_token,
                amount_in,
                min_out,
                nonce,
            );
            sign_and_print(&message, private_key)
        }
        Some("vrf-prove") => {
            let slot_input = args.get(1).ok_or(usage)?;
            let private_key = args.get(2).ok_or(usage)?;
            let keys = signing_keys(private_key)?;
            let (output, proof) = keys.vrf_prove(slot_input)?;
            println!("slot_input:  {}", slot_input);
            println!("vrf_public_key: {}", keys.vrf_public_key);
            println!("vrf_output:  {}", output);
            println!("vrf_proof:   {}", proof);
            Ok(())
        }
        Some("sign-stake") => {
            let address = args.get(1).ok_or(usage)?;
            let amount: u64 = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let nonce: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(4).ok_or(usage)?;
            // The VRF key is bound into the signed stake message, and which
            // VRF key it is depends on the scheme — a hybrid account's comes
            // from its own HKDF label, not from the secret directly.
            let vrf_public_key = signing_keys(private_key)?.vrf_public_key;
            let message =
                Transaction::stake_signing_message(address, amount, nonce, &vrf_public_key);
            println!("vrf_public_key: {}", vrf_public_key);
            sign_and_print(&message, private_key)
        }
        Some("sign-credential") => {
            let id = args.get(1).ok_or(usage)?;
            let subject = args.get(2).ok_or(usage)?;
            let data_hash = args.get(3).ok_or(usage)?;
            let revoke: bool = args
                .get(4)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "revoke must be true or false".to_string())?;
            let nonce: u64 = args
                .get(5)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(6).ok_or(usage)?;
            let action = CredentialAction {
                id: id.clone(),
                subject: subject.clone(),
                data_hash: data_hash.clone(),
                revoke,
            };
            let message = Transaction::credential_signing_message(&action, nonce);
            sign_and_print(&message, private_key)
        }
        Some("sign-withdraw") => {
            let address = args.get(1).ok_or(usage)?;
            let amount: u64 = args
                .get(2)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "amount must be a number".to_string())?;
            let nonce: u64 = args
                .get(3)
                .ok_or(usage)?
                .parse()
                .map_err(|_| "nonce must be a number".to_string())?;
            let private_key = args.get(4).ok_or(usage)?;
            let message = Transaction::withdraw_signing_message(address, amount, nonce);
            sign_and_print(&message, private_key)
        }
        _ => Err(usage.to_string()),
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("{}", err);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one mistake `migrate` exists to prevent. Reusing the classical
    /// private key as the master seed makes the new account derivable from
    /// the old account's *published* public key, so the upgrade buys nothing.
    #[test]
    fn migrate_refuses_to_reuse_the_classical_key_as_the_master_seed() {
        let key = hex::encode([7u8; 32]);
        assert!(migrate(1, 1, &key, Some(&key)).is_err());
        // Spelling must not be a way around it.
        assert!(migrate(1, 1, &key, Some(&format!(" {} ", key.to_uppercase()))).is_err());
        // An independent seed is fine.
        assert!(migrate(1, 1, &key, Some(&hex::encode([8u8; 32]))).is_ok());
    }

    /// The destination is a hybrid account, and not the sender's own
    /// hkm→hkq twin: a transfer to the sender's own address would be a no-op
    /// that looks like a migration.
    #[test]
    fn migrate_sends_to_a_quantum_ready_account_that_is_not_the_sender() {
        let key = hex::encode([7u8; 32]);
        let old = SigningKeys::classical(&key).unwrap();
        let new = SigningKeys::hybrid(&hex::encode([8u8; 32])).unwrap();
        assert!(old.address.starts_with("hkm"));
        assert!(new.address.starts_with("hkq"));
        assert_ne!(old.address, new.address);
        assert!(new.pq_public_key.is_some());
    }
}

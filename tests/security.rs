//! Adversarial test suite.
//!
//! These are not feature tests. Each one plays an attacker with a specific
//! goal — mint supply, spend someone else's funds, replay a signature, halt a
//! node, drain a pool — and asserts the chain refuses.
//!
//! Everything here goes through the public API with real signatures, the same
//! way a hostile client would. Where a test funds an account it does so with a
//! signed transfer from the treasury, so no test can quietly grant itself a
//! capability a real attacker would not have.
//!
//! Run with `cargo test --release --test security` as well as in debug: the
//! release profile is what validators actually run, and several of these
//! attacks behave differently when integer overflow checks are off.

use hikmalayer::blockchain::state::{
    ChainState, AMM_POOL_ACCOUNT, MIN_VALIDATOR_STAKE, STAKING_POOL_ACCOUNT, TX_FEE,
    VESTING_POOL_ACCOUNT,
};
use hikmalayer::blockchain::transaction::{AmmAction, Transaction, TransactionType, UNITS_PER_HKM};
use hikmalayer::consensus::{hybrid, pos, pq, vrf};

const SUPPLY: u64 = 100_000_000 * UNITS_PER_HKM;

struct Account {
    address: String,
    public_key: String,
    private_key: String,
    vrf_public_key: String,
}

fn account(seed: u8) -> Account {
    let private_key = hex::encode([seed; 32]);
    let public_key = pos::derive_public_key(&private_key).unwrap();
    Account {
        address: pos::derive_address(&public_key).unwrap(),
        vrf_public_key: vrf::derive_vrf_public_key(&private_key).unwrap(),
        public_key,
        private_key,
    }
}

/// Genesis with `treasury` as the funded genesis validator.
fn chain() -> (ChainState, Account) {
    chain_named(hikmalayer::blockchain::state::DEFAULT_CHAIN_ID)
}

fn chain_named(chain_id: &str) -> (ChainState, Account) {
    let treasury = account(1);
    let state = ChainState::genesis_for_chain(
        chain_id,
        &treasury.address,
        None,
        Some(&treasury.public_key),
        Some(&treasury.vrf_public_key),
        SUPPLY,
        &[],
    );
    (state, treasury)
}

/// A signed transfer, exactly as a client would build it.
fn signed_transfer(from: &Account, to: &str, amount: u64, nonce: u64) -> Transaction {
    signed_transfer_on(
        hikmalayer::blockchain::state::DEFAULT_CHAIN_ID,
        from,
        to,
        amount,
        nonce,
    )
}

/// A transfer signed for a specific network.
fn signed_transfer_on(
    chain_id: &str,
    from: &Account,
    to: &str,
    amount: u64,
    nonce: u64,
) -> Transaction {
    let mut tx = Transaction::new(
        Some(from.address.clone()),
        to.to_string(),
        amount,
        TransactionType::Transfer,
    )
    .for_chain(chain_id);
    tx.nonce = nonce;
    tx.public_key = Some(from.public_key.clone());
    let base = Transaction::transfer_signing_message(&from.address, to, amount, nonce);
    let message = Transaction::scoped_signing_message(chain_id, &base);
    tx.signature = Some(pos::sign_message(&message, &from.private_key).unwrap());
    tx
}

/// Sign a transaction in place, scoped to the default network.
fn authorize(tx: &mut Transaction, base_message: &str, signer: &Account) {
    let chain_id = hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
    tx.chain_id = chain_id.to_string();
    let message = Transaction::scoped_signing_message(chain_id, base_message);
    tx.signature = Some(pos::sign_message(&message, &signer.private_key).unwrap());
}

/// Fund an account the honest way, so no test grants itself free money.
fn fund(state: &mut ChainState, treasury: &Account, to: &str, amount: u64, nonce: u64) {
    let tx = signed_transfer(treasury, to, amount, nonce);
    state
        .apply_transaction(&tx, 1)
        .expect("treasury funding should succeed");
}

/// Total HKM in existence, for supply-conservation checks.
fn hkm_total(state: &ChainState) -> u128 {
    // Every account the tests touch, plus the internal pools.
    let mut accounts: Vec<String> = (1..=20u8).map(|s| account(s).address).collect();
    accounts.push(STAKING_POOL_ACCOUNT.to_string());
    accounts.push(VESTING_POOL_ACCOUNT.to_string());
    accounts.push(AMM_POOL_ACCOUNT.to_string());
    accounts
        .iter()
        .map(|a| state.balance_of(a) as u128)
        .sum::<u128>()
        + state.fee_pot as u128
}

// ===================================================================
// Authorization
// ===================================================================

/// The signature must be bound to the account it spends from. Without that
/// binding, anyone could sign "move the treasury's money" with their own key.
#[test]
fn cannot_spend_from_an_account_you_do_not_control() {
    let (state, treasury) = chain();
    let attacker = account(2);
    let victim_before = state.balance_of(&treasury.address);

    // Attacker signs a transfer OUT OF the treasury, using their own key.
    let mut tx = Transaction::new(
        Some(treasury.address.clone()),
        attacker.address.clone(),
        1_000 * UNITS_PER_HKM,
        TransactionType::Transfer,
    );
    tx.nonce = 1;
    tx.public_key = Some(attacker.public_key.clone());
    let message = Transaction::transfer_signing_message(
        &treasury.address,
        &attacker.address,
        1_000 * UNITS_PER_HKM,
        1,
    );
    authorize(&mut tx, &message, &attacker);

    assert!(tx.verify_for_block("").is_err(), "forged sender accepted");
    assert_eq!(state.balance_of(&treasury.address), victim_before);
    assert_eq!(state.balance_of(&attacker.address), 0);
}

/// Swapping in someone else's public key must not work either: the address
/// derived from the key is what the chain trusts.
#[test]
fn cannot_substitute_a_public_key_for_another_account() {
    let (_, treasury) = chain();
    let attacker = account(2);

    let mut tx = signed_transfer(&attacker, &treasury.address, 1, 1);
    // Keep the attacker's valid signature, claim to be the treasury.
    tx.from = Some(treasury.address.clone());
    assert!(tx.verify_for_block("").is_err());

    // Or keep the sender, swap in the treasury's public key.
    let mut tx = signed_transfer(&attacker, &treasury.address, 1, 1);
    tx.public_key = Some(treasury.public_key.clone());
    assert!(tx.verify_for_block("").is_err());
}

/// A signature is spent once. Replaying it must fail on the nonce.
#[test]
fn a_signature_cannot_be_replayed() {
    let (mut state, treasury) = chain();
    let victim = account(2);
    let tx = signed_transfer(&treasury, &victim.address, 500 * UNITS_PER_HKM, 1);

    state.apply_transaction(&tx, 1).unwrap();
    let after_first = state.balance_of(&victim.address);

    // The identical transaction, submitted again.
    assert!(
        state.apply_transaction(&tx, 2).is_err(),
        "replayed transaction accepted"
    );
    assert_eq!(state.balance_of(&victim.address), after_first);
}

/// Nonces must be strictly sequential — no skipping ahead to reserve a slot,
/// no reusing an old one.
#[test]
fn nonces_must_be_sequential() {
    let (mut state, treasury) = chain();
    let victim = account(2);

    // Skipping ahead is refused.
    let ahead = signed_transfer(&treasury, &victim.address, UNITS_PER_HKM, 5);
    assert!(state.apply_transaction(&ahead, 1).is_err());

    // In order is fine.
    let first = signed_transfer(&treasury, &victim.address, UNITS_PER_HKM, 1);
    state.apply_transaction(&first, 1).unwrap();

    // Going back is refused.
    let reused = signed_transfer(&treasury, &victim.address, UNITS_PER_HKM, 1);
    assert!(state.apply_transaction(&reused, 2).is_err());
}

/// A transfer signature must not be reusable as any other operation. Each
/// canonical message carries its own domain prefix for exactly this reason.
#[test]
fn a_transfer_signature_cannot_authorize_a_stake() {
    let (mut state, treasury) = chain();
    let transfer = signed_transfer(&treasury, &account(2).address, MIN_VALIDATOR_STAKE, 1);

    let mut stake = Transaction::new(
        Some(treasury.address.clone()),
        treasury.address.clone(),
        MIN_VALIDATOR_STAKE,
        TransactionType::Stake,
    );
    stake.nonce = 1;
    stake.public_key = transfer.public_key.clone();
    stake.signature = transfer.signature.clone(); // the transfer's signature
    stake.vrf_public_key = Some(treasury.vrf_public_key.clone());

    assert!(stake.verify_for_block("").is_err(), "cross-domain replay");
    assert!(state.apply_transaction(&stake, 1).is_err());
}

// ===================================================================
// Supply and arithmetic
// ===================================================================

/// The attack that motivated this suite: choose `amount` so `amount + fee`
/// wraps, and the balance check passes while the full amount is credited.
#[test]
fn an_overflowing_transfer_cannot_mint_supply() {
    let (mut state, treasury) = chain();
    let attacker = account(2);
    fund(&mut state, &treasury, &attacker.address, TX_FEE * 100, 1);

    let supply_before = hkm_total(&state);
    let recipient = account(3);

    // `amount + base_fee` wraps to zero.
    let amount = u64::MAX - TX_FEE + 1;
    let tx = signed_transfer(&attacker, &recipient.address, amount, 1);

    assert!(
        state.apply_transaction(&tx, 1).is_err(),
        "overflowing transfer accepted — this mints supply from nothing"
    );
    assert_eq!(state.balance_of(&recipient.address), 0);
    assert_eq!(hkm_total(&state), supply_before, "supply changed");
}

/// The same trick aimed at the validator set. Free stake is control of
/// leader election, which is control of the chain.
#[test]
fn an_overflowing_stake_cannot_mint_voting_power() {
    let (mut state, treasury) = chain();
    let attacker = account(2);
    fund(&mut state, &treasury, &attacker.address, TX_FEE * 100, 1);

    let amount = u64::MAX - TX_FEE + 1;
    let mut tx = Transaction::new(
        Some(attacker.address.clone()),
        attacker.address.clone(),
        amount,
        TransactionType::Stake,
    );
    tx.nonce = 1;
    tx.public_key = Some(attacker.public_key.clone());
    tx.vrf_public_key = Some(attacker.vrf_public_key.clone());
    let message =
        Transaction::stake_signing_message(&attacker.address, amount, 1, &attacker.vrf_public_key);
    authorize(&mut tx, &message, &attacker);

    assert!(state.apply_transaction(&tx, 1).is_err());
    assert!(
        state
            .validator_set()
            .iter()
            .all(|v| v.address != attacker.address),
        "attacker joined the validator set for free"
    );
}

/// Spending more than you hold, by any route, must fail.
#[test]
fn cannot_spend_more_than_the_balance() {
    let (mut state, treasury) = chain();
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &attacker.address,
        10 * UNITS_PER_HKM,
        1,
    );

    let supply_before = hkm_total(&state);
    let tx = signed_transfer(&attacker, &treasury.address, 1_000 * UNITS_PER_HKM, 1);
    assert!(state.apply_transaction(&tx, 1).is_err());
    assert_eq!(hkm_total(&state), supply_before);
}

/// The fee is not optional: an account with exactly the transfer amount and
/// nothing spare cannot pay, and the transaction must fail cleanly.
#[test]
fn a_transfer_must_cover_its_own_fee() {
    let (mut state, treasury) = chain();
    let payer = account(2);
    fund(&mut state, &treasury, &payer.address, 5 * UNITS_PER_HKM, 1);

    let balance = state.balance_of(&payer.address);
    let tx = signed_transfer(&payer, &treasury.address, balance, 1);
    assert!(
        state.apply_transaction(&tx, 1).is_err(),
        "spent the whole balance with no room for the fee"
    );
    assert_eq!(state.balance_of(&payer.address), balance);
}

/// Ordinary activity must never change how much HKM exists.
#[test]
fn ordinary_transfers_conserve_supply() {
    let (mut state, treasury) = chain();
    let a = account(2);
    let b = account(3);
    fund(&mut state, &treasury, &a.address, 1_000 * UNITS_PER_HKM, 1);

    let before = hkm_total(&state);
    for nonce in 1..=5 {
        let tx = signed_transfer(&a, &b.address, 10 * UNITS_PER_HKM, nonce);
        state.apply_transaction(&tx, 1).unwrap();
    }
    assert_eq!(hkm_total(&state), before, "supply moved during transfers");
}

// ===================================================================
// Recipient validation (the fund-loss class)
// ===================================================================

/// Balances are keyed by string. An unvalidated recipient means a typo
/// creates an account nobody can spend from — funds gone, no checksum to
/// catch it, no way to reverse it.
#[test]
fn funds_cannot_be_sent_to_a_malformed_address() {
    let (mut state, treasury) = chain();
    for bad in [
        "typo-address",
        "",
        "hkm",
        "hkmshort",
        "HKM13320761030A4C59D96060708E2377BC4E936DEE", // uppercase
        STAKING_POOL_ACCOUNT,                          // an internal account
        AMM_POOL_ACCOUNT,
    ] {
        let before = state.balance_of(&treasury.address);
        let tx = signed_transfer(&treasury, bad, UNITS_PER_HKM, 1);
        assert!(
            state.apply_transaction(&tx, 1).is_err(),
            "accepted a transfer to {bad:?}"
        );
        assert_eq!(
            state.balance_of(&treasury.address),
            before,
            "balance moved for {bad:?}"
        );
    }
}

/// An internal pool account must not be addressable by a user, or its
/// accounting stops matching the positions it is supposed to back.
#[test]
fn internal_pool_accounts_are_not_user_addressable() {
    let (mut state, treasury) = chain();
    let pool_before = state.balance_of(AMM_POOL_ACCOUNT);
    let tx = signed_transfer(&treasury, AMM_POOL_ACCOUNT, 1_000 * UNITS_PER_HKM, 1);
    assert!(state.apply_transaction(&tx, 1).is_err());
    assert_eq!(state.balance_of(AMM_POOL_ACCOUNT), pool_before);
}

// ===================================================================
// Staking
// ===================================================================

/// A trivial stake must not buy a seat in leader election.
#[test]
fn cannot_join_the_validator_set_below_the_minimum_stake() {
    let (mut state, treasury) = chain();
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &attacker.address,
        MIN_VALIDATOR_STAKE,
        1,
    );

    let amount = MIN_VALIDATOR_STAKE / 100;
    let mut tx = Transaction::new(
        Some(attacker.address.clone()),
        attacker.address.clone(),
        amount,
        TransactionType::Stake,
    );
    tx.nonce = 1;
    tx.public_key = Some(attacker.public_key.clone());
    tx.vrf_public_key = Some(attacker.vrf_public_key.clone());
    let message =
        Transaction::stake_signing_message(&attacker.address, amount, 1, &attacker.vrf_public_key);
    authorize(&mut tx, &message, &attacker);

    assert!(state.apply_transaction(&tx, 1).is_err());
    assert!(state
        .validator_set()
        .iter()
        .all(|v| v.address != attacker.address));
}

/// Withdrawing more stake than is bonded must fail — otherwise the staking
/// pool pays out money it never received.
#[test]
fn cannot_withdraw_more_stake_than_is_bonded() {
    let (mut state, treasury) = chain();
    let pool_before = state.balance_of(STAKING_POOL_ACCOUNT);

    let amount = pool_before + 1_000 * UNITS_PER_HKM;
    let mut tx = Transaction::new(
        Some(treasury.address.clone()),
        treasury.address.clone(),
        amount,
        TransactionType::Withdraw,
    );
    tx.nonce = 1;
    tx.public_key = Some(treasury.public_key.clone());
    let message = Transaction::withdraw_signing_message(&treasury.address, amount, 1);
    authorize(&mut tx, &message, &treasury);

    assert!(state.apply_transaction(&tx, 1).is_err());
    assert_eq!(state.balance_of(STAKING_POOL_ACCOUNT), pool_before);
}

// ===================================================================
// DEX
// ===================================================================

/// Build a pool the honest way so the DEX tests start from real state.
fn seed_pool(state: &mut ChainState, owner: &Account, nonce: &mut u64) -> String {
    // Issue a token.
    let mut create = Transaction::new(
        Some(owner.address.clone()),
        owner.address.clone(),
        0,
        TransactionType::TokenCreate,
    );
    create.nonce = *nonce;
    create.public_key = Some(owner.public_key.clone());
    create.token = Some(hikmalayer::blockchain::transaction::TokenAction {
        token_id: String::new(),
        symbol: "SEC".into(),
        name: "Security".into(),
        decimals: 6,
    });
    create.amount = 1_000_000 * UNITS_PER_HKM;
    let message =
        Transaction::token_create_signing_message("SEC", "Security", 6, create.amount, *nonce);
    authorize(&mut create, &message, owner);
    let token_id =
        hikmalayer::blockchain::transaction::derive_token_id(&owner.address, "SEC", *nonce);
    state.apply_transaction(&create, 1).expect("token creation");
    *nonce += 1;

    // Seed liquidity.
    let hkm = 10_000 * UNITS_PER_HKM;
    let token = 50_000 * UNITS_PER_HKM;
    let mut add = Transaction::new(
        Some(owner.address.clone()),
        owner.address.clone(),
        0,
        TransactionType::AddLiquidity,
    );
    add.nonce = *nonce;
    add.public_key = Some(owner.public_key.clone());
    add.amm = Some(AmmAction {
        token_id: token_id.clone(),
        amount_hkm: hkm,
        amount_token: token,
        min_shares: 1,
        ..Default::default()
    });
    let message = Transaction::amm_add_signing_message(&token_id, hkm, token, 1, *nonce);
    authorize(&mut add, &message, owner);
    state.apply_transaction(&add, 1).expect("add liquidity");
    *nonce += 1;

    token_id
}

/// A swap must never let the trader take out more than the curve allows.
/// `min_out` is the trader's own bound; the pool's protection is the
/// constant-product invariant, which must hold across every trade.
#[test]
fn swaps_preserve_the_constant_product_invariant() {
    let (mut state, treasury) = chain();
    let mut nonce = 1u64;
    let token_id = seed_pool(&mut state, &treasury, &mut nonce);

    let pool = state.pools.get(&token_id).unwrap().clone();
    let k_before = pool.reserve_hkm as u128 * pool.reserve_token as u128;

    let amount_in = 100 * UNITS_PER_HKM;
    let mut swap = Transaction::new(
        Some(treasury.address.clone()),
        treasury.address.clone(),
        0,
        TransactionType::Swap,
    );
    swap.nonce = nonce;
    swap.public_key = Some(treasury.public_key.clone());
    swap.amm = Some(AmmAction {
        token_id: token_id.clone(),
        hkm_to_token: true,
        amount_in,
        min_out: 1,
        ..Default::default()
    });
    let message = Transaction::amm_swap_signing_message(&token_id, true, amount_in, 1, nonce);
    authorize(&mut swap, &message, &treasury);
    state.apply_transaction(&swap, 1).unwrap();

    let after = state.pools.get(&token_id).unwrap();
    let k_after = after.reserve_hkm as u128 * after.reserve_token as u128;
    // The 0.30% fee stays in the pool, so k must GROW. If it ever shrinks,
    // value is leaking out of the pool to traders.
    assert!(
        k_after >= k_before,
        "constant product shrank: {k_before} -> {k_after}"
    );
}

/// A slippage bound is part of the signed message. If the chain ignored it,
/// the protection users think they have would be imaginary.
#[test]
fn an_unsatisfiable_slippage_bound_rejects_the_swap() {
    let (mut state, treasury) = chain();
    let mut nonce = 1u64;
    let token_id = seed_pool(&mut state, &treasury, &mut nonce);
    let pool_before = state.pools.get(&token_id).unwrap().clone();

    let amount_in = 100 * UNITS_PER_HKM;
    let min_out = u64::MAX / 2; // impossible
    let mut swap = Transaction::new(
        Some(treasury.address.clone()),
        treasury.address.clone(),
        0,
        TransactionType::Swap,
    );
    swap.nonce = nonce;
    swap.public_key = Some(treasury.public_key.clone());
    swap.amm = Some(AmmAction {
        token_id: token_id.clone(),
        hkm_to_token: true,
        amount_in,
        min_out,
        ..Default::default()
    });
    let message = Transaction::amm_swap_signing_message(&token_id, true, amount_in, min_out, nonce);
    authorize(&mut swap, &message, &treasury);

    assert!(state.apply_transaction(&swap, 1).is_err());
    let after = state.pools.get(&token_id).unwrap();
    assert_eq!(after.reserve_hkm, pool_before.reserve_hkm);
    assert_eq!(after.reserve_token, pool_before.reserve_token);
}

/// Burning LP shares you do not hold must fail, or a pool can be drained by
/// anyone who can name it.
#[test]
fn cannot_burn_lp_shares_you_do_not_hold() {
    let (mut state, treasury) = chain();
    let mut nonce = 1u64;
    let token_id = seed_pool(&mut state, &treasury, &mut nonce);
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &attacker.address,
        100 * UNITS_PER_HKM,
        nonce,
    );

    let pool_before = state.pools.get(&token_id).unwrap().clone();
    let shares = pool_before.total_shares;

    let mut remove = Transaction::new(
        Some(attacker.address.clone()),
        attacker.address.clone(),
        0,
        TransactionType::RemoveLiquidity,
    );
    remove.nonce = 1;
    remove.public_key = Some(attacker.public_key.clone());
    remove.amm = Some(AmmAction {
        token_id: token_id.clone(),
        shares,
        min_hkm: 1,
        min_token: 1,
        ..Default::default()
    });
    let message = Transaction::amm_remove_signing_message(&token_id, shares, 1, 1, 1);
    authorize(&mut remove, &message, &attacker);

    assert!(state.apply_transaction(&remove, 1).is_err(), "pool drained");
    let after = state.pools.get(&token_id).unwrap();
    assert_eq!(after.reserve_hkm, pool_before.reserve_hkm);
}

/// The locked MINIMUM_LIQUIDITY must keep `total_shares` above zero forever.
/// If it could reach zero, the next depositor would reset the pool's price
/// and the share-inflation attack it prevents comes back.
#[test]
fn total_shares_can_never_reach_zero() {
    let (mut state, treasury) = chain();
    let mut nonce = 1u64;
    let token_id = seed_pool(&mut state, &treasury, &mut nonce);

    let held = state.lp_shares_of(&token_id, &treasury.address);
    let mut remove = Transaction::new(
        Some(treasury.address.clone()),
        treasury.address.clone(),
        0,
        TransactionType::RemoveLiquidity,
    );
    remove.nonce = nonce;
    remove.public_key = Some(treasury.public_key.clone());
    remove.amm = Some(AmmAction {
        token_id: token_id.clone(),
        shares: held,
        min_hkm: 1,
        min_token: 1,
        hkm_to_token: false,
        amount_in: 0,
        min_out: 0,
        amount_hkm: 0,
        amount_token: 0,
        min_shares: 0,
    });
    let message = Transaction::amm_remove_signing_message(&token_id, held, 1, 1, nonce);
    authorize(&mut remove, &message, &treasury);
    state.apply_transaction(&remove, 1).unwrap();

    let pool = state.pools.get(&token_id).unwrap();
    assert!(pool.total_shares > 0, "pool shares reached zero");
    assert!(pool.reserve_hkm > 0 && pool.reserve_token > 0);
}

// ===================================================================
// Tokens
// ===================================================================

/// Burning tokens you do not hold must fail.
#[test]
fn cannot_burn_tokens_you_do_not_hold() {
    let (mut state, treasury) = chain();
    let mut nonce = 1u64;
    let token_id = seed_pool(&mut state, &treasury, &mut nonce);
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &attacker.address,
        100 * UNITS_PER_HKM,
        nonce,
    );

    let supply_before = state.tokens.get(&token_id).unwrap().total_supply;
    let mut burn = Transaction::new(
        Some(attacker.address.clone()),
        attacker.address.clone(),
        1_000 * UNITS_PER_HKM,
        TransactionType::TokenBurn,
    );
    burn.nonce = 1;
    burn.public_key = Some(attacker.public_key.clone());
    burn.token = Some(hikmalayer::blockchain::transaction::TokenAction {
        token_id: token_id.clone(),
        ..Default::default()
    });
    let message = Transaction::token_burn_signing_message(&token_id, 1_000 * UNITS_PER_HKM, 1);
    authorize(&mut burn, &message, &attacker);

    assert!(state.apply_transaction(&burn, 1).is_err());
    assert_eq!(
        state.tokens.get(&token_id).unwrap().total_supply,
        supply_before
    );
}

/// Sending units of a token that does not exist must fail rather than
/// creating balances out of nothing.
#[test]
fn cannot_transfer_a_token_that_does_not_exist() {
    let (mut state, treasury) = chain();
    let ghost = "hkt0000000000000000000000000000000000000000";
    let recipient = account(2);

    let mut tx = Transaction::new(
        Some(treasury.address.clone()),
        recipient.address.clone(),
        1_000,
        TransactionType::TokenTransfer,
    );
    tx.nonce = 1;
    tx.public_key = Some(treasury.public_key.clone());
    tx.token = Some(hikmalayer::blockchain::transaction::TokenAction {
        token_id: ghost.to_string(),
        ..Default::default()
    });
    let message = Transaction::token_transfer_signing_message(ghost, &recipient.address, 1_000, 1);
    authorize(&mut tx, &message, &treasury);

    assert!(state.apply_transaction(&tx, 1).is_err());
    assert_eq!(state.token_balance_of(ghost, &recipient.address), 0);
}

// ===================================================================
// Vesting
// ===================================================================

/// Locked funds must not be spendable before they release, or the lockup is
/// decorative.
#[test]
fn vested_funds_are_not_spendable_before_the_cliff() {
    let (mut state, treasury) = chain();
    let beneficiary = account(2);
    let amount = 1_000 * UNITS_PER_HKM;

    let mut vest = Transaction::new(
        Some(treasury.address.clone()),
        beneficiary.address.clone(),
        amount,
        TransactionType::Vest,
    );
    vest.nonce = 1;
    vest.public_key = Some(treasury.public_key.clone());
    vest.vesting_cliff_blocks = Some(100);
    vest.vesting_duration_blocks = Some(400);
    let message = Transaction::vest_signing_message(
        &treasury.address,
        &beneficiary.address,
        amount,
        100,
        400,
        1,
    );
    authorize(&mut vest, &message, &treasury);
    state.apply_transaction(&vest, 10).unwrap();

    assert_eq!(state.balance_of(&beneficiary.address), 0);
    state.end_block(50, &treasury.address); // before the cliff
    assert_eq!(
        state.balance_of(&beneficiary.address),
        0,
        "funds released before the cliff"
    );

    // And the beneficiary cannot spend what has not released.
    let spend = signed_transfer(&beneficiary, &treasury.address, amount, 1);
    assert!(state.apply_transaction(&spend, 51).is_err());
}

// ===================================================================
// Determinism
// ===================================================================

/// Every node must compute the same state root from the same history, or the
/// network forks. This checks the root is sensitive to a single base unit.
#[test]
fn the_state_root_commits_to_every_base_unit() {
    let (state_a, treasury) = chain();
    let (mut state_b, _) = chain();
    assert_eq!(state_a.state_root(), state_b.state_root());

    let tx = signed_transfer(&treasury, &account(2).address, 1, 1);
    state_b.apply_transaction(&tx, 1).unwrap();
    assert_ne!(
        state_a.state_root(),
        state_b.state_root(),
        "a one-unit transfer left the state root unchanged"
    );
}

/// Applying the same transactions in the same order must produce the same
/// root, every time, on every node.
#[test]
fn identical_histories_produce_identical_roots() {
    let (mut a, treasury) = chain();
    let (mut b, _) = chain();
    let target = account(2);

    for nonce in 1..=10 {
        let tx = signed_transfer(&treasury, &target.address, nonce * UNITS_PER_HKM, nonce);
        a.apply_transaction(&tx, nonce).unwrap();
        b.apply_transaction(&tx, nonce).unwrap();
    }
    assert_eq!(a.state_root(), b.state_root());
}

// ===================================================================
// Cross-network replay
// ===================================================================

/// A transaction signed for one network must be inert on every other.
///
/// Addresses are derived from the key, so a user has the SAME address on a
/// testnet and on mainnet. Without a network binding, a transfer they signed
/// while testing is byte-identical to one spending their real funds, and
/// anyone who saw the testnet transaction can replay it against mainnet.
#[test]
fn a_transaction_signed_for_another_network_is_refused() {
    let (mut mainnet, treasury) = chain_named("hikmalayer-mainnet");
    let attacker = account(2);

    // The victim signs this on a testnet, where it is perfectly legitimate.
    let testnet_tx = signed_transfer_on(
        "hikmalayer-testnet",
        &treasury,
        &attacker.address,
        1_000 * UNITS_PER_HKM,
        1,
    );

    let before = mainnet.balance_of(&treasury.address);
    assert!(
        mainnet.apply_transaction(&testnet_tx, 1).is_err(),
        "a testnet transaction executed on mainnet"
    );
    assert_eq!(mainnet.balance_of(&treasury.address), before);
    assert_eq!(mainnet.balance_of(&attacker.address), 0);
}

/// Relabelling the transaction does not help: the network is inside the
/// signed message, so changing it invalidates the signature.
#[test]
fn relabelling_the_network_invalidates_the_signature() {
    let (mut mainnet, treasury) = chain_named("hikmalayer-mainnet");
    let attacker = account(2);

    let mut tx = signed_transfer_on(
        "hikmalayer-testnet",
        &treasury,
        &attacker.address,
        500 * UNITS_PER_HKM,
        1,
    );
    // Attacker rewrites the label to match the target chain.
    tx.chain_id = "hikmalayer-mainnet".to_string();

    assert!(
        tx.verify_authorization().is_err(),
        "relabelled transaction verified"
    );
    assert!(mainnet.apply_transaction(&tx, 1).is_err());
    assert_eq!(mainnet.balance_of(&attacker.address), 0);
}

/// And the same transaction on its own network still works — the binding
/// must not break honest use.
#[test]
fn a_transaction_on_its_own_network_still_applies() {
    let (mut testnet, treasury) = chain_named("hikmalayer-testnet");
    let recipient = account(2);
    let tx = signed_transfer_on(
        "hikmalayer-testnet",
        &treasury,
        &recipient.address,
        42 * UNITS_PER_HKM,
        1,
    );
    testnet.apply_transaction(&tx, 1).unwrap();
    assert_eq!(testnet.balance_of(&recipient.address), 42 * UNITS_PER_HKM);
}

/// A validator must not be able to smuggle a foreign-network transaction into
/// a block.
///
/// Block validation applies transactions through the already-verified path,
/// so if the network check lived only in the ordinary entry point, a genuine
/// signature made for another chain would sail through here — the signature
/// is real, just for a different network. That is precisely the replay this
/// is meant to stop, arriving by the one route that matters.
#[test]
fn a_block_cannot_carry_a_transaction_from_another_network() {
    let (mut mainnet, treasury) = chain_named("hikmalayer-mainnet");
    let attacker = account(2);

    let foreign = signed_transfer_on(
        "hikmalayer-testnet",
        &treasury,
        &attacker.address,
        1_000 * UNITS_PER_HKM,
        1,
    );

    // Its signature is genuine — it is a real transaction on its own chain.
    assert!(
        foreign.verify_authorization().is_ok(),
        "test setup: the foreign transaction should be internally valid"
    );

    // The path block validation uses must still refuse it.
    let before = mainnet.balance_of(&treasury.address);
    assert!(
        mainnet.apply_verified(&foreign, 1).is_err(),
        "a foreign-network transaction was applied through the block path"
    );
    assert_eq!(mainnet.balance_of(&treasury.address), before);
    assert_eq!(mainnet.balance_of(&attacker.address), 0);
}

// ===================================================================
// Hybrid (quantum-ready) accounts
// ===================================================================
//
// The premise of every test below: assume the attacker has ALREADY broken
// secp256k1 and holds the victim's classical private key. In each case they
// hold a genuine ECDSA signature over the exact message they want executed —
// which is game over for a classical account. A hybrid (`hkq…`) account must
// survive it, and the chain must never offer a way to downgrade one.

/// A hybrid account: every key derived from one master seed, each under its
/// own HKDF label. `private_key` is that seed — deliberately NOT the
/// account's secp256k1 key, which is what `hybrid::ecdsa_secret_hex` gives.
struct HybridAccount {
    address: String,
    public_key: String,
    pq_public_key: String,
    private_key: String,
    vrf_public_key: String,
}

fn hybrid_account(seed: u8) -> HybridAccount {
    let private_key = hex::encode([seed; 32]);
    let identity = hybrid::derive_identity(&private_key).unwrap();
    HybridAccount {
        address: identity.address,
        public_key: identity.public_key,
        pq_public_key: identity.pq_public_key,
        // The derived VRF key, not the seed's: a hybrid validator registers
        // this one, and it is the only one it can produce proofs for.
        vrf_public_key: hybrid::derive_vrf_public_key(&private_key).unwrap(),
        private_key,
    }
}

/// A transfer out of a hybrid account, signed under both schemes.
fn hybrid_transfer(from: &HybridAccount, to: &str, amount: u64, nonce: u64) -> Transaction {
    let chain_id = hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
    let mut tx = Transaction::new(
        Some(from.address.clone()),
        to.to_string(),
        amount,
        TransactionType::Transfer,
    )
    .for_chain(chain_id);
    tx.nonce = nonce;
    let message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::transfer_signing_message(&from.address, to, amount, nonce),
    );
    let signed = hybrid::sign_message(&message, &from.private_key).unwrap();
    tx.public_key = Some(from.public_key.clone());
    tx.signature = Some(signed.signature);
    tx.pq_public_key = Some(from.pq_public_key.clone());
    tx.pq_signature = Some(signed.pq_signature);
    tx
}

#[test]
fn a_hybrid_account_spends_normally_when_both_signatures_are_present() {
    let (mut state, treasury) = chain();
    let alice = hybrid_account(9);
    let bob = account(3);
    fund(
        &mut state,
        &treasury,
        &alice.address,
        100 * UNITS_PER_HKM,
        1,
    );

    let tx = hybrid_transfer(&alice, &bob.address, 10 * UNITS_PER_HKM, 1);
    state
        .apply_transaction(&tx, 2)
        .expect("a correctly signed hybrid transfer should succeed");
    assert_eq!(state.balance_of(&bob.address), 10 * UNITS_PER_HKM);
}

/// Legacy accounts are not stranded, and upgrading them needs no fork.
///
/// The chain authorizes a spend by checking the sender's address against the
/// public keys the transaction carries, so a `hkq…` address is just an
/// address: nothing registers it, nothing migrates state. A `hkm…` holder
/// upgrades with one ordinary transfer signed by the old key, and from the
/// moment it lands the balance needs both schemes to move. This is what
/// `hikma-wallet migrate` emits.
#[test]
fn a_legacy_classical_account_upgrades_to_a_quantum_ready_one() {
    let (mut state, treasury) = chain();
    let legacy = account(4);
    // An independent seed. Deriving the seed from `legacy.private_key` —
    // whose public key is already published — is the one move that would
    // make the upgrade worthless, which is why the tool refuses it.
    let upgraded = hybrid_account(9);
    assert_ne!(legacy.private_key, upgraded.private_key);
    fund(
        &mut state,
        &treasury,
        &legacy.address,
        100 * UNITS_PER_HKM,
        1,
    );
    let balance = state.balance_of(&legacy.address);

    // Authorized by the old key alone: the sending account is still classical.
    let migration = signed_transfer(&legacy, &upgraded.address, balance - TX_FEE, 1);
    state
        .apply_transaction(&migration, 2)
        .expect("moving a legacy balance to a hkq address is an ordinary transfer");
    assert_eq!(state.balance_of(&upgraded.address), balance - TX_FEE);
    assert_eq!(state.balance_of(&legacy.address), 0);

    // And the balance is now behind both schemes — it moves only with an
    // ML-DSA signature as well, which the old key could never produce.
    let spend = hybrid_transfer(&upgraded, &legacy.address, UNITS_PER_HKM, 1);
    state
        .apply_transaction(&spend, 3)
        .expect("the upgraded account should spend under both schemes");
}

/// The core claim. A working ECDSA signature — everything a broken
/// secp256k1 hands an attacker — must not move a hybrid account.
#[test]
fn a_broken_secp256k1_alone_cannot_spend_a_hybrid_account() {
    let (mut state, treasury) = chain();
    let victim = hybrid_account(9);
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &victim.address,
        100 * UNITS_PER_HKM,
        1,
    );
    let before = state.balance_of(&victim.address);

    // The attacker signs with the victim's classical key, which they now
    // have, and simply omits the post-quantum half.
    let mut tx = hybrid_transfer(&victim, &attacker.address, 50 * UNITS_PER_HKM, 1);
    tx.pq_signature = None;
    tx.pq_public_key = None;

    assert!(
        state.apply_transaction(&tx, 2).is_err(),
        "a hybrid account was drained with a classical signature alone"
    );
    assert_eq!(state.balance_of(&victim.address), before);
    assert_eq!(state.balance_of(&attacker.address), 0);
}

/// **The attack the hybrid scheme exists to stop, run the way a real
/// adversary would run it.**
///
/// The test above hands the attacker the victim's classical key and then has
/// them *omit* the post-quantum signature. A quantum adversary would not do
/// that. It would run Shor's algorithm on the secp256k1 public key that every
/// transaction publishes, recover that private key, and then compute the
/// ML-DSA key from it — including by running this chain's own derivation,
/// which is public code.
///
/// The first implementation lost outright to this. It used the account's
/// 32-byte secret directly as the secp256k1 private key and derived the
/// ML-DSA seed by hashing that same secret, so the value Shor recovered *was*
/// the input to the post-quantum derivation. One break yielded both
/// signatures, every check passed, and the second scheme protected nothing.
/// This test fails on that code and passes on this one.
#[test]
fn a_recovered_secp256k1_key_cannot_spend_a_hybrid_account() {
    let (mut state, treasury) = chain();
    let victim = hybrid_account(9);
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &victim.address,
        100 * UNITS_PER_HKM,
        1,
    );
    let before = state.balance_of(&victim.address);

    // Exactly what Shor's algorithm yields from the victim's published
    // public key, and nothing else. If this were the master seed, the
    // adversary would already hold everything.
    let recovered = hybrid::ecdsa_secret_hex(&victim.private_key).unwrap();
    assert_eq!(
        pos::derive_public_key(&recovered).unwrap(),
        victim.public_key,
        "this is not modelling a real key recovery"
    );
    assert_ne!(
        recovered, victim.private_key,
        "the master seed is still the account's ECDSA private key"
    );

    // The adversary runs the chain's own derivation on what it holds. This
    // must not land on the victim's ML-DSA key.
    let forged_pq_public_key = pq::derive_pq_public_key(&recovered).unwrap();
    assert_ne!(
        forged_pq_public_key, victim.pq_public_key,
        "the ML-DSA key was computable from the recovered secp256k1 key"
    );

    let chain_id = hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
    let amount = 50 * UNITS_PER_HKM;
    let message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::transfer_signing_message(&victim.address, &attacker.address, amount, 1),
    );
    let build = |pq_public_key: &str, pq_signature: &str| {
        let mut tx = Transaction::new(
            Some(victim.address.clone()),
            attacker.address.clone(),
            amount,
            TransactionType::Transfer,
        )
        .for_chain(chain_id);
        tx.nonce = 1;
        // A genuine ECDSA signature over the exact message, under the
        // victim's real classical key. Game over for a classical account.
        tx.public_key = Some(victim.public_key.clone());
        tx.signature = Some(pos::sign_message(&message, &recovered).unwrap());
        tx.pq_public_key = Some(pq_public_key.to_string());
        tx.pq_signature = Some(pq_signature.to_string());
        tx
    };

    // Best forgery available: the victim's real classical signature beside an
    // ML-DSA signature under the key the adversary could derive.
    let derived_half = pq::sign_message(&message, &recovered).unwrap();
    assert!(
        state
            .apply_transaction(&build(&forged_pq_public_key, &derived_half), 2)
            .is_err(),
        "a recovered secp256k1 key was enough to spend a hybrid account"
    );

    // And naming the victim's real ML-DSA key does not help, because the
    // adversary cannot sign for it.
    assert!(state
        .apply_transaction(&build(&victim.pq_public_key, &derived_half), 2)
        .is_err());

    assert_eq!(state.balance_of(&victim.address), before);
    assert_eq!(state.balance_of(&attacker.address), 0);
}

/// The same recovery, against a hybrid validator's stake.
///
/// A validator's keys sit in the on-chain staker set permanently, which makes
/// them the most exposed keys on the chain — and a stake is the largest
/// single balance an attacker could aim at.
#[test]
fn a_recovered_secp256k1_key_cannot_unbond_a_hybrid_validators_stake() {
    let (mut state, treasury) = chain();
    let validator = hybrid_account(11);
    fund(
        &mut state,
        &treasury,
        &validator.address,
        MIN_VALIDATOR_STAKE + 20 * UNITS_PER_HKM + TX_FEE * 4,
        1,
    );

    let chain_id = hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
    let bond = MIN_VALIDATOR_STAKE + 10 * UNITS_PER_HKM;
    let mut stake = Transaction::new(
        Some(validator.address.clone()),
        STAKING_POOL_ACCOUNT.to_string(),
        bond,
        TransactionType::Stake,
    )
    .for_chain(chain_id);
    stake.nonce = 1;
    stake.vrf_public_key = Some(validator.vrf_public_key.clone());
    let stake_message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::stake_signing_message(&validator.address, bond, 1, &validator.vrf_public_key),
    );
    let signed = hybrid::sign_message(&stake_message, &validator.private_key).unwrap();
    stake.public_key = Some(validator.public_key.clone());
    stake.signature = Some(signed.signature);
    stake.pq_public_key = Some(validator.pq_public_key.clone());
    stake.pq_signature = Some(signed.pq_signature);
    state
        .apply_transaction(&stake, 2)
        .expect("a hybrid validator should be able to bond");

    // Shor's algorithm against the key in the staker set.
    let recovered = hybrid::ecdsa_secret_hex(&validator.private_key).unwrap();
    let withdraw_message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::withdraw_signing_message(&validator.address, bond, 2),
    );
    let mut withdraw = Transaction::new(
        Some(validator.address.clone()),
        validator.address.clone(),
        bond,
        TransactionType::Withdraw,
    )
    .for_chain(chain_id);
    withdraw.nonce = 2;
    withdraw.public_key = Some(validator.public_key.clone());
    withdraw.signature = Some(pos::sign_message(&withdraw_message, &recovered).unwrap());
    withdraw.pq_public_key = Some(pq::derive_pq_public_key(&recovered).unwrap());
    withdraw.pq_signature = Some(pq::sign_message(&withdraw_message, &recovered).unwrap());

    assert!(
        state.apply_transaction(&withdraw, 3).is_err(),
        "a recovered secp256k1 key was enough to unbond a hybrid validator's stake"
    );
    assert_eq!(
        state.stakers.get(&validator.address).map(|info| info.stake),
        Some(bond),
        "the stake moved despite the refusal"
    );
}

/// Same attacker, now supplying an ML-DSA key of their own alongside the
/// victim's classical key. The address commits to both keys, so this names a
/// different account entirely.
#[test]
fn substituting_a_post_quantum_key_does_not_reach_the_victims_account() {
    let (mut state, treasury) = chain();
    let victim = hybrid_account(9);
    let attacker = hybrid_account(10);
    fund(
        &mut state,
        &treasury,
        &victim.address,
        100 * UNITS_PER_HKM,
        1,
    );
    let before = state.balance_of(&victim.address);

    let chain_id = hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
    let mut tx = Transaction::new(
        Some(victim.address.clone()),
        attacker.address.clone(),
        50 * UNITS_PER_HKM,
        TransactionType::Transfer,
    )
    .for_chain(chain_id);
    tx.nonce = 1;
    let message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::transfer_signing_message(
            &victim.address,
            &attacker.address,
            50 * UNITS_PER_HKM,
            1,
        ),
    );
    // Victim's classical key (broken, so the attacker has it) + attacker's
    // own post-quantum key. Both signatures are genuine for their own keys.
    tx.public_key = Some(victim.public_key.clone());
    tx.signature = Some(pos::sign_message(&message, &victim.private_key).unwrap());
    tx.pq_public_key = Some(attacker.pq_public_key.clone());
    tx.pq_signature = Some(pq::sign_message(&message, &attacker.private_key).unwrap());

    assert!(
        state.apply_transaction(&tx, 2).is_err(),
        "a substituted post-quantum key was accepted for the victim's address"
    );
    assert_eq!(state.balance_of(&victim.address), before);
}

/// And the converse: a broken ML-DSA is not enough either. The account is
/// safe while EITHER scheme holds, which is the whole point of hybrid.
#[test]
fn a_broken_ml_dsa_alone_cannot_spend_a_hybrid_account() {
    let (mut state, treasury) = chain();
    let victim = hybrid_account(9);
    let attacker = account(2);
    fund(
        &mut state,
        &treasury,
        &victim.address,
        100 * UNITS_PER_HKM,
        1,
    );
    let before = state.balance_of(&victim.address);

    let mut tx = hybrid_transfer(&victim, &attacker.address, 50 * UNITS_PER_HKM, 1);
    // Genuine ML-DSA signature; the classical half is garbage.
    tx.signature = Some("00".repeat(64));

    assert!(state.apply_transaction(&tx, 2).is_err());
    assert_eq!(state.balance_of(&victim.address), before);
}

/// A classical account must not be able to carry post-quantum fields. They
/// are outside what its signature covers, so accepting them would give one
/// authorized transaction more than one valid encoding — and a different
/// transaction id for the same intent.
#[test]
fn a_classical_transaction_carrying_post_quantum_fields_is_refused() {
    let (mut state, treasury) = chain();
    let alice = account(4);
    let bob = account(5);
    fund(
        &mut state,
        &treasury,
        &alice.address,
        100 * UNITS_PER_HKM,
        1,
    );

    let mut tx = signed_transfer(&alice, &bob.address, 10 * UNITS_PER_HKM, 1);
    tx.pq_public_key = Some(hybrid_account(9).pq_public_key);
    tx.pq_signature = Some("00".repeat(3309));

    assert!(
        state.apply_transaction(&tx, 2).is_err(),
        "a classical transaction smuggled post-quantum fields past verification"
    );
    assert_eq!(state.balance_of(&bob.address), 0);
}

/// A validator's key is the longest-lived key on the chain: it sits in
/// `StakeInfo` in public for as long as the stake does. Unbonding must
/// therefore need the post-quantum half too, or a broken secp256k1 takes the
/// whole stake even though it could not touch the balance.
#[test]
fn a_broken_secp256k1_alone_cannot_unbond_a_hybrid_validators_stake() {
    let (mut state, treasury) = chain();
    let validator = hybrid_account(9);
    let stake = MIN_VALIDATOR_STAKE + 10 * UNITS_PER_HKM;
    fund(
        &mut state,
        &treasury,
        &validator.address,
        stake + TX_FEE * 4,
        1,
    );

    // Bond, signed properly under both schemes.
    let chain_id = hikmalayer::blockchain::state::DEFAULT_CHAIN_ID;
    let mut bond = Transaction::new(
        Some(validator.address.clone()),
        STAKING_POOL_ACCOUNT.to_string(),
        stake,
        TransactionType::Stake,
    )
    .for_chain(chain_id);
    bond.nonce = 1;
    bond.vrf_public_key = Some(validator.vrf_public_key.clone());
    let message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::stake_signing_message(
            &validator.address,
            stake,
            1,
            &validator.vrf_public_key,
        ),
    );
    let signed = hybrid::sign_message(&message, &validator.private_key).unwrap();
    bond.public_key = Some(validator.public_key.clone());
    bond.signature = Some(signed.signature);
    bond.pq_public_key = Some(validator.pq_public_key.clone());
    bond.pq_signature = Some(signed.pq_signature);
    state
        .apply_transaction(&bond, 2)
        .expect("bonding should succeed");

    // The chain must have recorded the post-quantum key with the stake.
    assert_eq!(
        state.stakers[&validator.address].pq_public_key, validator.pq_public_key,
        "the validator's post-quantum key was not registered on chain"
    );

    // Attacker holds the broken classical key and signs a full withdrawal.
    let mut exit = Transaction::new(
        Some(validator.address.clone()),
        validator.address.clone(),
        stake,
        TransactionType::Withdraw,
    )
    .for_chain(chain_id);
    exit.nonce = 2;
    let exit_message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::withdraw_signing_message(&validator.address, stake, 2),
    );
    exit.public_key = Some(validator.public_key.clone());
    exit.signature = Some(pos::sign_message(&exit_message, &validator.private_key).unwrap());
    // No post-quantum signature: this is exactly what a quantum adversary
    // can produce.

    assert!(
        state.apply_transaction(&exit, 3).is_err(),
        "a hybrid validator's stake was unbonded with a classical signature alone"
    );
    assert_eq!(state.stakers[&validator.address].stake, stake);

    // With both halves, the same withdrawal goes through — the check is a
    // real gate, not a blanket refusal.
    let both = hybrid::sign_message(&exit_message, &validator.private_key).unwrap();
    exit.signature = Some(both.signature);
    exit.pq_signature = Some(both.pq_signature);
    state
        .apply_transaction(&exit, 3)
        .expect("a fully signed hybrid withdrawal should succeed");
    assert_eq!(state.stakers[&validator.address].stake, 0);
}

/// A hybrid address must not be spendable by the classical account derived
/// from the same key: they are two different accounts.
#[test]
fn the_classical_twin_of_a_hybrid_key_cannot_spend_it() {
    let (mut state, treasury) = chain();
    let hybrid_side = hybrid_account(9);
    let classical_side = account(9);
    assert_ne!(hybrid_side.address, classical_side.address);
    fund(
        &mut state,
        &treasury,
        &hybrid_side.address,
        100 * UNITS_PER_HKM,
        1,
    );

    // Spend from the hybrid address using the classical account's encoding.
    let mut tx = signed_transfer(&classical_side, &account(2).address, 10 * UNITS_PER_HKM, 1);
    tx.from = Some(hybrid_side.address.clone());

    assert!(state.apply_transaction(&tx, 2).is_err());
    assert_eq!(state.balance_of(&hybrid_side.address), 100 * UNITS_PER_HKM);
}

/// Both signatures must cover the SAME message. Signing one amount
/// classically and another post-quantum must not authorize either.
#[test]
fn the_two_signatures_must_cover_the_same_message() {
    let (mut state, treasury) = chain();
    let alice = hybrid_account(9);
    let bob = account(3);
    fund(
        &mut state,
        &treasury,
        &alice.address,
        100 * UNITS_PER_HKM,
        1,
    );

    let mut tx = hybrid_transfer(&alice, &bob.address, 10 * UNITS_PER_HKM, 1);
    // Post-quantum signature over a much larger transfer.
    let other = Transaction::scoped_signing_message(
        hikmalayer::blockchain::state::DEFAULT_CHAIN_ID,
        &Transaction::transfer_signing_message(&alice.address, &bob.address, 90 * UNITS_PER_HKM, 1),
    );
    tx.pq_signature = Some(pq::sign_message(&other, &alice.private_key).unwrap());

    assert!(state.apply_transaction(&tx, 2).is_err());
    assert_eq!(state.balance_of(&bob.address), 0);
}

/// Network scoping applies to the post-quantum half too: a hybrid
/// transaction signed for a testnet must be inert on mainnet, both halves.
#[test]
fn a_hybrid_signature_does_not_replay_across_networks() {
    let (mut mainnet, treasury) = chain_named("hikmalayer-mainnet");
    let alice = hybrid_account(9);
    let bob = account(3);
    let fund_tx = signed_transfer_on(
        "hikmalayer-mainnet",
        &treasury,
        &alice.address,
        100 * UNITS_PER_HKM,
        1,
    );
    mainnet.apply_transaction(&fund_tx, 1).unwrap();

    // Signed for a different network, everything else identical.
    let chain_id = "hikmalayer-testnet";
    let mut tx = Transaction::new(
        Some(alice.address.clone()),
        bob.address.clone(),
        10 * UNITS_PER_HKM,
        TransactionType::Transfer,
    )
    .for_chain(chain_id);
    tx.nonce = 1;
    let message = Transaction::scoped_signing_message(
        chain_id,
        &Transaction::transfer_signing_message(&alice.address, &bob.address, 10 * UNITS_PER_HKM, 1),
    );
    let signed = hybrid::sign_message(&message, &alice.private_key).unwrap();
    tx.public_key = Some(alice.public_key.clone());
    tx.signature = Some(signed.signature);
    tx.pq_public_key = Some(alice.pq_public_key.clone());
    tx.pq_signature = Some(signed.pq_signature);

    assert!(
        tx.verify_authorization().is_ok(),
        "test setup: the transaction should be valid on its own network"
    );
    assert!(
        mainnet.apply_verified(&tx, 2).is_err(),
        "a hybrid transaction replayed onto another network"
    );
    assert_eq!(mainnet.balance_of(&bob.address), 0);
}

// ===================================================================
// Encoding canonicality
// ===================================================================

/// One authorized transaction must have exactly ONE valid on-wire form.
///
/// secp256k1 accepts a 33-byte compressed encoding of the same key. It hashes
/// to the same address and verifies the same signatures, so before this was
/// fixed a relay could re-encode `public_key` on a transaction it was passing
/// along and produce a *different* transaction id that was equally valid. The
/// sender would watch an id that never confirmed while an identical transfer
/// landed under another. It is the malleability class that caused years of
/// grief on Bitcoin, and the chain already refuses the same trick with the
/// post-quantum fields.
#[test]
fn a_compressed_public_key_is_not_a_second_spelling_of_an_account() {
    let (mut state, treasury) = chain();
    let alice = account(4);
    let bob = account(5);
    fund(
        &mut state,
        &treasury,
        &alice.address,
        100 * UNITS_PER_HKM,
        1,
    );

    let compressed = {
        let bytes = hex::decode(&alice.public_key).unwrap();
        hex::encode(
            secp256k1::PublicKey::from_slice(&bytes)
                .unwrap()
                .serialize(),
        )
    };
    assert_ne!(compressed, alice.public_key);
    // It really is the same key: this is why it was dangerous.
    assert!(pos::verify_message(
        "probe",
        &compressed,
        &pos::sign_message("probe", &alice.private_key).unwrap()
    ));

    let mut tx = signed_transfer(&alice, &bob.address, 10 * UNITS_PER_HKM, 1);
    tx.public_key = Some(compressed);

    assert!(
        state.apply_transaction(&tx, 2).is_err(),
        "a compressed public key gave the account a second valid encoding"
    );
    assert_eq!(state.balance_of(&bob.address), 0);

    // The canonical form still works, so this is a rule about spelling and
    // not a blanket refusal.
    let honest = signed_transfer(&alice, &bob.address, 10 * UNITS_PER_HKM, 1);
    state
        .apply_transaction(&honest, 2)
        .expect("the canonical form must still work");
}

/// Upper-case hex decodes to the same bytes, so it is the same problem.
#[test]
fn an_upper_case_public_key_is_not_a_second_spelling_of_an_account() {
    let (mut state, treasury) = chain();
    let alice = account(4);
    let bob = account(5);
    fund(
        &mut state,
        &treasury,
        &alice.address,
        100 * UNITS_PER_HKM,
        1,
    );

    let mut tx = signed_transfer(&alice, &bob.address, 10 * UNITS_PER_HKM, 1);
    tx.public_key = Some(alice.public_key.to_uppercase());

    assert!(state.apply_transaction(&tx, 2).is_err());
    assert_eq!(state.balance_of(&bob.address), 0);
}

/// The same rule on the hybrid side, where the address hashes both keys.
#[test]
fn a_hybrid_address_has_one_spelling_of_each_key() {
    let victim = hybrid_account(9);
    let compressed = {
        let bytes = hex::decode(&victim.public_key).unwrap();
        hex::encode(
            secp256k1::PublicKey::from_slice(&bytes)
                .unwrap()
                .serialize(),
        )
    };
    assert!(
        hybrid::derive_hybrid_address(&compressed, &victim.pq_public_key).is_err(),
        "a compressed key produced a hybrid address"
    );
    assert!(
        hybrid::derive_hybrid_address(&victim.public_key, &victim.pq_public_key.to_uppercase())
            .is_err(),
        "an upper-case post-quantum key produced a hybrid address"
    );
    // And the canonical pair still derives the account it always did.
    assert_eq!(
        hybrid::derive_hybrid_address(&victim.public_key, &victim.pq_public_key).unwrap(),
        victim.address
    );
}

/// A validator's post-quantum block signature must not double as an account
/// authorization, and vice versa. The classical scheme separates the two by
/// construction (raw digest vs. prefixed message); the post-quantum half has
/// to separate them explicitly or the separation is only an accident of what
/// today's canonical messages happen to look like.
#[test]
fn a_post_quantum_block_signature_is_not_an_account_authorization() {
    let validator = hybrid_account(9);
    let block_hash = "00".repeat(32);

    let block_sig = pq::sign_block_hash(&block_hash, &validator.private_key).unwrap();
    let message_sig = pq::sign_message(&block_hash, &validator.private_key).unwrap();
    assert_ne!(block_sig, message_sig, "block and message domains collide");

    // Neither signature is valid in the other's domain.
    assert!(!pq::verify_message(
        &block_hash,
        &validator.pq_public_key,
        &block_sig
    ));
    assert!(!pq::verify_block_signature(
        &block_hash,
        &validator.pq_public_key,
        &message_sig
    ));
    // Each is valid in its own.
    assert!(pq::verify_block_signature(
        &block_hash,
        &validator.pq_public_key,
        &block_sig
    ));
    assert!(pq::verify_message(
        &block_hash,
        &validator.pq_public_key,
        &message_sig
    ));
}

//! Resolving a node's configuration into a genesis block.
//!
//! # Why this is a module and not a few lines in `main`
//!
//! It used to be a `match` in `main.rs` with three arms, each calling a
//! nine-argument constructor. The dev-default arm passed literals, and so
//! silently dropped `require_hybrid`, the supply, the VRF key and the
//! post-quantum key. A node started with `GENESIS_REQUIRE_HYBRID=1` and no
//! treasury address printed
//!
//! ```text
//! 🛡️  This network requires quantum-ready (hkq) accounts at genesis.
//! ```
//!
//! and then accepted and executed classical transactions, because the flag
//! never reached the state. The node asserted a security property it was not
//! enforcing, which is worse than enforcing nothing: it stops people looking.
//!
//! Two things keep that from recurring. Resolution happens **once**, so a
//! parameter added later cannot be forgotten on one path. And it lives in the
//! library behind a plain function over an explicit struct, so it is
//! **testable** — the previous version was in a binary with no tests, which
//! is why a green suite said nothing about it.
//!
//! Nothing here reads the environment. `main` does that and hands the values
//! over, so these tests need no environment variables and cannot race each
//! other.

use crate::blockchain::chain::{
    default_genesis_treasury, default_genesis_validator_public_key,
    default_genesis_validator_vrf_public_key, Blockchain, DEFAULT_GENESIS_SUPPLY,
};
use crate::blockchain::state::DEFAULT_CHAIN_ID;
use crate::consensus::{hybrid, pos};

/// Everything a node can be told about its network's genesis.
///
/// `None` means "not configured" throughout; the dev defaults apply only
/// where that is safe, and never for the VRF key of a configured network.
#[derive(Debug, Default, Clone)]
pub struct GenesisEnv {
    pub chain_id: Option<String>,
    pub treasury: Option<String>,
    pub validator_public_key: Option<String>,
    pub vrf_public_key: Option<String>,
    pub pq_public_key: Option<String>,
    /// The Ecosystem/Protocol treasury, which takes half of every block
    /// reward for the life of the chain. `None` keeps the pre-split
    /// behaviour where the founder treasury receives the whole reward.
    pub protocol_treasury: Option<String>,
    pub supply: Option<u64>,
    pub allowlist: Vec<String>,
    pub require_hybrid: bool,
}

/// What resolution decided, alongside the chain, so `main` can report it.
#[derive(Debug)]
pub struct ResolvedGenesis {
    pub chain: Blockchain,
    /// True when no treasury or validator key was configured and the
    /// well-known dev genesis was used. Worth saying out loud at startup.
    pub using_dev_genesis: bool,
}

/// Build the genesis chain, or explain why the configuration is unusable.
///
/// The error is a configuration fault, not a runtime one: the caller should
/// print it and refuse to start rather than launch a network whose posture
/// does not match what it advertises.
pub fn resolve(env: GenesisEnv, difficulty: usize) -> Result<ResolvedGenesis, String> {
    let chain_id = env
        .chain_id
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_CHAIN_ID.to_string());

    // Who genesis funds and seats.
    let (treasury, validator_public_key, using_dev_genesis) = match (
        env.treasury.filter(|v| !v.is_empty()),
        env.validator_public_key.filter(|v| !v.is_empty()),
    ) {
        (Some(treasury), validator_public_key) => (treasury, validator_public_key, false),
        (None, Some(validator_public_key)) => {
            let treasury = pos::derive_address(&validator_public_key).map_err(|err| {
                format!("GENESIS_VALIDATOR_PUBLIC_KEY is not a usable key: {}", err)
            })?;
            (treasury, Some(validator_public_key), false)
        }
        (None, None) => (
            default_genesis_treasury(),
            default_genesis_validator_public_key(),
            true,
        ),
    };

    // A quantum-ready network cannot be led by a classical validator.
    //
    // `require_hybrid` makes the state machine reject classical senders, and
    // a Stake transaction is a transaction — so every validator that joins
    // LATER is necessarily `hkq…`. The genesis validator is the exception,
    // because it is seated directly. Left alone the result is a network that
    // refuses classical transactions while every one of its blocks is sealed
    // with ECDSA alone, which a quantum adversary forges outright: the
    // validator's sr25519 VRF key is equally exposed. The flag's whole
    // promise, absent at the one account that produces every block.
    //
    // Refusing is consistent with what the chain already does for a hybrid
    // genesis validator missing its ML-DSA key — it declines to seat it, on
    // the stated grounds that halting beats "a validator whose protection is
    // not what its address advertises". Catching it here is far more useful
    // than a chain that seats nobody and then produces no blocks for reasons
    // nobody can see.
    if env.require_hybrid && !hybrid::is_hybrid_address(&treasury) {
        let mut message = format!(
            "GENESIS_REQUIRE_HYBRID is set, but the genesis validator and treasury '{}' is a \
             classical (hkm…) address. This network would reject classical transactions while \
             its own block producer signed with ECDSA alone — the exact protection the flag \
             claims to provide, absent at the account that starts with the entire supply.",
            treasury
        );
        if using_dev_genesis {
            message.push_str(
                " The DEV genesis treasury is classical, so GENESIS_REQUIRE_HYBRID cannot be \
                 used with it: generate a hkq… identity with `hikma-wallet keygen` and set \
                 GENESIS_TREASURY_ADDRESS, GENESIS_VALIDATOR_PUBLIC_KEY, \
                 GENESIS_VALIDATOR_VRF_PUBLIC_KEY and GENESIS_VALIDATOR_PQ_PUBLIC_KEY.",
            );
        } else {
            message.push_str(
                " Set a hkq… GENESIS_TREASURY_ADDRESS with its matching \
                 GENESIS_VALIDATOR_PQ_PUBLIC_KEY, or unset GENESIS_REQUIRE_HYBRID.",
            );
        }
        return Err(message);
    }

    // The Ecosystem/Protocol treasury takes half of every block reward for
    // the life of the chain, so it accumulates more value than any other
    // account except the founder treasury. A classical one on a
    // quantum-ready network is exactly the gap finding 21 closed at the
    // genesis validator, reopened at the second-largest holder — and unlike
    // a user account it can never migrate, because nothing can sign for a
    // protocol-owned address.
    let protocol_treasury = env.protocol_treasury.filter(|value| !value.is_empty());
    if env.require_hybrid {
        if let Some(address) = protocol_treasury.as_deref() {
            if !hybrid::is_hybrid_address(address) {
                return Err(format!(
                    "GENESIS_REQUIRE_HYBRID is set, but GENESIS_PROTOCOL_TREASURY '{}' is a \
                     classical (hkm…) address. That account receives half of every block reward \
                     for the life of the chain and can never migrate, so its balance would be \
                     protected by ECDSA alone on a network that admits nothing classical. Set a \
                     hkq… address, or unset GENESIS_REQUIRE_HYBRID.",
                    address
                ));
            }
        }
    }

    // A configured network that omits its VRF key must NOT inherit the dev
    // one. That key is public, so anyone could forge the genesis validator's
    // VRF proofs — and leader election is exactly what VRF proofs decide.
    let vrf_public_key = env
        .vrf_public_key
        .filter(|v| !v.is_empty())
        .or(if using_dev_genesis {
            default_genesis_validator_vrf_public_key()
        } else {
            None
        });

    // One construction, every parameter, no path that can drop one.
    let chain = Blockchain::new_with_genesis_on_chain(
        chain_id,
        difficulty,
        treasury.clone(),
        protocol_treasury,
        validator_public_key,
        vrf_public_key,
        env.supply.unwrap_or(DEFAULT_GENESIS_SUPPLY),
        env.allowlist,
        env.require_hybrid,
        env.pq_public_key.filter(|v| !v.is_empty()),
    );

    // A genesis with no seated validator is a chain that can never produce a
    // block — and, because a Stake transaction needs a block to be included
    // in, one that can never be repaired. It is not recoverable by staking
    // later: there is no leader to include the stake.
    //
    // Genesis seating declines a treasury whose registered keys do not match
    // what its address claims, which is correct. It was documented as a
    // "loud" outcome; it was not. The node started, mined nothing, and said
    // nothing — the single worst way for a misconfiguration to present.
    //
    // This is checked on the built chain rather than on the inputs, so it
    // holds for every reason seating can decline, including ones added later.
    if chain.state.stakers.is_empty() {
        return Err(format!(
            "The genesis state has no validator: the treasury '{}' was not seated, so this \
             network could never produce a block and could never be repaired by staking \
             later — a stake transaction needs a block producer to include it. The usual \
             cause is a hkq… treasury whose GENESIS_VALIDATOR_PQ_PUBLIC_KEY is missing or \
             does not belong to that address; check it against `hikma-wallet identity`.",
            treasury
        ));
    }

    Ok(ResolvedGenesis {
        chain,
        using_dev_genesis,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockchain::state::GENESIS_VALIDATOR_STAKE;

    /// A hybrid genesis identity, derived rather than hardcoded.
    fn hybrid_identity(seed: u8) -> (String, String, String, String) {
        let master_seed = hex::encode([seed; 32]);
        let keys = hybrid::SigningKeys::hybrid(&master_seed).unwrap();
        (
            keys.address.clone(),
            keys.public_key.clone(),
            keys.pq_public_key.clone().unwrap(),
            keys.vrf_public_key.clone(),
        )
    }

    fn hybrid_env(seed: u8, require_hybrid: bool) -> GenesisEnv {
        let (address, public_key, pq_public_key, vrf_public_key) = hybrid_identity(seed);
        GenesisEnv {
            treasury: Some(address),
            validator_public_key: Some(public_key),
            pq_public_key: Some(pq_public_key),
            vrf_public_key: Some(vrf_public_key),
            require_hybrid,
            ..GenesisEnv::default()
        }
    }

    /// **V1.** Every parameter must reach the chain on every path.
    ///
    /// `require_hybrid` was dropped on the dev-default path, so a node
    /// announced a quantum-ready network and then accepted classical
    /// transactions. This asserts each value survives, which is the property
    /// the old nine-positional-argument `match` could not guarantee.
    #[test]
    fn every_configured_parameter_reaches_the_chain() {
        let (address, public_key, pq_public_key, vrf_public_key) = hybrid_identity(3);
        let (protocol, _, _, _) = hybrid_identity(4);
        let resolved = resolve(
            GenesisEnv {
                chain_id: Some("audit-net".to_string()),
                treasury: Some(address.clone()),
                validator_public_key: Some(public_key.clone()),
                vrf_public_key: Some(vrf_public_key.clone()),
                pq_public_key: Some(pq_public_key.clone()),
                protocol_treasury: Some(protocol.clone()),
                supply: Some(4_242_000_000),
                allowlist: vec![address.clone()],
                require_hybrid: true,
            },
            2,
        )
        .expect("a fully configured hybrid genesis must be accepted");

        let chain = resolved.chain;
        assert!(!resolved.using_dev_genesis);
        assert_eq!(chain.state.chain_id, "audit-net");
        assert_eq!(chain.genesis_supply, 4_242_000_000);
        assert_eq!(chain.genesis_treasury, address);
        assert_eq!(chain.genesis_validator_pq_public_key, Some(pq_public_key));
        assert_eq!(chain.genesis_validator_vrf_public_key, Some(vrf_public_key));
        assert_eq!(chain.genesis_validator_allowlist, vec![address.clone()]);
        assert!(
            chain.state.require_hybrid_signatures,
            "GENESIS_REQUIRE_HYBRID did not reach the state"
        );
        // The validator must actually be seated, with its ML-DSA key.
        assert_eq!(
            chain.state.stakers[&address].pq_public_key,
            chain.genesis_validator_pq_public_key.clone().unwrap()
        );
        // The Ecosystem/Protocol treasury reaches the state too: it takes
        // half of every block reward, so dropping it silently would send the
        // whole emission to the founder treasury instead.
        assert_eq!(
            chain.state.protocol_treasury.as_deref(),
            Some(protocol.as_str()),
            "GENESIS_PROTOCOL_TREASURY did not reach the state"
        );
    }

    /// A genesis bond must be clamped to the balance it is taken from.
    ///
    /// With a Protocol Treasury configured the founder treasury receives
    /// only 2/3 of the supply, but the bond was clamped against the *whole*
    /// supply — so any network whose `GENESIS_VALIDATOR_STAKE` fell between
    /// the founder's share and the total underflowed and panicked at
    /// genesis, before a single block existed. Mainnet's 15B supply hides
    /// it; a testnet or dev chain does not.
    #[test]
    fn a_genesis_bond_is_clamped_to_the_founders_share_not_the_supply() {
        let (address, public_key, pq_public_key, vrf_public_key) = hybrid_identity(9);
        let (protocol, _, _, _) = hybrid_identity(10);
        // Supply chosen so the founder's 2/3 share is BELOW the genesis
        // bond while the supply itself is above it — the exact window.
        let supply = GENESIS_VALIDATOR_STAKE + GENESIS_VALIDATOR_STAKE / 4;
        assert!((supply / 3) * 2 < GENESIS_VALIDATOR_STAKE);

        let resolved = resolve(
            GenesisEnv {
                chain_id: Some("small-net".to_string()),
                treasury: Some(address.clone()),
                validator_public_key: Some(public_key),
                vrf_public_key: Some(vrf_public_key),
                pq_public_key: Some(pq_public_key),
                protocol_treasury: Some(protocol.clone()),
                supply: Some(supply),
                require_hybrid: true,
                ..GenesisEnv::default()
            },
            2,
        )
        .expect("a small quantum-ready network must resolve, not panic");

        let state = &resolved.chain.state;
        // Supply is conserved and nothing wrapped: the bond came out of the
        // founder's share, so the staker's bond plus every balance still
        // sums to the configured supply.
        let staked = state.stakers[&address].stake;
        let total: u64 = state.balances.values().sum();
        assert_eq!(total, supply, "genesis supply was not conserved");
        assert!(
            staked <= (supply / 3) * 2,
            "bond exceeded the founder share"
        );
        assert_eq!(state.balances[&protocol], supply - (supply / 3) * 2);
    }

    /// The Ecosystem/Protocol treasury is held to the same posture as every
    /// other account on a quantum-ready network.
    ///
    /// It receives half of every block reward for the life of the chain, so
    /// it accumulates more value than any account except the founder
    /// treasury — and unlike a user account it can never migrate, because
    /// nothing can sign for a protocol-owned address. A classical one is
    /// finding 21's gap reopened at the second-largest holder.
    #[test]
    fn requiring_hybrid_with_a_classical_protocol_treasury_is_refused() {
        let (address, public_key, pq_public_key, vrf_public_key) = hybrid_identity(6);
        let env = |protocol: Option<String>| GenesisEnv {
            chain_id: Some("protocol-posture".to_string()),
            treasury: Some(address.clone()),
            validator_public_key: Some(public_key.clone()),
            vrf_public_key: Some(vrf_public_key.clone()),
            pq_public_key: Some(pq_public_key.clone()),
            protocol_treasury: protocol,
            require_hybrid: true,
            ..GenesisEnv::default()
        };

        let err = resolve(
            env(Some(
                "hkm0000000000000000000000000000000000000000".to_string(),
            )),
            2,
        )
        .expect_err("a classical protocol treasury must be refused");
        assert!(err.contains("GENESIS_PROTOCOL_TREASURY"), "{}", err);

        // A quantum-ready one is accepted, and an absent one is fine: that is
        // the pre-split chain where the founder treasury takes the whole
        // reward, and there is no second account to protect.
        let (protocol, _, _, _) = hybrid_identity(7);
        resolve(env(Some(protocol)), 2).expect("a hkq protocol treasury must be accepted");
        resolve(env(None), 2).expect("no protocol treasury must remain valid");
        resolve(env(Some(String::new())), 2).expect("an empty value means unset");
    }

    /// **V1, the exact bug.** The dev-default path dropped the flag.
    ///
    /// With no treasury configured, resolution previously fell through to a
    /// constructor call that passed `false` for `require_hybrid`, and the
    /// node launched a classical network while printing that it required
    /// quantum-ready accounts. It must now refuse instead — the DEV treasury
    /// is classical, so the two settings cannot both hold.
    #[test]
    fn requiring_hybrid_with_the_dev_genesis_is_refused_not_ignored() {
        let err = resolve(
            GenesisEnv {
                require_hybrid: true,
                ..GenesisEnv::default()
            },
            2,
        )
        .expect_err("GENESIS_REQUIRE_HYBRID was silently ignored on the dev path");
        assert!(err.contains("classical"), "{}", err);
        assert!(err.contains("DEV genesis"), "{}", err);
    }

    /// **V2.** A classical treasury and a quantum-ready posture cannot hold
    /// together, however the treasury was configured.
    #[test]
    fn requiring_hybrid_with_a_configured_classical_treasury_is_refused() {
        let err = resolve(
            GenesisEnv {
                treasury: Some("hkm13320761030a4c59d96060708e2377bc4e936dee".to_string()),
                require_hybrid: true,
                ..GenesisEnv::default()
            },
            2,
        )
        .expect_err("a classical treasury was accepted on a quantum-ready network");
        assert!(err.contains("classical"), "{}", err);
        assert!(
            !err.contains("DEV genesis"),
            "wrong remedy for a configured network"
        );
    }

    /// The dev genesis still works, unchanged, when nothing is configured.
    #[test]
    fn the_dev_genesis_still_works_when_nothing_is_configured() {
        let resolved = resolve(GenesisEnv::default(), 2).expect("dev genesis must work");
        assert!(resolved.using_dev_genesis);
        assert!(!resolved.chain.state.require_hybrid_signatures);
        // It must be a usable chain: a seated validator with a VRF key.
        let treasury = resolved.chain.genesis_treasury.clone();
        let staker = &resolved.chain.state.stakers[&treasury];
        assert!(
            !staker.vrf_public_key.is_empty(),
            "dev validator has no VRF key"
        );
        assert!(
            staker.pq_public_key.is_empty(),
            "the dev genesis is classical"
        );
    }

    /// A configured network must not inherit the dev VRF key.
    ///
    /// That key is public. Inheriting it would let anyone forge the genesis
    /// validator's VRF proofs, and VRF proofs are what decide leader
    /// election — so the chain would have no leader election at all.
    #[test]
    fn a_configured_network_does_not_inherit_the_dev_vrf_key() {
        let (address, public_key, pq_public_key, _) = hybrid_identity(5);
        let resolved = resolve(
            GenesisEnv {
                treasury: Some(address.clone()),
                validator_public_key: Some(public_key),
                pq_public_key: Some(pq_public_key),
                vrf_public_key: None,
                ..GenesisEnv::default()
            },
            2,
        )
        .unwrap();
        assert_eq!(
            resolved.chain.genesis_validator_vrf_public_key, None,
            "a configured network inherited the well-known dev VRF key"
        );
        // Such a validator cannot be seated, because it has no VRF key, and
        // `validate_block_at` refuses a producer without one.
        assert!(
            resolved
                .chain
                .state
                .stakers
                .get(&address)
                .is_none_or(|info| info.vrf_public_key.is_empty()),
            "seated a validator with no verifiable VRF key"
        );
    }

    /// A genesis that seats nobody must be refused, not started.
    ///
    /// A `hkq…` treasury whose ML-DSA key is missing or belongs to another
    /// address is correctly *not* seated — a quantum-ready account whose
    /// blocks were protected by ECDSA alone is the gap hybrid exists to
    /// close. But the resulting chain has no validator, so it can never
    /// produce a block, and a Stake transaction can never be included
    /// because there is no leader to include it. The chain is bricked and,
    /// before this check, started in silence.
    #[test]
    fn a_genesis_that_seats_no_validator_is_refused() {
        let (address, public_key, pq_public_key, vrf_public_key) = hybrid_identity(7);
        let base = || GenesisEnv {
            chain_id: Some("seatless".to_string()),
            treasury: Some(address.clone()),
            validator_public_key: Some(public_key.clone()),
            vrf_public_key: Some(vrf_public_key.clone()),
            require_hybrid: true,
            ..GenesisEnv::default()
        };

        // No ML-DSA key at all.
        let err = resolve(base(), 2).expect_err("a seatless genesis must be refused");
        assert!(err.contains("no validator"), "{}", err);

        // An ML-DSA key that belongs to a different address.
        let (_, _, other_pq, _) = hybrid_identity(8);
        assert_ne!(other_pq, pq_public_key);
        let err = resolve(
            GenesisEnv {
                pq_public_key: Some(other_pq),
                ..base()
            },
            2,
        )
        .expect_err("a mismatched ML-DSA key must be refused");
        assert!(err.contains("no validator"), "{}", err);

        // The matching key resolves, and seats the validator.
        let resolved = resolve(
            GenesisEnv {
                pq_public_key: Some(pq_public_key.clone()),
                ..base()
            },
            2,
        )
        .expect("the correct ML-DSA key must resolve");
        assert_eq!(
            resolved.chain.state.stakers[&address].pq_public_key,
            pq_public_key
        );
    }

    /// Empty strings are "not configured", not configuration.
    ///
    /// `docker-compose.yml` forwards every GENESIS_* variable whether or not
    /// it is set, so unset values arrive as empty strings. Treating one as a
    /// real value would, for a treasury, derive an address from nothing.
    #[test]
    fn empty_environment_values_are_treated_as_unset() {
        let resolved = resolve(
            GenesisEnv {
                chain_id: Some(String::new()),
                treasury: Some(String::new()),
                validator_public_key: Some(String::new()),
                vrf_public_key: Some(String::new()),
                pq_public_key: Some(String::new()),
                ..GenesisEnv::default()
            },
            2,
        )
        .expect("blank values must fall back to the dev genesis");
        assert!(resolved.using_dev_genesis);
        assert_eq!(resolved.chain.state.chain_id, DEFAULT_CHAIN_ID);
        assert_eq!(resolved.chain.genesis_validator_pq_public_key, None);
    }

    /// A malformed validator key is a configuration error, not a panic.
    #[test]
    fn a_malformed_validator_key_is_reported() {
        let err = resolve(
            GenesisEnv {
                validator_public_key: Some("not-a-key".to_string()),
                ..GenesisEnv::default()
            },
            2,
        )
        .expect_err("a malformed validator key was accepted");
        assert!(err.contains("GENESIS_VALIDATOR_PUBLIC_KEY"), "{}", err);
    }

    /// The resolved chain must be internally consistent and replayable: the
    /// genesis state root is what every other node checks against.
    #[test]
    fn the_resolved_chain_replays_to_the_same_state_root() {
        let mut chain = resolve(hybrid_env(9, true), 2).unwrap().chain;
        let before = chain.state.state_root();
        chain.rebuild_state().unwrap();
        assert_eq!(before, chain.state.state_root());
        assert!(chain.state.require_hybrid_signatures);
        assert!(chain.is_valid());
    }
}

// src/auth/mod.rs
//
// Operator authority only: bearer tokens that gate admin and peer
// endpoints (see `token`). There is deliberately no session/login
// subsystem here. An earlier one (`/auth/nonce`, `/auth/verify`,
// `/auth/logout`, plus a JWT middleware wired to no route) was removed:
// it verified ECDSA signatures only, so `hkq…` accounts could not use it
// at all, and a post-quantum attacker who broke secp256k1 could have
// minted a session for any classical account. Account authority on this
// chain is per-transaction and scheme-aware (`consensus::hybrid`), never
// a bearer session token.
pub mod token;

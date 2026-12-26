//! Token custody, isolated behind one module (#852).
//!
//! Every interaction between the incentive pool and its pool token —
//! transfers in and out, balance reads, recipient-authorization checks,
//! interface probes and the bounded metadata policy — lives here. The CI
//! treasury-isolation gate asserts that no token client is constructed
//! anywhere else in this crate, so review has exactly one place to look and
//! tests can reason about odd token behaviour by reading this file alone.

use crate::{DataKey, Error};
use soroban_sdk::{token, Address, Bytes, Env};

/// Maximum length of a work-item metadata blob (see docs/storage-cost.md).
pub const MAX_METADATA_BYTES: u32 = 256;

/// The configured pool-token address.
pub fn token(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Token)
        .ok_or(Error::NotInitialized)
}

/// Best-effort interface probe used by `initialize`: the address must
/// implement the SAC token interface.
pub fn probe_token(env: &Env, token_addr: &Address) -> Result<(), Error> {
    let client = token::Client::new(env, token_addr);
    let self_addr = env.current_contract_address();
    if client.try_balance(&self_addr).is_err() {
        return Err(Error::InvalidToken);
    }
    Ok(())
}

/// The pool's token custody balance (`0` before initialization).
pub fn balance(env: &Env) -> i128 {
    match token(env) {
        Ok(token_addr) => {
            token::Client::new(env, &token_addr).balance(&env.current_contract_address())
        }
        Err(_) => 0,
    }
}

/// Move `amount` tokens out of the pool to `to`.
///
/// Trustline / authorization failures surface as [`Error::TransferFailed`]
/// so callers never observe a host trap.
pub fn transfer_out(env: &Env, to: &Address, amount: i128) -> Result<(), Error> {
    let token_addr = token(env)?;
    let pool_addr = env.current_contract_address();
    let client = token::Client::new(env, &token_addr);
    if !matches!(
        client.try_transfer(&pool_addr, to, &amount),
        Ok(Ok(()))
    ) {
        return Err(Error::TransferFailed);
    }
    Ok(())
}

/// Move `amount` tokens from `from` into the pool (the `fund` path).
pub fn pull_in(env: &Env, from: &Address, amount: i128) -> Result<(), Error> {
    let token_addr = token(env)?;
    let pool_addr = env.current_contract_address();
    let client = token::Client::new(env, &token_addr);
    client.transfer(from, &pool_addr, &amount);
    Ok(())
}

/// Whether `address` is currently authorized to hold the pool token.
///
/// A token that does not expose the authorization interface (or errors on
/// it) is treated as unrestricted.
pub fn can_receive(env: &Env, address: &Address) -> bool {
    match token(env) {
        Ok(token_addr) => {
            let client = token::Client::new(env, &token_addr);
            !matches!(client.try_authorized(address), Ok(Ok(false)))
        }
        Err(_) => false,
    }
}

/// Validate a work-item metadata blob: bounded length, printable ASCII.
pub fn validate_metadata(env: &Env, metadata: &Bytes) -> Result<(), Error> {
    let _ = env;
    if metadata.is_empty() {
        return Ok(());
    }
    if metadata.len() > MAX_METADATA_BYTES {
        return Err(Error::InputTooLong);
    }
    for byte in metadata.iter() {
        let printable = byte >= 0x20 && byte <= 0x7e;
        if !printable {
            return Err(Error::InvalidInputCharset);
        }
    }
    Ok(())
}

#![no_std]
//! Shared cross-contract interface traits for the Lafiya contracts.
//!
//! This crate is the single source of truth for cross-contract client traits
//! and the shared status types they exchange. Consuming contracts (e.g.
//! `incentive-pool`, `attestation-registry`) depend on this crate instead of
//! hand-copying `#[contractclient]` traits, so a change to a provider's
//! signature becomes a compile error (or a conformance failure) rather than a
//! runtime host error.
//!
//! Storage-compatibility note: the status enums below are shared `contracttype`
//! mirrors of the provider contract's own enums. Their variant order must stay
//! identical to the provider's (`attestation-registry`) declaration so the XDR
//! encodings line up across contracts.

use soroban_sdk::{contractclient, contracttype, Address, Env, Vec};

/// Client trait for the `attester-registry` contract.
///
/// Mirrors the public interface of `contracts/attester-registry`. The
/// provider crate implements this trait (or otherwise asserts conformance)
/// so that signature drift is caught at build time.
#[contractclient(name = "AttesterRegistryClient")]
pub trait AttesterRegistry {
    /// Returns the interface metadata (kind, version, features, schemas).
    fn get_interface(env: Env) -> InterfaceInfo;

    /// Register a new attester with the given metadata.
    fn register_attester(env: Env, attester: Address, metadata: Vec<u8>);
    /// Revoke an attester's registration.
    fn revoke_attester(env: Env, attester: Address);
    /// Returns `true` if `attester` is currently registered and active.
    fn is_attester(env: Env, attester: Address) -> bool;
    /// Returns `true` if the given session is valid for `attester`.
    fn is_session_valid(env: Env, attester: Address, session_id: u64) -> bool;
    /// Create a new session for `attester`, returning the session id.
    fn create_session(env: Env, attester: Address) -> u64;
    /// Invalidate an existing session.
    fn invalidate_session(env: Env, attester: Address, session_id: u64);
    /// Returns the successor key `attester` was rotated to, if any.
    fn get_attester_rotation(env: Env, attester: Address) -> Option<Address>;
}

/// Client trait for the `attestation-registry` contract.
///
/// Consumers (the incentive pool) consult it for proof-of-work checks.
#[contractclient(name = "AttestationRegistryClient")]
pub trait AttestationRegistry {
    /// Status of the attestation `attester` recorded for `record_hash`.
    fn get_attester_attestation_status(
        env: Env,
        record_hash: soroban_sdk::BytesN<32>,
        attester: Address,
    ) -> AttesterAttestationStatus;
}

/// Lifecycle of one attestation, as seen by the attestation-registry.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttesterAttestationStatus {
    /// Recorded and not yet revoked or withdrawn.
    Active,
    /// Revoked by the attester or an operator.
    Revoked,
    /// Withdrawn by the attester.
    Withdrawn,
}

/// Canonical record-level verification state, including the dispute overlay,
/// as surfaced by the `attestation-registry`.
///
/// Mirrors the public interface of `contracts/incentive-pool`. Consuming
/// contracts use this trait instead of a hand-copied definition.
#[contractclient(name = "IncentivePoolClient")]
pub trait IncentivePool {
    /// Deposit `amount` of the pool token from the admin into the pool.
    fn fund(env: Env, amount: i128);
    /// Withdraw `amount` of the pool token to `to`.
    fn withdraw(env: Env, to: Address, amount: i128);
    /// Claim the payout of an approved work item.
    fn claim(env: Env, work_item_id: soroban_sdk::BytesN<32>);
    /// Returns the pool's token custody balance.
    fn total_balance(env: Env) -> i128;
}

/// Client trait for the `health-records` contract.
#[contractclient(name = "HealthRecordsClient")]
pub trait HealthRecords {
    /// Returns the interface metadata (kind, version, features, schemas).
    fn get_interface(env: Env) -> InterfaceInfo;

    /// Grant `grantee` read access to the record owned by `owner`.
    fn grant_access(env: Env, owner: Address, grantee: Address);
    /// Revoke `grantee`'s read access to the record owned by `owner`.
    fn revoke_access(env: Env, owner: Address, grantee: Address);
    /// Returns `true` if `grantee` may read `owner`'s record.
    fn has_access(env: Env, owner: Address, grantee: Address) -> bool;
}

pub use AttestationRegistryClient;
pub use AttesterAttestationStatus;
pub use AttesterRegistryClient;
pub use FacilityRegistryClient;
pub use HealthRecordsClient;
pub use IncentivePoolClient;

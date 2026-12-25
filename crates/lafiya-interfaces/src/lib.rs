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

use soroban_sdk::{contractclient, contracttype, Address, BytesN, Env};

/// Status of one attester's verification for a record hash, as surfaced by the
/// `attestation-registry`.
///
/// Variant order mirrors `attestation_registry::AttesterAttestationStatus`.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttesterAttestationStatus {
    /// The attester never attested to this record hash.
    NeverAttested,
    /// The attester holds an active (unrevoked, unwithdrawn) attestation.
    Active,
    /// The attester withdrew its attestation.
    Withdrawn,
    /// The attestation was revoked.
    Revoked,
}

/// Canonical record-level verification state, including the dispute overlay,
/// as surfaced by the `attestation-registry`.
///
/// Variant order mirrors `attestation_registry::VerificationState`.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationState {
    /// No attestation exists for the record hash.
    NeverAttested,
    /// At least one active attestation covers the record.
    Verified,
    /// The record is currently under dispute.
    Disputed,
    /// Every covering attestation was withdrawn.
    Withdrawn,
    /// The record was revoked.
    Revoked,
}

/// Client trait for the `attester-registry` contract.
///
/// Mirrors the read surface that consumers (`incentive-pool`,
/// `attestation-registry`) call cross-contract. The provider crate must keep
/// its exported interface compatible with this trait; signature drift is
/// expected to be caught as a build or conformance failure, never as a
/// runtime host error.
#[contractclient(name = "AttesterRegistryClient")]
pub trait AttesterRegistry {
    /// Returns `true` if `attester` is currently allowlisted and not
    /// suspended.
    fn is_attester(env: Env, attester: Address) -> bool;
    /// Returns `true` if `attester` may receive incentive payouts right now
    /// (allowlisted, not suspended, not on payout probation).
    fn is_payout_eligible(env: Env, attester: Address) -> bool;
}

/// Client trait for the `attestation-registry` contract.
///
/// Mirrors the canonical verification reads consumed by `incentive-pool` when
/// linking approvals and payouts to attestations (issue #849).
#[contractclient(name = "AttestationRegistryClient")]
pub trait AttestationRegistry {
    /// Per-attester attestation status for `record_hash`.
    fn get_attester_attestation_status(
        env: Env,
        record_hash: BytesN<32>,
        attester: Address,
    ) -> AttesterAttestationStatus;
    /// Canonical record-level verification state for `record_hash`,
    /// including the dispute overlay.
    fn get_verification_state(env: Env, record_hash: BytesN<32>) -> VerificationState;
}

pub use AttestationRegistryClient;
pub use AttesterRegistryClient;

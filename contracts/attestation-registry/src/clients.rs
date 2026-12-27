//! Typed clients for the contracts this registry calls.
//!
//! ## Session authorization
//!
//! Field devices may attest with a short-lived session key delegated by an
//! allowlisted attester (see `delegate_session_key` in `attester-registry`).
//! Session authorization is verified **in-contract** by calling the
//! `attester-registry`'s `is_session_valid` entry point from
//! `attest_with_session`, rather than through a Soroban custom account. This
//! keeps relayer-sponsored submissions working: the relayer still submits the
//! transaction and pays fees, while the registry resolves the session key to
//! its owning attester and enforces expiry and operation scope. The registry
//! revokes sessions automatically when the owning attester is removed or
//! suspended, so a leaked device key cannot attest past that point.

use crate::{EffectiveAffiliation, ProbationLimits};
use soroban_sdk::{contractclient, Address, Env, String, Symbol};

/// The subset of the `attester-registry` contract this crate calls. Kept
/// as a trait interface (rather than a direct crate dependency) so that
/// `attester-registry`'s own contract implementation never links into this
/// crate's wasm — only the typed cross-contract call it generates does.
#[contractclient(name = "AttesterRegistryClient")]
pub trait AttesterRegistryInterface {
    fn is_attester(env: Env, attester: Address) -> bool;
    fn is_attester_for_region(env: Env, attester: Address, region: String) -> bool;
    fn get_attester_trust_revoked_after(env: Env, attester: Address) -> Option<u64>;
    /// Resolve a delegated session key to its owning attester and validate
    /// that it is unexpired and permitted to perform `scope`. Returns the
    /// owning attester on success, or a registry error code on failure.
    fn is_session_valid(env: Env, session_pk: Address, scope: Symbol) -> Address;
    /// Record that `attester` completed one attestation. Called by this
    /// contract after a successful attestation write so the registry can
    /// evaluate objective probation-exit criteria. One-way: the registry
    /// never calls back into this contract.
    fn record_attestation_receipt(env: Env, attester: Address);
    /// Record that `attester` had one attestation revoked by a revoker.
    /// One-way hook; see `record_attestation_receipt`.
    fn record_revocation_receipt(env: Env, attester: Address);
    /// Record that a dispute against `attester` was upheld. One-way hook;
    /// see `record_attestation_receipt`.
    fn record_dispute_upheld_receipt(env: Env, attester: Address);
    fn is_class_allowed(env: Env, attester: Address, class: Symbol) -> bool;
    fn get_probation_limits(env: Env, attester: Address) -> Option<ProbationLimits>;
}

/// The subset of the `facility-registry` contract this crate calls.
#[contractclient(name = "FacilityRegistryClient")]
pub trait FacilityRegistryInterface {
    fn is_affiliated(env: Env, facility_id: u64, attester: Address) -> bool;
    fn get_effective_affiliation(
        env: Env,
        facility_id: u64,
        attester: Address,
    ) -> EffectiveAffiliation;
}

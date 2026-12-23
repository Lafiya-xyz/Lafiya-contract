//! Soroban contract recording attestations of off-chain records, gated by
//! allowlist membership in the `attester-registry` contract.
#![no_std]
#![cfg_attr(
    dylint_lib = "lafiya_lints",
    allow(
        storage_in_loop,
        persistent_set_without_ttl,
        unchecked_amount_arithmetic,
        reason = "baseline: pre-existing findings, tracked for per-site cleanup (docs/custom-lints.md)"
    )
)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod admin;
mod attest;
mod batch;
mod clients;
mod consent;
mod constants;
mod dispute;
mod errors;
mod events;
mod history;
mod meta;
mod quorum;
mod rate_limit;
mod status_list;
mod storage;
mod types;

pub use {
    clients::*, constants::*, dispute::dispute_message_v2, errors::*, events::*, types::*,
};

use soroban_sdk::{contract, contractimpl, Address, BytesN, Env, Symbol, Vec};

/// The attestation registry contract.
#[contract]
pub struct AttestationRegistry;

#[contractimpl]
impl AttestationRegistry {
    /// Configure the admin and `attester-registry` atomically at deployment.
    /// The caller must authorize as the given `admin`.
    ///
    /// ## Best-effort interface check
    ///
    /// This function performs a lightweight sanity check against
    /// `attester_registry`: it calls `is_attester_for_region` with a
    /// throwaway address and region, and confirms the call does not trap.
    /// This confirms the address implements the expected interface — it does
    /// **not** prove the address is the canonical, trusted deployment.
    pub fn __constructor(env: Env, admin: Address, attester_registry: Address) {
        admin::constructor(env, admin, attester_registry)
    }

    /// Cancel the pending admin transfer. Requires the current admin's authorization.
    pub fn cancel_admin_proposal(env: Env) -> Result<(), Error> {
        admin::cancel_admin_proposal(env)
    }

    /// Return the current admin address.
    pub fn get_admin(env: Env) -> Result<Address, Error> {
        admin::get_admin(env)
    }

    /// Grant a guardian or revoker capability. Only the owner may change roles.
    pub fn grant_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
        admin::grant_role(env, role, account)
    }

    /// Revoke a guardian or revoker capability. Only the owner may change roles.
    pub fn revoke_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
        admin::revoke_role(env, role, account)
    }

    /// Return whether `account` holds `role`.
    pub fn has_role(env: Env, role: Role, account: Address) -> bool {
        admin::has_role(env, role, account)
    }

    /// Return the configured attester-registry contract address.
    pub fn get_attester_registry(env: Env) -> Result<Address, Error> {
        admin::get_attester_registry(env)
    }

    /// Query the storage schema version for this contract instance.
    pub fn get_schema_version(env: Env) -> u32 {
        admin::get_schema_version(env)
    }

    /// Complete a pending storage migration after an upgrade. Requires the
    /// admin's authorization.
    ///
    /// Schema 4 replaces the legacy `Vec<Attestation>` history layout with a
    /// fixed-size ring buffer. Conversion is performed lazily on the first
    /// read or write of each record's history (see `load_history`), so this
    /// entry point only records the new version; existing `V1` entries remain
    /// readable and are upgraded in place as they are touched.
    pub fn migrate(env: Env) -> Result<(), Error> {
        admin::migrate(env)
    }

    /// Upgrade the contract's Wasm code. Only the owner may authorize upgrades.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), Error> {
        admin::upgrade(env, new_wasm_hash)
    }

    /// Propose a new admin address. The caller must authorize as the current admin.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        admin::propose_admin(env, new_admin)
    }

    /// Accept the proposed admin transfer. The caller must authorize as the pending admin.
    pub fn accept_admin(env: Env) -> Result<(), Error> {
        admin::accept_admin(env)
    }

    /// Bounded self-diagnostic for auditors and monitors: evaluates a fixed
    /// set of storage invariants (one cross-contract wiring probe) and names
    /// any that fail. Read-only.
    pub fn check_invariants(env: Env) -> InvariantReport {
        admin::check_invariants(env)
    }

    /// Change the attester-registry contract this registry consults for
    /// allowlist checks. Requires the admin's authorization and a compatible
    /// regional allowlist interface. Emits `AttesterRegistryRepointed` for
    /// indexer/audit visibility.
    pub fn set_attester_registry(env: Env, new_registry: Address) -> Result<(), Error> {
        admin::set_attester_registry(env, new_registry)
    }

    /// Pause the contract, blocking `attest` until `unpause` is called.
    /// Requires the Guardian role.
    pub fn pause(env: Env, guardian: Address) -> Result<(), Error> {
        admin::pause(env, guardian)
    }

    /// Resume normal operation after a `pause`. Requires the owner's authorization.
    pub fn unpause(env: Env) -> Result<(), Error> {
        admin::unpause(env)
    }

    /// Whether the contract is currently paused.
    pub fn is_paused(env: Env) -> bool {
        admin::is_paused(env)
    }

    /// Permissionless keep-alive: extend this contract instance's TTL (and
    /// its code TTL where the host supports it) so a low-traffic deployment
    /// cannot be archived out from under its users.
    ///
    /// Works while paused, requires no authorization, and is paid for by the
    /// caller. The extension is capped at the instance TTL policy so it
    /// cannot be used to pin entries beyond `MAX_TTL_HORIZON`.
    pub fn touch(env: Env) -> u32 {
        admin::touch(env)
    }

    /// Set the maximum age in seconds for which an attestation is considered
    /// current. Requires the admin's authorization.
    ///
    /// The change is prospective: each attestation snapshots
    /// `min(patient_expiry, attested_at + max_age)` when it is recorded, so a
    /// later change never expires or revives existing attestations. Emits
    /// `MaxAttestationAgeChanged`.
    pub fn set_max_attestation_age(env: Env, max_age: u64) -> Result<(), Error> {
        admin::set_max_attestation_age(env, max_age)
    }

    /// Return the maximum age in seconds for which an attestation is
    /// considered current. Defaults to 365 days.
    pub fn get_max_attestation_age(env: Env) -> u64 {
        admin::get_max_attestation_age(env)
    }

    /// Deprecated: prefer `attest_with_consent_token`, which never writes the
    /// patient's address to storage. Kept for migration.
    ///
    /// Grant a one-time authorization for `attester` to attest `record_hash`.
    /// The patient must authorize this call. The grant is bound to the patient,
    /// attester, and record hash, expires after seven days, and is consumed by
    /// the matching `attest` call. The patient also selects when that
    /// attestation becomes stale: `attestation_expires_at` must satisfy
    /// `now < attestation_expires_at <= now + get_max_attestation_age()`
    /// (saturating), otherwise `InvalidAttestationExpiry` is returned.
    pub fn consent_attestation(
        env: Env,
        patient: Address,
        attester: Address,
        record_hash: BytesN<32>,
        attestation_expires_at: u64,
    ) -> Result<(), Error> {
        consent::consent_attestation(env, patient, attester, record_hash, attestation_expires_at)
    }

    /// Revoke an unconsumed consent grant. Requires the patient's
    /// authorization and is allowed while paused, since it only reduces
    /// risk. If `attest` and `revoke_consent` land in the same ledger,
    /// transaction order decides which one takes effect.
    pub fn revoke_consent(
        env: Env,
        patient: Address,
        attester: Address,
        record_hash: BytesN<32>,
    ) -> Result<(), Error> {
        consent::revoke_consent(env, patient, attester, record_hash)
    }

    /// Record that `attester` verified the record hashing to `record_hash`.
    /// Requires `attester`'s authorization, an unexpired one-time patient
    /// consent grant for this exact patient/attester/hash tuple, and that
    /// `attester` is currently allowlisted in the configured registry.
    /// Stores one retained slot per attester and record hash; re-attesting
    /// refreshes the attester's slot without evicting other attesters.
    ///
    /// A relayer may submit the transaction and pay its fees using an
    /// authorization entry signed by `attester`.
    pub fn attest(
        env: Env,
        attester: Address,
        patient: Address,
        record_hash: BytesN<32>,
    ) -> Result<Attestation, Error> {
        attest::attest(env, attester, patient, record_hash)
    }

    /// Record an attestation using an off-chain patient consent token.
    ///
    /// The patient signs, with an ed25519 key derived per record,
    /// `sha256(domain || network_id || contract || record_hash || attester ||
    /// nonce || expires_at || attestation_expires_at)` (see
    /// `consent_token_digest`). The patient submits no transaction and their
    /// long-term address is never stored; only a temporary single-use marker
    /// keyed by the digest is written.
    #[allow(clippy::too_many_arguments)]
    pub fn attest_with_consent_token(
        env: Env,
        attester: Address,
        record_hash: BytesN<32>,
        patient_key: BytesN<32>,
        nonce: BytesN<32>,
        expires_at: u64,
        attestation_expires_at: u64,
        signature: BytesN<64>,
    ) -> Result<Attestation, Error> {
        consent::attest_with_consent_token(
            env,
            attester,
            record_hash,
            patient_key,
            nonce,
            expires_at,
            attestation_expires_at,
            signature,
        )
    }

    /// The digest a patient signs to produce a consent token for
    /// `attest_with_consent_token`. Bound to the domain, network, this
    /// contract, the record, the attester, a nonce and both expiries.
    pub fn consent_token_digest(
        env: Env,
        record_hash: BytesN<32>,
        attester: Address,
        nonce: BytesN<32>,
        expires_at: u64,
        attestation_expires_at: u64,
    ) -> BytesN<32> {
        consent::consent_token_digest(
            env,
            record_hash,
            attester,
            nonce,
            expires_at,
            attestation_expires_at,
        )
    }

    /// Record an attestation authorized by a delegated session key.
    ///
    /// The session key is resolved to its owning attester by the configured
    /// `attester-registry` via `is_session_valid` with the `attest` scope.
    /// The registry enforces expiry and operation scope, and revokes sessions
    /// automatically when the owning attester is removed or suspended. The
    /// resulting attestation is recorded under the resolved attester, so all
    /// downstream allowlist, rate-limit and consent checks apply unchanged.
    ///
    /// A relayer may submit the transaction and pay its fees; the session key
    /// authorizes the call.
    pub fn attest_with_session(
        env: Env,
        session_pk: Address,
        patient: Address,
        record_hash: BytesN<32>,
    ) -> Result<Attestation, Error> {
        attest::attest_with_session(env, session_pk, patient, record_hash)
    }

    /// Record an attestation with an explicit one-byte commitment scheme
    /// version. `0` is reserved for legacy/unversioned commitments, `1` is
    /// LRC-1, and future values may identify later schemes. As with `attest`,
    /// a relayer may submit the transaction.
    pub fn attest_versioned(
        env: Env,
        attester: Address,
        patient: Address,
        record_hash: BytesN<32>,
        commitment_version: u32,
    ) -> Result<Attestation, Error> {
        attest::attest_versioned(env, attester, patient, record_hash, commitment_version)
    }

    /// Record an attestation that also declares which card categories were
    /// verified (`FieldCoverage`, version `COVERAGE_VERSION`). Re-attesting
    /// replaces this attester's coverage; a plain `attest` resets it to
    /// unknown.
    pub fn attest_with_coverage(
        env: Env,
        attester: Address,
        patient: Address,
        record_hash: BytesN<32>,
        coverage_version: u32,
        coverage_bitmap: u32,
    ) -> Result<Attestation, Error> {
        attest::attest_with_coverage(
            env,
            attester,
            patient,
            record_hash,
            coverage_version,
            coverage_bitmap,
        )
    }

    /// Coverage declared by `attester`'s latest attestation of `record_hash`;
    /// `None` means unknown coverage.
    pub fn get_attestation_coverage(
        env: Env,
        record_hash: BytesN<32>,
        attester: Address,
    ) -> Option<FieldCoverage> {
        history::get_attestation_coverage(env, record_hash, attester)
    }

    /// Merged coverage of a record: the bitwise union of coverage declared by
    /// every attester whose attestation is currently active. `None` if no
    /// active attestation declares coverage (unknown).
    pub fn get_record_coverage(env: Env, record_hash: BytesN<32>) -> Option<FieldCoverage> {
        history::get_record_coverage(env, record_hash)
    }

    /// Record a verification and explicitly link this record hash to its
    /// previous version. The previous hash must already have attestations.
    pub fn attest_version(
        env: Env,
        attester: Address,
        patient: Address,
        record_hash: BytesN<32>,
        previous_record_hash: BytesN<32>,
    ) -> Result<Attestation, Error> {
        attest::attest_version(env, attester, patient, record_hash, previous_record_hash)
    }

    /// Record an attestation under an optional class and facility.
    ///
    /// When `class` is given, the attester's tier must satisfy the capability
    /// matrix in `attester-registry`. When `facility_id` is given, the
    /// attester must be affiliated with that facility in the configured
    /// `facility-registry` **and** the affiliation must be effective: the
    /// facility registry cross-checks the attester's current status in
    /// `attester-registry`, so a removed or suspended attester's stale
    /// affiliation is rejected here. Both are checked at attestation time
    /// only; later affiliation changes do not rewrite the stored scope (see
    /// ADR-0019).
    pub fn attest_with_scope(
        env: Env,
        attester: Address,
        patient: Address,
        record_hash: BytesN<32>,
        class: Option<Symbol>,
        facility_id: Option<u64>,
    ) -> Result<Attestation, Error> {
        attest::attest_with_scope(env, attester, patient, record_hash, class, facility_id)
    }

    /// The class and facility the latest active attestation for `record_hash`
    /// was made under, if it was made through `attest_with_scope`. Verifiers
    /// pair this with `attester-registry`'s `get_attester_tier` to display the
    /// attester's tier, and with `facility-registry`'s `was_affiliated_at` /
    /// `is_facility_active` to judge the facility at verification time.
    pub fn get_attestation_scope(env: Env, record_hash: BytesN<32>) -> Option<AttestationScope> {
        history::get_attestation_scope(env, record_hash)
    }

    /// Point facility-scoped attestations at a `facility-registry`. Requires
    /// the admin.
    pub fn set_facility_registry(env: Env, facility_registry: Address) -> Result<(), Error> {
        admin::set_facility_registry(env, facility_registry)
    }

    /// The configured `facility-registry`, if any.
    pub fn get_facility_registry(env: Env) -> Option<Address> {
        admin::get_facility_registry(env)
    }

    /// Record up to `BATCH_LIMIT` attestations in one transaction. Each
    /// attester must authorize their request; allowlist status is checked once
    /// per distinct attester in the batch.
    pub fn batch_attest(
        env: Env,
        requests: Vec<AttestationRequest>,
    ) -> Result<Vec<Attestation>, Error> {
        batch::batch_attest(env, requests)
    }

    /// Anchor a Merkle root containing multiple record commitments.
    ///
    /// The attester authorizes the root and leaf count, while the contract
    /// stores only one persistent entry for the entire batch. Verifiers
    /// reconstruct inclusion proofs using the tree format documented in
    /// `docs/merkle-batch-attestations.md`.
    pub fn anchor_batch(
        env: Env,
        attester: Address,
        root: BytesN<32>,
        leaf_count: u32,
    ) -> Result<AttestationBatch, Error> {
        batch::anchor_batch(env, attester, root, leaf_count)
    }

    /// Look up metadata for a Merkle batch root anchored by `attester`.
    pub fn get_attestation_batch(
        env: Env,
        attester: Address,
        root: BytesN<32>,
    ) -> Option<AttestationBatch> {
        batch::get_attestation_batch(env, attester, root)
    }

    /// Revoke an entire anchored batch. Callable by the anchoring attester or
    /// by an account holding the Revoker role.
    pub fn revoke_batch(
        env: Env,
        caller: Address,
        attester: Address,
        root: BytesN<32>,
    ) -> Result<(), Error> {
        batch::revoke_batch(env, caller, attester, root)
    }

    /// Revoke one leaf of an anchored batch. Storage is one 128-bit bitmap per
    /// segment containing a revoked leaf, so cost is O(revoked), not O(leaves).
    pub fn revoke_batch_leaf(
        env: Env,
        caller: Address,
        attester: Address,
        root: BytesN<32>,
        leaf_index: u32,
    ) -> Result<(), Error> {
        batch::revoke_batch_leaf(env, caller, attester, root, leaf_index)
    }

    /// Whether a batch leaf is revoked, either individually or because the
    /// whole batch was revoked. Verifiers check this after inclusion proofs.
    pub fn is_batch_leaf_revoked(
        env: Env,
        attester: Address,
        root: BytesN<32>,
        leaf_index: u32,
    ) -> bool {
        batch::is_batch_leaf_revoked(env, attester, root, leaf_index)
    }

    /// Revoke all attestations for `record_hash` without erasing the
    /// historical entries. Requires the Revoker role. `reason` is a concise,
    /// non-sensitive code recorded in the `AttestationRevoked` event.
    pub fn revoke_attestation(
        env: Env,
        revoker: Address,
        record_hash: BytesN<32>,
        reason: Symbol,
    ) -> Result<(), Error> {
        attest::revoke_attestation(env, revoker, record_hash, reason)
    }

    /// Withdraw all of the caller's active attestations for `record_hash`.
    /// Other attesters' attestations are unaffected.
    pub fn withdraw_attestation(
        env: Env,
        attester: Address,
        record_hash: BytesN<32>,
    ) -> Result<(), Error> {
        attest::withdraw_attestation(env, attester, record_hash)
    }

    /// Return whether the latest active attestation is current and backed by
    /// an attester who remains allowlisted and unsuspended.
    ///
    /// An attestation is verified only when it exists, has not been revoked or
    /// withdrawn, has not passed its effective expiry (snapshotted at attest
    /// time as `min(patient_expiry, attested_at + max_age)`), and its attester
    /// is currently active in the configured attester-registry. Attestations
    /// without a stored expiry fall back to the current
    /// `get_max_attestation_age`. A registry call failure returns
    /// `AttesterRegistryUnavailable`.
    ///
    /// **Deprecated:** projection of `get_verification_state` (`Verified` or
    /// `Disputed`) further filtered by expiry and attester status; see
    /// `docs/api.md#canonical-verification-read`.
    pub fn is_verified(env: Env, record_hash: BytesN<32>) -> Result<bool, Error> {
        history::is_verified(env, record_hash)
    }

    /// Whether the latest active attestation was made before its attester's
    /// trust cutoff. Raw attestations remain available through
    /// `get_attestation` for auditability.
    ///
    /// **Deprecated:** returns `false` whenever `get_verification_state` is
    /// `NeverAttested`, `Withdrawn` or `Revoked`; see
    /// `docs/api.md#canonical-verification-read`.
    pub fn is_attestation_trusted(env: Env, record_hash: BytesN<32>) -> bool {
        history::is_attestation_trusted(env, record_hash)
    }

    /// Look up the latest active attestation for `record_hash`, if any.
    /// Callable by anyone — this is what lets a responder's QR scan
    /// independently check a card without an external oracle.
    pub fn get_attestation(env: Env, record_hash: BytesN<32>) -> Option<Attestation> {
        history::get_attestation(env, record_hash)
    }

    /// Look up the latest active attestation for each record hash in input
    /// order. Each output entry corresponds to the hash at the same input
    /// position; missing attestations are `None`. Callable by anyone.
    pub fn get_attestations(env: Env, record_hashes: Vec<BytesN<32>>) -> Vec<Option<Attestation>> {
        history::get_attestations(env, record_hashes)
    }

    /// Look up the latest active attestation with its patient-selected
    /// expiry status. An attestation without a recorded expiry is treated as
    /// stale.
    ///
    /// **Deprecated:** `None` exactly when `get_verification_state` is
    /// `NeverAttested`, `Withdrawn` or `Revoked`; see
    /// `docs/api.md#canonical-verification-read`.
    pub fn get_attestation_status(env: Env, record_hash: BytesN<32>) -> Option<AttestationStatus> {
        history::get_attestation_status(env, record_hash)
    }

    /// Return whether a record hash is unverified, verified, withdrawn, or
    /// explicitly revoked. This remains informative after revocation.
    ///
    /// **Deprecated:** equals `get_verification_state` with `Disputed`
    /// collapsed into `Verified`; see `docs/api.md#canonical-verification-read`.
    pub fn get_record_status(env: Env, record_hash: BytesN<32>) -> RecordStatus {
        history::get_record_status(env, record_hash)
    }

    /// Return whether `attester` has an active, withdrawn, or revoked
    /// verification for `record_hash`.
    ///
    /// **Deprecated:** per-attester view of `get_verification_state`; see
    /// `docs/api.md#canonical-verification-read`.
    pub fn get_attester_attestation_status(
        env: Env,
        record_hash: BytesN<32>,
        attester: Address,
    ) -> AttesterAttestationStatus {
        history::get_attester_attestation_status(env, record_hash, attester)
    }

    /// Return the explicitly linked previous record version, if any.
    pub fn get_previous_record_hash(env: Env, record_hash: BytesN<32>) -> Option<BytesN<32>> {
        history::get_previous_record_hash(env, record_hash)
    }

    /// Return the explicitly linked next record version, if any.
    pub fn get_next_record_hash(env: Env, record_hash: BytesN<32>) -> Option<BytesN<32>> {
        history::get_next_record_hash(env, record_hash)
    }

    /// Extend the storage lifetime of the latest active attestation for
    /// `record_hash` to at least `extend_to` (a ledger timestamp). Callable
    /// by anyone so proofs can outlive the original attester's attention.
    ///
    /// The requested horizon is clamped to `MAX_TTL_HORIZON` from now. The
    /// call can never shorten a TTL nor alter attestation data; a request
    /// that would not advance the effective expiry fails with
    /// `TtlNotExtended`.
    pub fn extend_attestation_ttl(
        env: Env,
        record_hash: BytesN<32>,
        extend_to: u64,
    ) -> Result<u64, Error> {
        history::extend_attestation_ttl(env, record_hash, extend_to)
    }

    /// Set the quorum policy for a record class. Requires the admin's
    /// authorization. `required == 0` removes the policy.
    pub fn set_quorum_policy(env: Env, record_class: Symbol, required: u32) -> Result<(), Error> {
        quorum::set_quorum_policy(env, record_class, required)
    }

    /// Assign a record class to a record hash. Requires the admin's
    /// authorization. Fails with `RecordClassLocked` once the record has any
    /// attestation or co-attestation.
    pub fn set_record_class(
        env: Env,
        record_hash: BytesN<32>,
        record_class: Symbol,
    ) -> Result<(), Error> {
        quorum::set_record_class(env, record_hash, record_class)
    }

    /// Record a co-attestation from `attester` for `record_hash`. Requires
    /// `attester`'s authorization and allowlist membership. A repeat from the
    /// same attester is a no-op (distinct-attester rule).
    pub fn co_attest(env: Env, attester: Address, record_hash: BytesN<32>) -> Result<u32, Error> {
        quorum::co_attest(env, attester, record_hash)
    }

    /// Return the quorum status for `record_hash`: distinct active
    /// co-attester count, required count, and policy satisfaction. Only
    /// public counts are exposed.
    pub fn get_quorum_status(env: Env, record_hash: BytesN<32>) -> QuorumStatus {
        quorum::get_quorum_status(env, record_hash)
    }

    /// Explicitly re-evaluate `record_hash` against the current quorum
    /// policy, replacing its snapshot. Requires the admin's authorization
    /// and emits `RecordQuorumReevaluated`.
    pub fn reevaluate_record(env: Env, record_hash: BytesN<32>) -> Result<QuorumSnapshot, Error> {
        quorum::reevaluate_record(env, record_hash)
    }

    /// Walk the version chain forward from `record_hash`, returning at most
    /// `max` hashes (capped at `MAX_LINEAGE_DEPTH`), starting with
    /// `record_hash` itself. The bound keeps verifiers from looping on
    /// corrupted state.
    pub fn get_record_lineage(env: Env, record_hash: BytesN<32>, max: u32) -> Vec<BytesN<32>> {
        history::get_record_lineage(env, record_hash, max)
    }

    /// Raise a patient dispute overlay for `record_hash`. The patient's
    /// ed25519 key `signer_key` signs the v2 dispute message
    /// (docs/specs/dispute-signature-v2.md), which binds the network, this
    /// contract, the record, the signer, a nonce and an expiry. Each nonce is
    /// single-use per key. Bounded per record.
    #[allow(clippy::too_many_arguments)]
    pub fn dispute_attestation(
        env: Env,
        signer: Address,
        signer_key: BytesN<32>,
        record_hash: BytesN<32>,
        nonce: u64,
        expires_at: u64,
        signature: BytesN<64>,
    ) -> Result<(), Error> {
        dispute::dispute_attestation(
            env,
            signer,
            signer_key,
            record_hash,
            nonce,
            expires_at,
            signature,
        )
    }

    /// Clear a dispute overlay. Only an attester or the admin may clear.
    pub fn clear_dispute(
        env: Env,
        caller: Address,
        record_hash: BytesN<32>,
        signer: Address,
    ) -> Result<(), Error> {
        dispute::clear_dispute(env, caller, record_hash, signer)
    }

    /// Return whether a dispute overlay exists for `record_hash` and `signer`.
    pub fn is_disputed(env: Env, record_hash: BytesN<32>, signer: Address) -> bool {
        dispute::is_disputed(env, record_hash, signer)
    }

    /// Return the verification state for `record_hash`, surfacing the
    /// dispute overlay to verifiers.
    ///
    /// This is the canonical verification read. `get_record_status`,
    /// `get_attestation_status`, `get_attester_attestation_status`,
    /// `is_verified` and `is_attestation_trusted` are deprecated projections
    /// of it (listed in `get_interface().deprecated`). It does not evaluate
    /// expiry or attester status; combine it with `get_attestation_status`
    /// expiry and the attester-registry, as `is_verified` does.
    pub fn get_verification_state(env: Env, record_hash: BytesN<32>) -> VerificationState {
        history::get_verification_state(env, record_hash)
    }

    /// Publish `sha256(be32(index) || segment_bytes)` for a status-list
    /// segment. Requires the admin. Indices must be contiguous from zero.
    pub fn publish_status_list_segment(
        env: Env,
        index: u32,
        version: u32,
        commitment: BytesN<32>,
    ) -> Result<(), Error> {
        status_list::publish_status_list_segment(env, index, version, commitment)
    }

    /// Return a published status-list segment, if any.
    pub fn get_status_list_segment(env: Env, index: u32) -> Option<StatusListSegment> {
        status_list::get_status_list_segment(env, index)
    }

    /// Publish the status-list root. Requires the admin. Rejected unless it
    /// is the Merkle root of the published segments and `version` increases.
    pub fn set_status_list_root(env: Env, version: u32, root: BytesN<32>) -> Result<(), Error> {
        status_list::set_status_list_root(env, version, root)
    }

    /// Return the signed status-list root, if published.
    pub fn get_status_list_root(env: Env) -> Option<StatusListRoot> {
        status_list::get_status_list_root(env)
    }

    /// Report the contract kind, interface version, enabled features, and
    /// storage/event schema versions for runtime compatibility negotiation.
    /// Callable by anyone.
    pub fn get_interface(env: Env) -> InterfaceInfo {
        admin::get_interface(env)
    }

    /// Look up the retained attestation history for `record_hash`, including
    /// withdrawn and revoked entries, ordered by the first submission of each
    /// retained attester slot. Callable by anyone.
    pub fn get_attestation_history(env: Env, record_hash: BytesN<32>) -> Vec<Attestation> {
        history::get_attestation_history(env, record_hash)
    }

    /// Look up the retained attestation history with expiry status for each
    /// entry. Attestations without an expiry are treated stale.
    pub fn get_attestation_history_status(
        env: Env,
        record_hash: BytesN<32>,
    ) -> Vec<AttestationStatus> {
        history::get_attestation_history_status(env, record_hash)
    }

    /// Set the global per-attester attestation rate limit: at most
    /// `max_per_window` attestations per attester per `window_ledgers`
    /// ledgers. `max_per_window == 0` disables rate limiting. Requires the
    /// admin's authorization.
    pub fn set_attestation_rate_limit(
        env: Env,
        max_per_window: u32,
        window_ledgers: u32,
    ) -> Result<(), Error> {
        rate_limit::set_attestation_rate_limit(env, max_per_window, window_ledgers)
    }

    /// Return the global attestation rate limit, if one is configured.
    pub fn get_attestation_rate_limit(env: Env) -> Option<RateLimit> {
        rate_limit::get_attestation_rate_limit(env)
    }

    /// Override `max_per_window` for a single attester (e.g. a high-volume
    /// clinical site). The global window length still applies. Requires the
    /// admin's authorization.
    pub fn set_attester_rate_limit(
        env: Env,
        attester: Address,
        max_per_window: u32,
    ) -> Result<(), Error> {
        rate_limit::set_attester_rate_limit(env, attester, max_per_window)
    }

    /// Remove an attester's rate-limit override, reverting it to the global
    /// limit. Requires the admin's authorization.
    pub fn remove_attester_rate_limit(env: Env, attester: Address) -> Result<(), Error> {
        rate_limit::remove_attester_rate_limit(env, attester)
    }

    /// If `attester` has used up its current rate-limit window, return the
    /// first ledger at which it may attest again; otherwise `None`.
    pub fn get_rate_limit_retry_after(env: Env, attester: Address) -> Option<u32> {
        rate_limit::get_rate_limit_retry_after(env, attester)
    }
}

#[cfg(test)]
mod dispute_test;
#[cfg(test)]
mod fuzz_test;
#[cfg(test)]
mod scope_test;
#[cfg(test)]
mod test;

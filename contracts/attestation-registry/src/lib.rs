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

/// Mirror of `attester-registry`'s `SessionKey`, as returned by
/// `resolve_session`. Field names and types must match the provider.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionKey {
    pub session_pk: BytesN<32>,
    pub attester: Address,
    pub expires_at: u64,
    pub scope: Symbol,
    pub generation: u32,
}

/// The subset of the `attester-registry` contract this crate calls. Kept
/// as a trait interface (rather than a direct crate dependency) so that
/// `attester-registry`'s own contract implementation never links into this
/// crate's wasm — only the typed cross-contract call it generates does.
/// Minimal probe used to read a dependency's `get_interface()` metadata for
/// runtime interface version negotiation.
#[contractclient(name = "InterfaceProbeClient")]
pub trait InterfaceProbeInterface {
    fn get_interface(env: Env) -> InterfaceInfo;
}

#[contractclient(name = "AttesterRegistryClient")]
pub trait AttesterRegistryInterface {
    fn get_interface(env: Env) -> Map<Symbol, Val>;
    fn is_attester(env: Env, attester: Address) -> bool;
    fn is_attester_for_region(env: Env, attester: Address, region: String) -> bool;
    fn get_attester_trust_revoked_after(env: Env, attester: Address) -> Option<u64>;
    /// Whether `attester` is allowlisted and its tier meets the capability
    /// matrix minimum for `class`.
    fn is_class_allowed(env: Env, attester: Address, class: Symbol) -> bool;
    /// Resolve a delegated session key to its owning attester and validate
    /// that it is unexpired and permitted to perform `scope`. Returns the
    /// owning attester on success, or a registry error code on failure.
    fn is_session_valid(
        env: Env,
        session_pk: Address,
        scope: Symbol,
    ) -> Result<Address, u32>;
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

/// Mirror of `facility-registry`'s `EffectiveAffiliation`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveAffiliation {
    pub affiliated: bool,
    pub attester_active: bool,
    pub facility_active: bool,
}

/// Maximum number of distinct attester slots retained per record hash.
/// Repeat submissions refresh an attester's existing slot; a new attester
/// beyond the limit evicts the oldest slot (FIFO).
const MAX_HISTORY: u64 = 10;

/// Maximum number of requests accepted by one `batch_attest` call.
///
/// Derived from measurements: the largest batch whose worst case stays below
/// 70% of every network limit. See `docs/benchmarks.md` and
/// `budgets/attestation-registry-batch-attest.json`; re-measure before raising.
pub const MAX_BATCH_SIZE: u32 = 8;
/// Maximum number of leaves a single anchored Merkle batch may claim.
pub const MAX_BATCH_LEAVES: u32 = 1024;
/// Domain separator for off-chain patient consent tokens.
const CONSENT_TOKEN_DOMAIN: &[u8] = b"lafiya-consent-token-v1";

/// Maximum horizon (seconds from now) to which `extend_attestation_ttl` may
/// push an attestation's storage lifetime. Bounds the rent a single caller
/// can commit and keeps entries inside the network's maximum entry TTL.
pub const MAX_TTL_HORIZON: u64 = 5 * 365 * 24 * 60 * 60;

/// Typed time units for this contract. All time-bounded constants below are
/// expressed through these newtypes so that seconds-based validity and
/// ledger-based TTLs are never mixed implicitly. Conversions use the declared
/// close-time assumption in `lafiya_contract_common::time` with a safety
/// factor; see `docs/architecture/storage-versioning.md`.
pub mod time {
    use lafiya_contract_common::time::{Ledgers, Seconds};

    /// Consent grants are valid for seven days.
    pub const CONSENT_VALIDITY: Seconds = Seconds::from_days(7);
    /// Pending admin proposals expire after thirty days.
    pub const ADMIN_PROPOSAL_TTL: Seconds = Seconds::from_days(30);
    /// Default maximum age of an attestation reported as verified (365 days).
    pub const DEFAULT_MAX_ATTESTATION_AGE: Seconds = Seconds::from_days(365);
    /// Maximum horizon `extend_attestation_ttl` may commit (5 years).
    pub const MAX_TTL_HORIZON: Seconds = Seconds::from_days(5 * 365);

    /// Instance storage TTL policy: threshold 30 days, extend to 90 days.
    pub const INSTANCE_LIFETIME_THRESHOLD: Ledgers = Ledgers::from_days(30);
    pub const INSTANCE_BUMP_AMOUNT: Ledgers = Ledgers::from_days(90);

    /// Upper bound on a rate-limit window (30 days of ledgers).
    pub const MAX_RATE_WINDOW: Ledgers = Ledgers::from_days(30);

    /// TTL threshold/bump for consent entries. Chosen so the entry outlives
    /// `CONSENT_VALIDITY` even at a 50% faster close time.
    pub const CONSENT_TTL_THRESHOLD: Ledgers = Ledgers::from_days(7);
    pub const CONSENT_TTL_BUMP: Ledgers = Ledgers::from_days(14);
}

/// Maximum number of distinct co-attesters retained per record hash.
pub const MAX_CO_ATTESTERS: u32 = 10;

/// Maximum number of disputes that may be open against one record hash at a
/// time. Each disputer key holds at most one of them (ADR-0026).
pub const MAX_DISPUTES_PER_RECORD: u32 = 5;

/// Domain separator for patient dispute signatures (QR scheme).
pub const DISPUTE_DOMAIN: &str = "lafiya.attestation.dispute.v2";

/// Default maximum age (seconds) of an attestation reported as verified.
pub const DEFAULT_MAX_ATTESTATION_AGE: u64 = time::DEFAULT_MAX_ATTESTATION_AGE.seconds();

const ADMIN_PROPOSAL_TTL_SECONDS: u64 = time::ADMIN_PROPOSAL_TTL.seconds();

const CONSENT_VALIDITY_SECONDS: u64 = time::CONSENT_VALIDITY.seconds();
const CONSENT_TTL_THRESHOLD: u32 = time::CONSENT_TTL_THRESHOLD.ledgers();
const CONSENT_TTL_BUMP: u32 = time::CONSENT_TTL_BUMP.ledgers();

/// Storage schema version of this build.
pub const SCHEMA_VERSION: u32 = 5;
/// Schema version stamped on emitted audit events.
pub const EVENT_SCHEMA_VERSION: u32 = 2;

/// Interface kind reported by `get_interface`, used by clients as a weak
/// identity check when wiring contracts (not proof of authenticity).
pub const CONTRACT_KIND: &str = "lafiya_attestation_registry";

/// Version of the public contract interface (functions, errors, types).
/// Bump on any breaking ABI change; `scripts/conformance/check_snapshot.py`
/// refuses a breaking snapshot update without a bump.
pub const INTERFACE_VERSION: u32 = 3;

/// `contract_kind` that `set_attester_registry` requires of a candidate.
const ATTESTER_REGISTRY_KIND: &str = "lafiya_attester_registry";
/// The attester-registry interface version this build supports. The version
/// only changes on breaking changes, so any other value is incompatible.
const ATTESTER_REGISTRY_INTERFACE_VERSION: u32 = 1;

/// Version of the emitted event schemas (see `docs/events.md`).
pub const EVENT_VERSION: u32 = 2;

/// Optional features this build supports, reported by `get_interface`.
/// Read functions superseded by the canonical `get_verification_state`.
pub const DEPRECATED_READS: [&str; 5] = [
    "is_verified",
    "is_attestation_trusted",
    "get_record_status",
    "get_attestation_status",
    "get_attester_attestation_status",
];

pub const FEATURES: [&str; 12] = [
    "pause",
    "history",
    "revocation",
    "repoint_registry",
    "roles",
    "consent",
    "withdrawal",
    "batch",
    "merkle_anchor",
    "rate_limit",
    "scope",
    "interface_negotiation",
];

/// Maximum number of history entries returned by a single
/// `get_attestation_history_page` call. Derived from the read budget: each
/// entry costs one persistent read, and the history ring holds at most
/// `MAX_HISTORY` entries.
pub const MAX_HISTORY_PAGE: u32 = 10;

/// Sort order for paginated history reads.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Order {
    /// Oldest entry first.
    Ascending,
    /// Newest entry first.
    Descending,
}

/// One page of attestation history returned by
/// `get_attestation_history_page`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Page {
    /// Entries in the requested order.
    pub items: Vec<Attestation>,
    /// Cursor to pass as `start_seq` for the next page, or `None` when the
    /// history is exhausted.
    pub next: Option<u64>,
}

/// Interface and capability metadata returned by `get_interface`, so
/// clients can negotiate features with one call instead of probing.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceInfo {
    /// Contract kind, e.g. `lafiya_attestation_registry`.
    pub contract_kind: Symbol,
    /// Public interface version; bumped on any breaking ABI change.
    pub interface_version: u32,
    /// Optional features enabled in this build.
    pub features: Vec<Symbol>,
    /// Storage schema version (stored `SchemaVersion`, default 1).
    pub schema_version: u32,
    /// Event schema version.
    pub event_version: u32,
    /// Public functions deprecated under `docs/stability-policy.md`.
    pub deprecated: Vec<Symbol>,
}

/// Instance storage TTL policy:
/// - Threshold: 30 days
/// - Extend to: 90 days
/// Derived from the typed `time::INSTANCE_*` constants.
const INSTANCE_BUMP_AMOUNT: u32 = time::INSTANCE_BUMP_AMOUNT.ledgers();
const INSTANCE_LIFETIME_THRESHOLD: u32 = time::INSTANCE_LIFETIME_THRESHOLD.ledgers();

/// Upper bound on a rate-limit window (30 days of ledgers). Keeps the
/// temporary `RateWindow` entry's TTL well inside the network's maximum
/// entry TTL.
const MAX_RATE_WINDOW_LEDGERS: u32 = time::MAX_RATE_WINDOW.ledgers();

/// Operational capabilities managed by the owner.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// May pause the contract.
    Guardian,
    /// May revoke all attestations for a record hash.
    Revoker,
}

/// Storage keys for the attestation registry.
///
/// UPGRADE SAFETY: `#[contracttype]` enums serialize variants by their
/// position index, so variant order and existing variants must never change
/// — append new variants at the end only. Reordering breaks decoding of
/// data written by earlier versions.
#[contracttype]
#[derive(Clone)]
enum DataKey {
    /// The address authorized to (re)point `AttesterRegistry` and to upgrade
    /// the contract.
    Admin,
    /// Pending admin address for two-step admin transfer.
    PendingAdmin,
    /// The deployed `attester-registry` contract consulted on every `attest` call.
    AttesterRegistry,
    /// Attestation slot for a record hash at a specific sequence number.
    Attestation(BytesN<32>, u64),
    /// Highest slot sequence number allocated for a record hash.
    AttestationSequence(BytesN<32>),
    /// Reserved legacy key. Retained at its enum position for storage
    /// compatibility; history windows are now derived from the sequence.
    AttestationCount(BytesN<32>),
    /// The storage schema version of the contract.
    SchemaVersion,
    /// Whether state-changing operations are currently paused.
    Paused,
    /// Ledger timestamp at which the pending admin proposal expires.
    PendingAdminExpiresAt,
    /// The global per-attester `RateLimit` (instance storage). Absent means
    /// attestations are not rate limited.
    RateLimit,
    /// Per-attester override of `RateLimit.max_per_window` (persistent storage).
    RateLimitOverride(Address),
    /// The attester's current `RateWindow` (temporary storage; expires with
    /// the window).
    RateWindow(Address),
    /// Explicit capabilities granted by the owner.
    Role(Role, Address),
    /// Maximum age of an attestation that may be reported as verified.
    MaxAttestationAge,
    /// A patient's one-time authorization for an attester and record hash.
    PatientConsent(BytesN<32>, Address, Address),
    /// The patient-selected expiry for an attestation consent grant.
    PatientConsentValidity(BytesN<32>, Address, Address),
    /// Expiry timestamp for an attestation at a specific sequence number.
    AttestationExpiry(BytesN<32>, u64),
    /// Legacy metadata for an anchored Merkle batch, keyed by its root only.
    /// Read-only: kept so batches anchored before attester namespacing stay
    /// resolvable. New batches use `AttesterBatch`.
    AttestationBatch(BytesN<32>),
    /// Metadata for an anchored Merkle batch, namespaced by its attester.
    AttesterBatch(Address, BytesN<32>),
    /// Whether an anchored batch was revoked as a whole.
    BatchRevoked(Address, BytesN<32>),
    /// Legacy (schema 4) revoked-leaf bitmap for one 128-leaf segment of an
    /// anchored batch. Read-only: folded into `BatchRevocationChunk` when the
    /// covering chunk is next written.
    BatchLeafRevoked(Address, BytesN<32>, u32),
    /// Single-use marker for a consumed consent token, keyed by its digest
    /// (temporary storage; expires after the token does).
    ConsentTokenUsed(BytesN<32>),
    /// Whether an attester withdrew a specific retained attestation.
    AttestationWithdrawn(BytesN<32>, u64),
    /// Whether all attestations for a record hash were revoked by a revoker.
    RecordRevoked(BytesN<32>),
    /// Highest attestation sequence covered by a revocation.
    RevokedThroughSequence(BytesN<32>),
    /// Previous version hash for a record hash.
    PreviousRecordHash(BytesN<32>),
    /// Next version hash for a record hash.
    NextRecordHash(BytesN<32>),
    /// Quorum policy configured for a record class.
    QuorumPolicy(Symbol),
    /// Record class assigned to a record hash.
    RecordClass(BytesN<32>),
    /// Distinct co-attester set for a record hash.
    CoAttesters(BytesN<32>),
    /// A patient-raised dispute overlay for a record hash and signer.
    Disputed(BytesN<32>, Address),
    /// Number of disputes open for a record hash (anti-spam bound).
    DisputeCount(BytesN<32>),
    /// A status-list segment commitment keyed by segment index.
    StatusListSegment(u32),
    /// The signed status-list root and its version.
    StatusListRoot,
    /// A dispute nonce already consumed by an ed25519 signer key.
    DisputeNonce(BytesN<32>, u64),
    /// The `facility-registry` consulted for facility-scoped attestations.
    FacilityRegistry,
    /// Class and facility of the attestation at a specific sequence number.
    AttestationScope(BytesN<32>, u64),
    /// Field coverage declared by an attester for a record hash.
    AttestationCoverage(BytesN<32>, Address),
}

/// Revoker-configured per-attester attestation rate limit: at most
/// `max_per_window` attestations per attester in any window of
/// `window_ledgers` ledgers.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RateLimit {
    pub max_per_window: u32,
    pub window_ledgers: u32,
}

/// Result of `check_invariants`: `violations` names every failed check.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvariantReport {
    pub ok: bool,
    /// Number of invariants evaluated (fixed per contract version).
    pub checked: u32,
    pub violations: Vec<Symbol>,
}

/// An attester's fixed rate-limit window: the ledger it started at and the
/// number of attestations recorded in it so far.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RateWindow {
    pub window_start_ledger: u32,
    pub count: u32,
}

/// A single attestation: proof that `attester` verified the off-chain
/// record whose hash is the lookup key, at `timestamp`. Never contains the
/// underlying health data.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attestation {
    /// The allowlisted attester that verified the record.
    pub attester: Address,
    /// Ledger timestamp at which the attestation was recorded.
    pub timestamp: u64,
    /// Commitment scheme version: `0` is legacy/unversioned, `1` is LRC-1.
    pub commitment_version: u32,
}

/// Current version of the `FieldCoverage` bitmap layout.
pub const COVERAGE_VERSION: u32 = 1;
/// Coverage bits (version 1): blood group, genotype, allergies, medications, conditions.
pub const COVERAGE_BITS_V1: u32 = 0b1_1111;
/// Attestation class of each coverage bit (index = bit), looked up in the
/// `attester-registry` capability matrix. Keep in step with the mapping table
/// in `docs/specs/attester-tiers.md`.
pub const COVERAGE_CLASSES_V1: [&str; 5] = [
    "blood_group",
    "genotype",
    "allergies",
    "medication",
    "conditions",
];

/// Which categories of the emergency card an attester actually verified.
/// Bits (v1): 0 blood group, 1 genotype, 2 allergies, 3 medications,
/// 4 conditions. An attestation with no stored coverage has unknown coverage
/// (legacy attestations and plain `attest` calls).
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldCoverage {
    pub version: u32,
    pub bitmap: u32,
}

/// Emitted when an attestation declares its verified-field coverage.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationCoverageRecorded {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub coverage_version: u32,
    pub coverage_bitmap: u32,
}

/// Metadata for a batch of record commitments anchored by one attester.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttestationBatch {
    /// The allowlisted attester authorizing every leaf in the batch.
    pub attester: Address,
    /// Ledger timestamp at which the root was anchored.
    pub timestamp: u64,
    /// Number of record commitments represented by the Merkle root.
    pub leaf_count: u32,
}

/// An attestation together with its freshness status. Attestations written
/// before expiry tracking was introduced have no expiry and are treated stale.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttestationStatus {
    /// The attestation being checked.
    pub attestation: Attestation,
    /// Timestamp selected by the patient when authorizing this attestation.
    pub expires_at: Option<u64>,
    /// Whether the expiry has passed, or is unknown for a legacy attestation.
    pub is_expired: bool,
}

/// One attestation to submit in a batch, optionally linked to a previous
/// record version. Each request needs the patient's matching consent.
#[contracttype]
#[derive(Clone, Debug)]
pub struct AttestationRequest {
    pub attester: Address,
    pub patient: Address,
    pub record_hash: BytesN<32>,
    pub previous_record_hash: Option<BytesN<32>>,
}

/// Context an attestation was made under: the class checked against the
/// attester's tier, and the facility the attester acted for.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttestationScope {
    pub class: Option<Symbol>,
    pub facility_id: Option<u64>,
}

/// One entry of `batch_attest_with_scope`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedAttestationRequest {
    pub attester: Address,
    pub patient: Address,
    pub record_hash: BytesN<32>,
    pub previous_record_hash: Option<BytesN<32>>,
    pub scope: AttestationScope,
}

/// Summary state for a record hash, distinguishing absent verification from
/// an explicit withdrawal or revocation.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordStatus {
    NeverAttested,
    Verified,
    Withdrawn,
    Revoked,
}

/// Status of one attester's verification for a record hash.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttesterAttestationStatus {
    NeverAttested,
    Active,
    Withdrawn,
    Revoked,
}

/// Quorum policy for a record class: at least `required` distinct attesters
/// must have active co-attestations before the record is reported verified.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuorumPolicy {
    pub required: u32,
}

/// Aggregated quorum view for a record hash. Exposes only public counts and
/// whether the configured policy is satisfied.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuorumStatus {
    /// Number of distinct active co-attesters.
    pub count: u32,
    /// Required distinct attesters, or `0` when no policy applies.
    pub required: u32,
    /// Whether `count >= required` (or no policy applies).
    pub satisfied: bool,
    /// Quorum policy version the verdict was evaluated against.
    pub policy_version: u32,
}

/// Quorum requirement captured for a record when its first attestation
/// lands, so later policy changes cannot flip existing verdicts.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuorumSnapshot {
    pub policy_version: u32,
    pub required: u32,
}

/// Maximum number of hashes returned by `get_record_lineage`.
pub const MAX_LINEAGE_DEPTH: u32 = 64;

/// Emitted when a patient revokes an unconsumed consent grant.
#[contractevent]
#[derive(Clone, Debug)]
pub struct ConsentRevoked {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub patient: Address,
    pub attester: Address,
}

/// Emitted when the admin explicitly re-evaluates a record against the
/// current quorum policy.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RecordQuorumReevaluated {
    #[topic]
    pub record_hash: BytesN<32>,
    pub old_policy_version: u32,
    pub new_policy_version: u32,
    pub required: u32,
}

/// Verification state surfaced to verifiers, including the dispute overlay.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationState {
    NeverAttested,
    Verified,
    Disputed,
    Withdrawn,
    Revoked,
}

/// A versioned status-list segment commitment.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusListSegment {
    pub index: u32,
    pub version: u32,
    pub commitment: BytesN<32>,
}

/// The signed status-list root published for offline verifiers.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusListRoot {
    pub version: u32,
    pub root: BytesN<32>,
}

/// Emitted when the admin changes the maximum attestation age. The change is
/// prospective: attestations recorded earlier keep their stored expiry.
#[contractevent]
#[derive(Clone, Debug)]
pub struct MaxAttestationAgeChanged {
    pub old: u64,
    pub new: u64,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when the current admin nominates a successor.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferProposed {
    #[topic]
    pub current_admin: Address,
    #[topic]
    pub proposed_admin: Address,
    pub expires_at: u64,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a pending admin transfer is cancelled.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferCancelled {
    #[topic]
    pub admin: Address,
    #[topic]
    pub proposed_admin: Address,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when admin ownership finishes transferring to a new address.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferred {
    #[topic]
    pub previous_admin: Address,
    #[topic]
    pub new_admin: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a new attestation is recorded for a record hash.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationRecorded {
    #[topic]
    pub record_hash: BytesN<32>,
    /// The allowlisted attester that verified the record.
    pub attester: Address,
    /// Ledger timestamp at which the attestation was recorded.
    pub timestamp: u64,
    /// Patient-selected timestamp after which responders should treat this
    /// verification as stale.
    pub expires_at: u64,
    /// Commitment scheme version of the attested record.
    pub commitment_version: u32,
    /// Sequence number of the retained slot written by this event.
    pub sequence: u64,
    /// Sequence number evicted from the bounded FIFO history, if any.
    pub evicted_sequence: Option<u64>,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester withdraws their own attestation.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationWithdrawn {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub attester: Address,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a new record hash is linked to its previous version.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RecordVersionLinked {
    #[topic]
    pub previous_record_hash: BytesN<32>,
    #[topic]
    pub record_hash: BytesN<32>,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attestation is revoked.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationRevoked {
    #[topic]
    pub record_hash: BytesN<32>,
    /// Revoker who authorized the revocation.
    pub by: Address,
    /// Number of active attestations that were revoked.
    pub removed_count: u64,
    /// Non-sensitive, concise reason code supplied by the revoker.
    pub reason: Symbol,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester anchors a Merkle root for multiple records.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationBatchAnchored {
    #[topic]
    pub root: BytesN<32>,
    /// The allowlisted attester authorizing every leaf in the batch.
    pub attester: Address,
    /// Ledger timestamp at which the root was anchored.
    pub timestamp: u64,
    /// Number of record commitments represented by the Merkle root.
    pub leaf_count: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an anchored batch is revoked as a whole.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationBatchRevoked {
    #[topic]
    pub root: BytesN<32>,
    pub attester: Address,
    pub by: Address,
    pub seq: u64,
}

/// Emitted when a single leaf of an anchored batch is revoked.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationBatchLeafRevoked {
    #[topic]
    pub root: BytesN<32>,
    pub attester: Address,
    pub leaf_index: u32,
    pub by: Address,
    pub seq: u64,
}

/// Emitted when an attester records the last attestation its rate-limit
/// window allows. Published at most once per attester per window, so it
/// cannot itself be used to spam; further attempts in the window fail with
/// `Error::RateLimited` and, as failed invocations, publish no events.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RateLimitHit {
    #[topic]
    pub attester: Address,
    /// First ledger at which the attester may attest again.
    pub retry_after_ledger: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when the admin changes the global attestation rate limit.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RateLimitSet {
    /// Maximum attestations per attester per window; `0` disables limiting.
    pub max_per_window: u32,
    pub window_ledgers: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when anyone extends an attestation's storage lifetime.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationTtlExtended {
    #[topic]
    pub record_hash: BytesN<32>,
    /// Caller that paid for the extension.
    pub by: Address,
    /// New effective expiry timestamp.
    pub extend_to: u64,
}

/// Emitted when a patient raises a dispute overlay for a record hash.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationDisputed {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub signer: Address,
}

/// Emitted when a dispute overlay is cleared by an attester or admin.
#[contractevent]
#[derive(Clone, Debug)]
pub struct DisputeCleared {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub signer: Address,
    pub by: Address,
}

/// Emitted when the admin sets a quorum policy for a record class.
#[contractevent]
#[derive(Clone, Debug)]
pub struct QuorumPolicySet {
    #[topic]
    pub record_class: Symbol,
    pub required: u32,
}

/// Emitted when a status-list segment is published.
#[contractevent]
#[derive(Clone, Debug)]
pub struct StatusListSegmentPublished {
    #[topic]
    pub index: u32,
    pub version: u32,
    pub commitment: BytesN<32>,
}

/// Emitted when the contract is upgraded to new wasm.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Upgraded {
    #[topic]
    pub new_wasm_hash: BytesN<32>,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when state-changing operations are paused.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Paused {
    #[topic]
    pub by: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when state-changing operations are unpaused.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Unpaused {
    #[topic]
    pub by: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when the `attester-registry` contract this registry consults is repointed.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRegistryRepointed {
    #[topic]
    pub previous: Address,
    #[topic]
    pub new: Address,
    /// Interface version reported by the new registry.
    pub interface_version: u32,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Errors returned by the attestation registry's public entry points.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// Required registry configuration is missing from storage.
    /// @severity operator
    NotInitialized = 1,
    /// Reserved for compatibility with the removed public initializer.
    /// @severity operator
    AlreadyInitialized = 2,
    /// The caller is not allowlisted by the `attester-registry` contract.
    AttesterNotAllowlisted = 3,
    /// `accept_admin` was called with no pending admin transfer. Admin transfer is a
    /// two-step flow: the current admin must first call `propose_admin` to nominate a
    /// successor, then the nominated address must call `accept_admin` to complete the
    /// transfer. This error is returned when `accept_admin` is called before a
    /// corresponding `propose_admin` call has set a pending admin.
    NoPendingTransfer = 4,
    /// The configured `attester-registry` address does not implement the expected interface. Re-run `set_attester_registry` with the correct address, or check your network configuration.
    /// @severity operator
    InvalidRegistryWiring = 5,
    /// No attestation exists for the given record hash / sequence.
    AttestationNotFound = 6,
    /// The requested operation is blocked while the contract is paused.
    ContractPaused = 7,
    /// The proposed admin address is not a valid successor.
    InvalidAdminProposal = 8,
    /// The pending admin proposal has expired.
    ProposalExpired = 9,
    /// The attester has used up its rate-limit window. Call
    /// `get_rate_limit_retry_after` for the first ledger it may attest again.
    RateLimited = 10,
    /// `window_ledgers` was `0` or longer than 30 days of ledgers.
    InvalidRateLimit = 11,
    /// The supplied address has not been granted the required role.
    RoleNotGranted = 12,
    /// `migrate()` was called when no storage migration is pending.
    MigrationNotRequired = 13,
    /// No unexpired patient consent grant matches this attester, patient and record hash.
    PatientConsentRequired = 14,
    /// The patient's consent grant has expired.
    PatientConsentExpired = 15,
    /// The current ledger timestamp cannot be safely advanced to calculate a time bound.
    TimestampOverflow = 16,
    /// The patient-selected attestation expiry is not in the future or exceeds `now + max_attestation_age`.
    InvalidAttestationExpiry = 17,
    /// The configured attester-registry could not be called.
    AttesterRegistryUnavailable = 18,
    /// A Merkle batch must contain at least one record.
    EmptyBatch = 19,
    /// The Merkle root has already been anchored.
    BatchAlreadyAnchored = 20,
    /// The attester has no active attestation for the given record hash.
    AttestationNotOwned = 21,
    /// The supplied previous hash or version relationship is invalid.
    InvalidRecordVersion = 22,
    /// The batch contains more requests than the supported maximum.
    BatchTooLarge = 23,
    /// The commitment scheme version does not fit in one byte.
    InvalidCommitmentVersion = 24,
    /// `extend_attestation_ttl` was asked to shorten or not advance the TTL.
    TtlNotExtended = 25,
    /// The requested TTL horizon exceeds `MAX_TTL_HORIZON`.
    TtlHorizonExceeded = 26,
    /// The dispute signature was invalid or replayed.
    InvalidDisputeSignature = 27,
    /// The per-record dispute bound has been reached.
    DisputeLimitReached = 28,
    /// The caller is not permitted to clear this dispute.
    DisputeClearUnauthorized = 29,
    /// The supplied status-list segment is malformed or stale.
    InvalidStatusListSegment = 30,
    /// A `String` or `Bytes` argument failed the shared bounded validator.
    InvalidInput = 32,
    /// The record already has an attestation, so its class can no longer change.
    RecordClassLocked = 31,
}

// Source-provenance metadata (SEP-46 `contractmetav0`, keys per SEP-55
// "Contract Build Verification"). Deterministic for a given commit:
// LAFIYA_GIT_COMMIT is injected by build.rs, see docs/releasing.md.
soroban_sdk::contractmeta!(
    key = "source_repo",
    val = "github:Lafiya-xyz/Lafiya-contract"
);
soroban_sdk::contractmeta!(key = "home_domain", val = "lafiya-xyz.github.io");
soroban_sdk::contractmeta!(key = "crate_name", val = env!("CARGO_PKG_NAME"));
soroban_sdk::contractmeta!(key = "crate_version", val = env!("CARGO_PKG_VERSION"));
soroban_sdk::contractmeta!(key = "source_rev", val = env!("LAFIYA_GIT_COMMIT"));
soroban_sdk::contractmeta!(key = "interface_version", val = "3");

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
    ///
    /// Schema 5 packs batch leaf revocations into 256-leaf chunks. It is
    /// lazy for the same reason: revoked batches cannot be enumerated on
    /// chain, so `revoke_batch_leaf` folds the legacy segments of a chunk
    /// when it first writes that chunk, and reads consult both layouts.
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
    /// allowlist checks. Requires the admin's authorization. The candidate
    /// must report the attester-registry kind and a supported interface
    /// version from `get_interface`, and must answer allowlist queries;
    /// otherwise returns `InvalidRegistryWiring`. Emits
    /// `AttesterRegistryRepointed` for indexer/audit visibility.
    pub fn set_attester_registry(env: Env, new_registry: Address) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();

        let interface_version = Self::probe_attester_registry(&env, &new_registry)
            .ok_or(Error::InvalidRegistryWiring)?;

        let major = Self::dependency_major(&env, &new_registry)?;
        let previous = Self::attester_registry(&env)?;

        storage::set(&env, &DataKey::AttesterRegistry, &new_registry);
        storage::set(&env, &DataKey::AttesterRegistryMajor, &major);

        AttesterRegistryRepointed {
            previous,
            new: new_registry,
            interface_version,
            contract_kind: Symbol::new(&env, "attestation_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);

        Ok(())
    }

    /// Re-read the interface major versions of the configured
    /// `attester-registry` and `facility-registry` dependencies and update the
    /// stored majors. Requires the admin's authorization.
    ///
    /// Dependents fail closed with `IncompatibleDependency` when a dependency's
    /// interface major version no longer matches the stored value. After an
    /// intentional dependency upgrade the admin runs this entry point to
    /// re-negotiate the majors and resume calls.
    pub fn refresh_dependencies(env: Env) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();

        let attester_registry = Self::attester_registry(&env)?;
        let attester_major = Self::dependency_major(&env, &attester_registry)?;
        storage::set(&env, &DataKey::AttesterRegistryMajor, &attester_major);

        if let Some(facility_registry) = Self::facility_registry(&env) {
            let facility_major = Self::dependency_major(&env, &facility_registry)?;
            storage::set(&env, &DataKey::FacilityRegistryMajor, &facility_major);
        }

        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Pause the contract, blocking `attest` until `unpause` is called.
    /// Requires the shared Guardian role (see `lafiya_contract_common`).
    pub fn pause(env: Env, guardian: Address) -> Result<(), Error> {
        Self::require_guardian(&env, &guardian)?;
        storage::set(&env, &DataKey::Paused, &true);
        Paused {
            by: guardian,
            contract_kind: Symbol::new(&env, "attestation_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        Ok(())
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
    /// `attester-registry` via `resolve_session` with the `attest` scope.
    /// That call alone decides session validity: expiry, scope, generation
    /// and the attester's allowlist state. The attestation is recorded under
    /// the resolved attester, so rate-limit and consent checks apply
    /// unchanged. `session_pk` must be the account (`G...`) address of the
    /// delegated ed25519 key.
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
    /// verified (`FieldCoverage`, version `COVERAGE_VERSION`). The attester's
    /// tier must permit every declared category. Re-attesting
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
        let mut bitmap = 0u32;
        // loop-bound: MAX_HISTORY -- <=10 history entries, one status read each
        for attestation in Self::get_attestation_history(env.clone(), record_hash.clone()).iter() {
            if Self::get_attester_attestation_status(
                env.clone(),
                record_hash.clone(),
                attestation.attester.clone(),
            ) != AttesterAttestationStatus::Active
            {
                continue;
            }
            if let Some(c) = Self::get_attestation_coverage(
                env.clone(),
                record_hash.clone(),
                attestation.attester,
            ) {
                bitmap |= c.bitmap;
            }
        }
        (bitmap != 0).then_some(FieldCoverage {
            version: COVERAGE_VERSION,
            bitmap,
        })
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
        attester.require_auth();
        Self::require_not_paused(&env)?;
        Self::require_allowlisted_attester(&env, &attester)?;
        if let Some(class) = class.clone() {
            validate::bounded_ascii(&class.to_string(), validate::MAX_SYMBOL_LEN)
                .map_err(|_| Error::InvalidInput)?;
            let registry_id = Self::attester_registry(&env)?;
            Self::require_dependency_major(&env, &registry_id, &DataKey::AttesterRegistryMajor)?;
            match AttesterRegistryClient::new(&env, &registry_id)
                .try_is_class_allowed(&attester, &class)
            {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => return Err(Error::AttesterTierInsufficient),
                _ => return Err(Error::AttesterRegistryUnavailable),
            }
        }
        if let Some(facility_id) = facility_id {
            let facility_registry: Address = env
                .storage()
                .instance()
                .get(&DataKey::FacilityRegistry)
                .ok_or(Error::FacilityRegistryNotSet)?;
            Self::require_dependency_major(
                &env,
                &facility_registry,
                &DataKey::FacilityRegistryMajor,
            )?;
            // Prefer the effective-affiliation view, which reports whether the
            // attester is still active. Fall back to the plain affiliation
            // check for facility registries that predate the effective view.
            let facility = FacilityRegistryClient::new(&env, &facility_registry);
            match facility.try_get_effective_affiliation(&facility_id, &attester) {
                Ok(Ok(effective)) => {
                    if !effective.affiliated
                        || !effective.attester_active
                        || !effective.facility_active
                    {
                        return Err(Error::FacilityNotAffiliated);
                    }
                }
                Ok(Err(_)) => return Err(Error::FacilityNotAffiliated),
                Err(_) => match facility.try_is_affiliated(&facility_id, &attester) {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => return Err(Error::FacilityNotAffiliated),
                    _ => return Err(Error::FacilityNotAffiliated),
                },
            }
        }
        Self::record_attestation(
            &env,
            attester,
            patient,
            record_hash,
            0,
            None,
            Some(scope),
        )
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
        Self::admin(&env)?.require_auth();
        let major = Self::dependency_major(&env, &facility_registry)?;
        env.storage()
            .instance()
            .set(&DataKey::FacilityRegistry, &facility_registry);
        env.storage()
            .instance()
            .set(&DataKey::FacilityRegistryMajor, &major);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// The configured `facility-registry`, if any.
    pub fn get_facility_registry(env: Env) -> Option<Address> {
        admin::get_facility_registry(env)
    }

    /// Record up to `MAX_BATCH_SIZE` attestations in one transaction. Each
    /// attester must authorize their request; allowlist status is checked once
    /// per distinct attester in the batch.
    pub fn batch_attest(
        env: Env,
        requests: Vec<AttestationRequest>,
    ) -> Result<Vec<Attestation>, Error> {
        batch::batch_attest(env, requests)
    }

    /// Like `batch_attest`, but each request carries a scope that is enforced
    /// exactly as in `attest_with_scope`. One rejected scope fails the batch.
    pub fn batch_attest_with_scope(
        env: Env,
        requests: Vec<ScopedAttestationRequest>,
    ) -> Result<Vec<Attestation>, Error> {
        if requests.len() > BATCH_LIMIT {
            return Err(Error::BatchTooLarge);
        }
        Self::require_not_paused(&env)?;

        let mut checked_attesters: Vec<Address> = Vec::new(&env);
        let mut checked_scopes: Vec<(Address, AttestationScope)> = Vec::new(&env);
        let mut results = Vec::new(&env);

        // loop-bound: BATCH_LIMIT -- <=50 requests; registry calls once per distinct scope
        for request in requests.iter() {
            if !checked_attesters.contains(&request.attester) {
                request.attester.require_auth();
                Self::require_allowlisted_attester(&env, &request.attester)?;
                checked_attesters.push_back(request.attester.clone());
            }
            let checked = (request.attester.clone(), request.scope.clone());
            if !checked_scopes.contains(&checked) {
                Self::require_scope_permitted(&env, &request.attester, &request.scope)?;
                checked_scopes.push_back(checked);
            }
            results.push_back(Self::record_attestation(
                &env,
                request.attester,
                request.patient,
                request.record_hash,
                0,
                request.previous_record_hash,
                Some(request.scope),
            )?);
        }

        Ok(results)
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

    /// Revoke one leaf of an anchored batch. Storage is one 256-bit bitmap per
    /// chunk containing a revoked leaf, so a full batch needs at most four
    /// entries. Revoking an already revoked leaf succeeds without emitting a
    /// second event.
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
        Self::require_role(&env, Role::Revoker, &revoker)?;
        validate::bounded_ascii(&reason.to_string(), validate::MAX_SYMBOL_LEN)
            .map_err(|_| Error::InvalidInput)?;

        let sequence: u64 = storage::get(&env, &DataKey::AttestationSequence(record_hash.clone()))
            .ok_or(Error::AttestationNotFound)?;

        let mut removed_count = 0u64;
        let mut revoked_attesters: Vec<Address> = Vec::new(&env);
        // loop-bound: MAX_HISTORY -- <=10 persistent reads
        for seq in Self::history_start(sequence)..=sequence {
            if Self::slot_is_active(&env, &record_hash, seq) {
                removed_count += 1;
                if let Some(attestation) = storage::get::<_, Attestation>(
                    &env,
                    &DataKey::Attestation(record_hash.clone(), seq),
                ) {
                    if !revoked_attesters.contains(&attestation.attester) {
                        revoked_attesters.push_back(attestation.attester);
                    }
                }
            }
        }

        storage::set(&env, &DataKey::RecordRevoked(record_hash.clone()), &true);
        storage::set(
            &env,
            &DataKey::RevokedThroughSequence(record_hash.clone()),
            &sequence,
        );
        storage::extend_ttl(
            &env,
            &DataKey::RecordRevoked(record_hash.clone()),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        storage::extend_ttl(
            &env,
            &DataKey::RevokedThroughSequence(record_hash.clone()),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );

        AttestationRevoked {
            record_hash,
            by: revoker,
            removed_count,
            reason,
            contract_kind: Symbol::new(&env, "attestation_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);

        // One-way receipt: let the registry count revocations per attester
        // for objective probation-exit criteria. A registry that predates
        // receipts (or fails the call) is ignored.
        // loop-bound: MAX_HISTORY -- <=10 distinct attesters taken from the history ring, one call each
        for attester in revoked_attesters.iter() {
            Self::emit_revocation_receipt(&env, &attester);
        }

        Ok(())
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
        Self::admin(&env)?.require_auth();
        validate::bounded_ascii(&record_class.to_string(), validate::MAX_SYMBOL_LEN)
            .map_err(|_| Error::InvalidInput)?;
        if Self::has_any_attestation(&env, &record_hash) {
            return Err(Error::RecordClassLocked);
        }
        env.storage()
            .persistent()
            .set(&DataKey::RecordClass(record_hash), &record_class);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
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
    ///
    /// `required` and `policy_version` come from the snapshot taken at the
    /// record's first attestation, so later policy changes do not alter the
    /// verdict until `reevaluate_record` is called (ADR-0013 section 6). A
    /// record with no attestation yet reports the current policy.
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
        let limit = max.min(MAX_LINEAGE_DEPTH);
        let mut lineage = Vec::new(&env);
        let mut current = Some(record_hash);
        // loop-bound: MAX_LINEAGE_DEPTH -- <=64 hops, checked first in the body
        while let Some(hash) = current {
            if lineage.len() >= limit || lineage.contains(&hash) {
                break;
            }
            current = storage::get(&env, &DataKey::NextRecordHash(hash.clone()));
            lineage.push_back(hash);
        }
        lineage
    }

    /// Raise a patient dispute overlay for `record_hash`. The patient's
    /// ed25519 key `signer_key` signs the v2 dispute message
    /// (docs/specs/dispute-signature-v2.md), which binds the network, this
    /// contract, the record, the signer, a nonce and an expiry. Each nonce is
    /// single-use per key. A record has at most `MAX_DISPUTES_PER_RECORD`
    /// open disputes and each key at most one of them, whatever `signer` it
    /// names; either bound returns `DisputeLimitReached` (ADR-0026).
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
    /// Clearing frees the record's dispute slot; once no dispute is open the
    /// record stops reporting `Disputed`.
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
    ///
    /// Deprecated: use `get_attestation_history_page` instead. Kept as a
    /// shim for one interface minor version.
    pub fn get_attestation_history(env: Env, record_hash: BytesN<32>) -> Vec<Attestation> {
        history::get_attestation_history(env, record_hash)
    }

    /// Paginated, bounded variant of `get_attestation_history`.
    ///
    /// Returns at most `min(limit, MAX_HISTORY_PAGE)` entries starting at
    /// sequence `start_seq` (defaults to the oldest retained slot), in the
    /// requested `order`. `Page::next` is the sequence to pass as `start_seq`
    /// for the following page, or `None` when the history is exhausted.
    /// Callable by anyone.
    pub fn get_attestation_history_page(
        env: Env,
        record_hash: BytesN<32>,
        start_seq: Option<u64>,
        limit: u32,
        order: Order,
    ) -> Page {
        let mut items = Vec::new(&env);
        let Some(ring) = Self::load_history(&env, &record_hash) else {
            return Page { items, next: None };
        };
        let sequence: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationSequence(record_hash.clone()))
            .unwrap_or(0);
        let first = Self::history_start(sequence);
        let cap = MAX_HISTORY as u32;
        let take = limit.min(MAX_HISTORY_PAGE).min(ring.len);
        if take == 0 || ring.len == 0 {
            return Page { items, next: None };
        }
        // Logical index of the first entry to return, oldest-first.
        let start_index: u32 = match start_seq {
            None => 0,
            Some(seq) => {
                if seq <= first {
                    0
                } else {
                    let offset = seq - first;
                    if offset >= ring.len as u64 {
                        return Page { items, next: None };
                    }
                    offset as u32
                }
            }
        };
        let mut next = None;
        match order {
            Order::Ascending => {
                let end = (start_index + take).min(ring.len);
                for i in start_index..end {
                    let idx = (ring.head + i) % cap;
                    if let Some(attestation) = ring.entries.get(idx) {
                        items.push_back(attestation);
                    }
                }
                if end < ring.len {
                    next = Some(first + end as u64);
                }
            }
            Order::Descending => {
                // Walk backwards from the newest entry at or before
                // `start_index` (inclusive when a cursor is supplied).
                let mut cursor = match start_seq {
                    None => ring.len - 1,
                    Some(_) => start_index.min(ring.len - 1),
                };
                let mut taken = 0u32;
                loop {
                    let idx = (ring.head + cursor) % cap;
                    if let Some(attestation) = ring.entries.get(idx) {
                        items.push_back(attestation);
                    }
                    taken += 1;
                    if taken >= take || cursor == 0 {
                        break;
                    }
                    cursor -= 1;
                }
                if cursor > 0 {
                    next = Some(first + cursor as u64);
                }
            }
        }
        Page { items, next }
    }

    /// Look up the retained attestation history with expiry status for each
    /// entry. Attestations without an expiry are treated stale.
    pub fn get_attestation_history_status(
        env: Env,
        record_hash: BytesN<32>,
    ) -> Vec<AttestationStatus> {
        let mut history = Vec::new(&env);
        let Some(ring) = Self::load_history(&env, &record_hash) else {
            return history;
        };
        let sequence: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationSequence(record_hash.clone()))
            .unwrap_or(0);
        let cap = MAX_HISTORY as u32;
        // loop-bound: MAX_HISTORY -- <=10 ring entries, in-memory
        for i in 0..ring.len {
            let idx = (ring.head + i) % cap;
            if let Some(attestation) = ring.entries.get(idx) {
                // The slot's sequence is the newest sequence minus the
                // distance from the newest logical entry.
                let seq = sequence.saturating_sub((ring.len - 1 - i) as u64);
                history.push_back(Self::attestation_status(
                    &env,
                    &record_hash,
                    seq,
                    attestation,
                ));
            }
        }
        history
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
        let limit: RateLimit = storage::get(&env, &DataKey::RateLimit)?;
        let max = Self::max_per_window(&env, &attester, &limit);
        let window = Self::current_window(&env, &attester, &limit)?;
        if window.count >= max {
            Some(
                window
                    .window_start_ledger
                    .saturating_add(limit.window_ledgers),
            )
        } else {
            None
        }
    }

    fn max_per_window(env: &Env, attester: &Address, limit: &RateLimit) -> u32 {
        storage::get(env, &DataKey::RateLimitOverride(attester.clone()))
            .unwrap_or(limit.max_per_window)
    }

    /// The attester's still-open window, or `None` if it has rolled over or
    /// its temporary entry has expired.
    fn current_window(env: &Env, attester: &Address, limit: &RateLimit) -> Option<RateWindow> {
        let window: RateWindow = storage::get(env, &DataKey::RateWindow(attester.clone()))?;
        let now = env.ledger().sequence();
        if now
            >= window
                .window_start_ledger
                .saturating_add(limit.window_ledgers)
        {
            None
        } else {
            Some(window)
        }
    }

    /// Count one attestation against `attester`'s window, or fail with
    /// `RateLimited` if the window is full. The window lives in temporary
    /// storage; if the entry is archived early the attester simply starts a
    /// fresh window (fails open), which is acceptable for rate limiting.
    fn consume_rate_limit(env: &Env, attester: &Address) -> Result<(), Error> {
        Self::consume_rate_limit_units(env, attester, 1)
    }

    /// Like `consume_rate_limit`, charging `units` attestations at once.
    fn consume_rate_limit_units(env: &Env, attester: &Address, units: u32) -> Result<(), Error> {
        let limit: RateLimit = match storage::get(env, &DataKey::RateLimit) {
            Some(limit) => limit,
            None => return Ok(()),
        };
        let max = Self::max_per_window(env, attester, &limit);
        let now = env.ledger().sequence();
        let mut window = Self::current_window(env, attester, &limit).unwrap_or(RateWindow {
            window_start_ledger: now,
            count: 0,
        });
        if window.count.saturating_add(units) > max {
            return Err(Error::RateLimited);
        }
        window.count += units;

        let window_end = window
            .window_start_ledger
            .saturating_add(limit.window_ledgers);
        let key = DataKey::RateWindow(attester.clone());
        storage::set(env, &key, &window);
        let remaining = window_end - now;
        storage::extend_ttl(env, &key, remaining, remaining);

        if window.count == max {
            RateLimitHit {
                attester: attester.clone(),
                retry_after_ledger: window_end,
                seq: storage::next_event_seq(env),
            }
            .publish(env);
        }
        Ok(())
    }

    /// Enforce the rate cap an attester is under while on probation. A
    /// registry that predates probation (or fails the call) imposes no cap.
    fn consume_probation_cap(env: &Env, attester: &Address) -> Result<(), Error> {
        Self::consume_probation_units(env, attester, 1)
    }

    /// Like `consume_probation_cap`, charging `units` attestations at once.
    fn consume_probation_units(env: &Env, attester: &Address, units: u32) -> Result<(), Error> {
        let Ok(registry_id) = Self::attester_registry(env) else {
            return Ok(());
        };
        let Ok(Ok(Some(limits))) =
            AttesterRegistryClient::new(env, &registry_id).try_get_probation_limits(attester)
        else {
            return Ok(());
        };
        if limits.rate_cap == 0 {
            return Ok(());
        }
        let now = env.ledger().sequence();
        let key = DataKey::ProbationWindow(attester.clone());
        let mut window = env
            .storage()
            .temporary()
            .get::<_, RateWindow>(&key)
            .filter(|window| {
                now < window
                    .window_start_ledger
                    .saturating_add(limits.rate_window_ledgers)
            })
            .unwrap_or(RateWindow {
                window_start_ledger: now,
                count: 0,
            });
        if window.count.saturating_add(units) > limits.rate_cap {
            return Err(Error::ProbationRateLimited);
        }
        window.count += units;
        let remaining = window
            .window_start_ledger
            .saturating_add(limits.rate_window_ledgers)
            - now;
        env.storage().temporary().set(&key, &window);
        env.storage()
            .temporary()
            .extend_ttl(&key, remaining, remaining);
        Ok(())
    }

    /// Emit a one-way attestation receipt to the registry. Best-effort: a
    /// registry that predates receipts (or fails the call) is ignored so the
    /// attestation itself is never blocked by counter bookkeeping.
    fn emit_attestation_receipt(env: &Env, attester: &Address) {
        let Ok(registry_id) = Self::attester_registry(env) else {
            return;
        };
        let _ = AttesterRegistryClient::new(env, &registry_id)
            .try_record_attestation_receipt(attester);
    }

    /// Emit a one-way revocation receipt to the registry. Best-effort.
    fn emit_revocation_receipt(env: &Env, attester: &Address) {
        let Ok(registry_id) = Self::attester_registry(env) else {
            return;
        };
        let _ = AttesterRegistryClient::new(env, &registry_id)
            .try_record_revocation_receipt(attester);
    }

    /// Emit a one-way upheld-dispute receipt to the registry. Best-effort.
    fn emit_dispute_upheld_receipt(env: &Env, attester: &Address) {
        let Ok(registry_id) = Self::attester_registry(env) else {
            return;
        };
        let _ = AttesterRegistryClient::new(env, &registry_id)
            .try_record_dispute_upheld_receipt(attester);
    }

    /// Enforce a scope: the attester's tier must permit the class, and the
    /// attester must be effectively affiliated with the facility.
    fn require_scope_permitted(
        env: &Env,
        attester: &Address,
        scope: &AttestationScope,
    ) -> Result<(), Error> {
        if let Some(class) = &scope.class {
            Self::require_class_permitted(env, attester, class)?;
        }
        if let Some(facility_id) = &scope.facility_id {
            let facility_registry: Address =
                storage::get(env, &DataKey::FacilityRegistry).ok_or(Error::FacilityRegistryNotSet)?;
            // Prefer the effective-affiliation view, which reports whether the
            // attester is still active. Fall back to the plain affiliation
            // check for facility registries that predate the effective view.
            let facility = FacilityRegistryClient::new(env, &facility_registry);
            let affiliated = match facility.try_get_effective_affiliation(facility_id, attester) {
                Ok(Ok(view)) => view.affiliated && view.attester_active && view.facility_active,
                Ok(Err(_)) => false,
                Err(_) => matches!(
                    facility.try_is_affiliated(facility_id, attester),
                    Ok(Ok(true))
                ),
            };
            if !affiliated {
                return Err(Error::FacilityNotAffiliated);
            }
        }
        Ok(())
    }

    /// Check every coverage category in `bitmap` against the attester's tier.
    fn require_coverage_permitted(
        env: &Env,
        attester: &Address,
        bitmap: u32,
    ) -> Result<(), Error> {
        // loop-bound: COVERAGE_CLASSES_V1 -- 5 categories
        for (bit, class) in COVERAGE_CLASSES_V1.iter().enumerate() {
            if bitmap & (1 << bit) != 0 {
                Self::require_class_permitted(env, attester, &Symbol::new(env, class))?;
            }
        }
        Ok(())
    }

    fn require_class_permitted(
        env: &Env,
        attester: &Address,
        class: &Symbol,
    ) -> Result<(), Error> {
        let registry_id = Self::attester_registry(env)?;
        match AttesterRegistryClient::new(env, &registry_id).try_is_class_allowed(attester, class) {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(Error::ScopeNotPermitted),
            _ => Err(Error::AttesterRegistryUnavailable),
        }
    }

    fn attester_registry(env: &Env) -> Result<Address, Error> {
        storage::get(env, &DataKey::AttesterRegistry).ok_or(Error::NotInitialized)
    }

    /// Best-effort interface check: the candidate registry must answer the
    /// regional allowlist query for a throwaway address without trapping.
    fn registry_is_compatible(env: &Env, registry_id: &Address) -> bool {
        let registry = AttesterRegistryClient::new(env, registry_id);
        let throwaway = env.current_contract_address();
        let region = String::from_str(env, "NG-LA");
        registry
            .try_is_attester_for_region(&throwaway, &region)
            .is_ok()
    }

    fn deprecated_reads(env: &Env) -> Vec<Symbol> {
        let mut deprecated = Vec::new(env);
        // loop-bound: DEPRECATED_READS -- fixed compile-time array
        for name in DEPRECATED_READS {
            deprecated.push_back(Symbol::new(env, name));
        }
        deprecated
    }

    fn max_attestation_age(env: &Env) -> u64 {
        storage::get(env, &DataKey::MaxAttestationAge).unwrap_or(DEFAULT_MAX_ATTESTATION_AGE)
    }

    /// Convert a target timestamp into a ledger-count bump, clamped to the
    /// instance TTL policy so the entry stays within network limits.
    ///
    /// Uses the declared close-time assumption (with safety factor) from
    /// `lafiya_contract_common::time` rather than a hard-coded ledger rate.
    fn ttl_bump_ledgers(env: &Env, target: u64) -> u32 {
        let now = env.ledger().timestamp();
        let seconds = lafiya_contract_common::time::Seconds::new(target.saturating_sub(now));
        let ledgers = seconds.to_ledgers_assuming_close_time();
        ledgers.ledgers().min(INSTANCE_BUMP_AMOUNT)
    }

    fn require_not_paused(env: &Env) -> Result<(), Error> {
        let paused: bool = storage::get(env, &DataKey::Paused).unwrap_or(false);
        if paused {
            return Err(Error::ContractPaused);
        }
        Ok(())
    }

    /// Check that `registry_id` is an attester-registry this build can use and
    /// return its interface version, or `None` if it is not.
    fn probe_attester_registry(env: &Env, registry_id: &Address) -> Option<u32> {
        let registry = AttesterRegistryClient::new(env, registry_id);
        // Read as a map, not a struct, so fields added later don't break this.
        let info = registry.try_get_interface().ok()?.ok()?;
        let kind = info.try_get(Symbol::new(env, "contract_kind")).ok()??;
        let kind = Symbol::try_from_val(env, &kind).ok()?;
        let version = info.try_get(Symbol::new(env, "interface_version")).ok()??;
        let version = u32::try_from_val(env, &version).ok()?;
        if kind != Symbol::new(env, ATTESTER_REGISTRY_KIND)
            || version != ATTESTER_REGISTRY_INTERFACE_VERSION
        {
            return None;
        }
        // This contract is never an attester, so a working allowlist says no.
        match registry.try_is_attester(&env.current_contract_address()) {
            Ok(Ok(false)) if Self::registry_is_compatible(env, registry_id) => Some(version),
            _ => None,
        }
    }

    fn require_allowlisted_attester(env: &Env, attester: &Address) -> Result<(), Error> {
        let registry_id = Self::attester_registry(env)?;
        let registry = AttesterRegistryClient::new(env, &registry_id);
        match registry.try_is_attester(attester) {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(Error::AttesterNotAllowlisted),
            _ => Err(Error::AttesterRegistryUnavailable),
        }
    }

    /// Resolve a delegated session key to its owning attester, mapping the
    /// registry's session errors to distinct contract errors.
    fn resolve_session(env: &Env, session_pk: &Address) -> Result<Address, Error> {
        let key = Self::account_public_key(env, session_pk).ok_or(Error::SessionNotFound)?;
        let registry_id = Self::attester_registry(env)?;
        let registry = AttesterRegistryClient::new(env, &registry_id);
        let scope = Symbol::new(env, "attest");
        match registry.try_resolve_session(&key, &scope) {
            Ok(Ok(session)) => Ok(session.attester),
            Err(Ok(error)) if error.is_type(ScErrorType::Contract) => {
                Err(Self::map_session_error(error.get_code()))
            }
            _ => Err(Error::AttesterRegistryUnavailable),
        }
    }

    /// The ed25519 public key behind an account address, or `None` for a
    /// contract address. The XDR is `ScVal::Address` (4-byte tag),
    /// `ScAddress::Account` (4 zero bytes), `PublicKey::Ed25519` (4 zero
    /// bytes), then the 32-byte key.
    fn account_public_key(env: &Env, address: &Address) -> Option<BytesN<32>> {
        let xdr = address.to_xdr(env);
        if xdr.len() != 44 || xdr.slice(4..12) != Bytes::from_array(env, &[0; 8]) {
            return None;
        }
        xdr.slice(12..44).try_into().ok()
    }

    /// Map a registry error code to a distinct contract error.
    ///
    /// Codes mirror the `attester-registry` `Error` discriminants:
    /// `AttesterNotFound = 7`, `SessionNotFound = 17`, `SessionExpired = 18`,
    /// `SessionScopeMismatch = 19`. Any other code fails closed as
    /// `AttesterRegistryUnavailable`.
    fn map_session_error(code: u32) -> Error {
        match code {
            7 => Error::AttesterNotAllowlisted,
            17 => Error::SessionNotFound,
            18 => Error::SessionExpired,
            19 => Error::SessionScopeMismatch,
            _ => Error::AttesterRegistryUnavailable,
        }
    }

    /// Load the versioned history layout for `record_hash`, converting a
    /// legacy `V1` vector into a `V2` ring buffer in memory. The converted
    /// layout is only persisted by the next write.
    fn load_history(env: &Env, record_hash: &BytesN<32>) -> Option<HistoryRing> {
        let layout: HistoryLayout = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationHistory(record_hash.clone()))?;
        Some(match layout {
            HistoryLayout::V2(ring) => ring,
            HistoryLayout::V1(entries) => Self::ring_from_vec(env, entries),
        })
    }

    /// Build a ring buffer from a legacy oldest-to-newest vector, retaining
    /// at most the newest `MAX_HISTORY` entries.
    fn ring_from_vec(env: &Env, entries: Vec<Attestation>) -> HistoryRing {
        let mut ring = Self::empty_ring(env);
        let len = entries.len();
        let start = len.saturating_sub(MAX_HISTORY as u32);
        // loop-bound: MAX_HISTORY -- <=10 newest entries, in-memory
        for i in start..len {
            if let Some(attestation) = entries.get(i) {
                Self::ring_push(&mut ring, attestation);
            }
        }
        ring
    }

    fn empty_ring(env: &Env) -> HistoryRing {
        let mut entries = Vec::new(env);
        // loop-bound: MAX_HISTORY -- 10 placeholder entries, in-memory
        for _ in 0..MAX_HISTORY {
            entries.push_back(Attestation {
                attester: env.current_contract_address(),
                timestamp: 0,
                commitment_version: 0,
            });
        }
        HistoryRing {
            entries,
            head: 0,
            len: 0,
        }
    }

    /// Append `attestation` to the ring, overwriting the oldest slot when
    /// full. O(1).
    fn ring_push(ring: &mut HistoryRing, attestation: Attestation) {
        let cap = MAX_HISTORY as u32;
        if ring.len < cap {
            let idx = (ring.head + ring.len) % cap;
            ring.entries.set(idx, attestation);
            ring.len += 1;
        } else {
            ring.entries.set(ring.head, attestation);
            ring.head = (ring.head + 1) % cap;
        }
    }

    /// Return the ring's entries in logical oldest-to-newest order.
    fn ring_to_vec(env: &Env, ring: &HistoryRing) -> Vec<Attestation> {
        let mut out = Vec::new(env);
        let cap = MAX_HISTORY as u32;
        // loop-bound: MAX_HISTORY -- <=10 ring entries, in-memory
        for i in 0..ring.len {
            let idx = (ring.head + i) % cap;
            if let Some(attestation) = ring.entries.get(idx) {
                out.push_back(attestation);
            }
        }
        out
    }

    /// First retained slot sequence for a record whose newest slot is `sequence`.
    fn history_start(sequence: u64) -> u64 {
        sequence.saturating_sub(MAX_HISTORY - 1).max(1)
    }

    fn revoked_through(env: &Env, record_hash: &BytesN<32>) -> u64 {
        storage::get(env, &DataKey::RevokedThroughSequence(record_hash.clone())).unwrap_or(0)
    }

    /// Whether the slot exists and is neither revoked nor withdrawn.
    fn slot_is_active(env: &Env, record_hash: &BytesN<32>, seq: u64) -> bool {
        seq > Self::revoked_through(env, record_hash)
            && storage::has(env, &DataKey::Attestation(record_hash.clone(), seq))
            && !storage::has(
                env,
                &DataKey::AttestationWithdrawn(record_hash.clone(), seq),
            )
    }

    /// The active slot with the newest timestamp (highest sequence wins ties).
    fn latest_active(env: &Env, record_hash: &BytesN<32>) -> Option<(u64, Attestation)> {
        let sequence: u64 = storage::get(env, &DataKey::AttestationSequence(record_hash.clone()))?;
        let revoked_through = Self::revoked_through(env, record_hash);

        let mut best: Option<(u64, Attestation)> = None;
        // loop-bound: MAX_HISTORY -- <=10 persistent reads
        for seq in (Self::history_start(sequence)..=sequence).rev() {
            if seq <= revoked_through
                || storage::has(
                    env,
                    &DataKey::AttestationWithdrawn(record_hash.clone(), seq),
                )
            {
                continue;
            }
            let Some(attestation) = storage::get::<_, Attestation>(
                env,
                &DataKey::Attestation(record_hash.clone(), seq),
            ) else {
                continue;
            };
            let newer = best
                .as_ref()
                .is_none_or(|(_, current)| attestation.timestamp > current.timestamp);
            if newer {
                best = Some((seq, attestation));
            }
        }
        best
    }

    fn attestation_status(
        env: &Env,
        record_hash: &BytesN<32>,
        sequence: u64,
        attestation: Attestation,
    ) -> AttestationStatus {
        let expires_at: Option<u64> = storage::get(
            env,
            &DataKey::AttestationExpiry(record_hash.clone(), sequence),
        );
        let is_expired = expires_at
            .map(|expiry| env.ledger().timestamp() >= expiry)
            .unwrap_or(true);
        AttestationStatus {
            attestation,
            expires_at,
            is_expired,
        }
    }

    /// Whether `record_hash` has any attestation or co-attestation.
    fn has_any_attestation(env: &Env, record_hash: &BytesN<32>) -> bool {
        storage::has(env, &DataKey::AttestationSequence(record_hash.clone()))
            || env
                .storage()
                .persistent()
                .get::<_, Vec<Address>>(&DataKey::CoAttesters(record_hash.clone()))
                .is_some_and(|set| !set.is_empty())
    }

    /// The quorum requirement the current policy assigns to `record_hash`.
    fn current_quorum(env: &Env, record_hash: &BytesN<32>) -> QuorumSnapshot {
        let required = env
            .storage()
            .persistent()
            .get::<_, Symbol>(&DataKey::RecordClass(record_hash.clone()))
            .and_then(|class| {
                env.storage()
                    .instance()
                    .get::<_, QuorumPolicy>(&DataKey::QuorumPolicy(class))
            })
            .map(|policy| policy.required)
            .unwrap_or(0);
        QuorumSnapshot {
            policy_version: env
                .storage()
                .instance()
                .get(&DataKey::QuorumPolicyVersion)
                .unwrap_or(0),
            required,
        }
    }

    /// Snapshot the current quorum policy for `record_hash` unless one exists.
    fn snapshot_quorum_if_absent(env: &Env, record_hash: &BytesN<32>) {
        let key = DataKey::RecordQuorumSnapshot(record_hash.clone());
        if !storage::has(env, &key) {
            storage::set(env, &key, &Self::current_quorum(env, record_hash));
        }
    }

    /// Validate and store the optional previous-version link. Returns the
    /// previous hash when a new link must be written.
    fn check_version_link(
        env: &Env,
        record_hash: &BytesN<32>,
        previous_record_hash: Option<BytesN<32>>,
    ) -> Result<Option<BytesN<32>>, Error> {
        let Some(previous_hash) = previous_record_hash else {
            return Ok(None);
        };
        if &previous_hash == record_hash
            || Self::latest_active(env, &previous_hash).is_none()
            || storage::get::<_, bool>(env, &DataKey::RecordRevoked(previous_hash.clone()))
                .unwrap_or(false)
        {
            return Err(Error::InvalidRecordVersion);
        }

        let existing_previous: Option<BytesN<32>> =
            storage::get(env, &DataKey::PreviousRecordHash(record_hash.clone()));
        let existing_next: Option<BytesN<32>> =
            storage::get(env, &DataKey::NextRecordHash(previous_hash.clone()));
        let current_next: Option<BytesN<32>> =
            storage::get(env, &DataKey::NextRecordHash(record_hash.clone()));
        if existing_previous
            .as_ref()
            .is_some_and(|existing| existing != &previous_hash)
            || existing_next
                .as_ref()
                .is_some_and(|existing| existing != record_hash)
            || (existing_previous.is_none() && current_next.is_some())
        {
            return Err(Error::InvalidRecordVersion);
        }
        Ok(existing_previous.is_none().then_some(previous_hash))
    }

    /// Read a dependency's interface major version from its `get_interface()`
    /// entry point. Fails closed with `IncompatibleDependency` when the
    /// dependency does not expose a readable interface.
    fn dependency_major(env: &Env, dependency: &Address) -> Result<u32, Error> {
        let client = InterfaceProbeClient::new(env, dependency);
        match client.try_get_interface() {
            Ok(Ok(interface)) => Ok(interface.version),
            _ => Err(Error::IncompatibleDependency),
        }
    }

    /// Fail closed when `dependency`'s current interface major version does not
    /// match the major version recorded in `major_key`.
    fn require_dependency_major(
        env: &Env,
        dependency: &Address,
        major_key: &DataKey,
    ) -> Result<(), Error> {
        let expected: u32 = storage::get(env, major_key).unwrap_or(0);
        let actual = Self::dependency_major(env, dependency)?;
        if expected == 0 || expected != actual {
            return Err(Error::IncompatibleDependency);
        }
        Ok(())
    }

    /// Require the shared Guardian role for `account`.
    fn require_guardian(env: &Env, account: &Address) -> Result<(), Error> {
        Self::require_role(env, Role::Guardian, account)
    }

    /// Resolve a batch by attester, falling back to the legacy root-only key
    /// for batches anchored before namespacing (only if the attester matches).
    fn find_batch(env: &Env, attester: &Address, root: &BytesN<32>) -> Option<AttestationBatch> {
        storage::get(env, &DataKey::AttesterBatch(attester.clone(), root.clone())).or_else(|| {
            storage::get::<_, AttestationBatch>(env, &DataKey::AttestationBatch(root.clone()))
                .filter(|batch| &batch.attester == attester)
        })
    }

    /// Load a revocation chunk for writing. If the chunk does not exist yet,
    /// migrate the legacy segments it covers: fold them in and delete them.
    /// The caller must store the returned chunk.
    fn take_leaf_chunk(
        env: &Env,
        attester: &Address,
        root: &BytesN<32>,
        chunk_index: u32,
    ) -> leaf_bitmap::Chunk {
        let key = DataKey::BatchRevocationChunk(attester.clone(), root.clone(), chunk_index);
        if let Some(chunk) = storage::get::<_, BytesN<32>>(env, &key) {
            return chunk.to_array();
        }
        let mut chunk = [0u8; 32];
        let mut migration = Migration::idle();
        // Neither call can fail: the migration starts idle and one step
        // covers every segment of the chunk.
        let _ = migration.begin(leaf_bitmap::SEGMENTS_PER_CHUNK);
        let _ = migration.step(leaf_bitmap::SEGMENTS_PER_CHUNK, |segment| {
            let legacy = DataKey::BatchLeafRevoked(
                attester.clone(),
                root.clone(),
                chunk_index * leaf_bitmap::SEGMENTS_PER_CHUNK + segment,
            );
            if let Some(bits) = storage::get::<_, u128>(env, &legacy) {
                leaf_bitmap::fold_legacy(&mut chunk, segment, bits);
                storage::remove(env, &legacy);
            }
        });
        chunk
    }

    /// Batch revocation is allowed for the anchoring attester or a Revoker.
    fn require_batch_revoker(env: &Env, caller: &Address, attester: &Address) -> Result<(), Error> {
        if caller == attester {
            caller.require_auth();
            Ok(())
        } else {
            Self::require_role(env, Role::Revoker, caller)
        }
    }

    /// Consume the patient's consent grant for this attester and record,
    /// returning the effective attestation expiry
    /// `min(patient_expiry, now + max_age)`, snapshotted with the maximum age
    /// in force at attest time.
    fn consume_consent(
        env: &Env,
        attester: &Address,
        patient: Address,
        record_hash: &BytesN<32>,
    ) -> Result<u64, Error> {
        let consent_key =
            DataKey::PatientConsent(record_hash.clone(), patient.clone(), attester.clone());
        let consent_expires_at: u64 =
            storage::get(env, &consent_key).ok_or(Error::PatientConsentRequired)?;
        if env.ledger().timestamp() >= consent_expires_at {
            return Err(Error::PatientConsentExpired);
        }
        let validity_key =
            DataKey::PatientConsentValidity(record_hash.clone(), patient, attester.clone());
        let attestation_expires_at: u64 =
            storage::get(env, &validity_key).ok_or(Error::PatientConsentRequired)?;
        let now = env.ledger().timestamp();
        if now >= attestation_expires_at {
            return Err(Error::InvalidAttestationExpiry);
        }
        storage::remove(env, &consent_key);
        storage::remove(env, &validity_key);
        Ok(attestation_expires_at.min(now.saturating_add(Self::max_attestation_age(env))))
    }

    /// Shared write path for `attest`, `attest_versioned`, `attest_version`
    /// and `batch_attest`. Callers have already checked the attester's
    /// authorization, the pause flag and allowlist membership.
    fn record_attestation(
        env: &Env,
        attester: Address,
        patient: Address,
        record_hash: BytesN<32>,
        commitment_version: u32,
        previous_record_hash: Option<BytesN<32>>,
        scope: Option<AttestationScope>,
    ) -> Result<Attestation, Error> {
        Self::record_attestation_with(
            env,
            attester,
            ConsentSource::Grant(patient),
            record_hash,
            commitment_version,
            previous_record_hash,
            scope,
        )
    }

    fn record_attestation_with(
        env: &Env,
        attester: Address,
        consent: ConsentSource,
        record_hash: BytesN<32>,
        commitment_version: u32,
        previous_record_hash: Option<BytesN<32>>,
        scope: Option<AttestationScope>,
    ) -> Result<Attestation, Error> {
        let new_previous_link = Self::check_version_link(env, &record_hash, previous_record_hash)?;
        Self::consume_rate_limit(env, &attester)?;
        Self::consume_probation_cap(env, &attester)?;
        let attestation_expires_at = match consent {
            ConsentSource::Grant(patient) => {
                Self::consume_consent(env, &attester, patient, &record_hash)?
            }
            ConsentSource::Token(expires_at) => expires_at,
        };
        Self::snapshot_quorum_if_absent(env, &record_hash);
        env.storage()
            .persistent()
            .remove(&DataKey::AttestationCoverage(
                record_hash.clone(),
                attester.clone(),
            ));

        let attestation = Attestation {
            attester: attester.clone(),
            timestamp: env.ledger().timestamp(),
            commitment_version,
        };

        let sequence: u64 =
            storage::get(env, &DataKey::AttestationSequence(record_hash.clone())).unwrap_or(0);
        let revoked_through = Self::revoked_through(env, &record_hash);

        // Refresh this attester's existing live slot, if it has one.
        let existing_sequence = if sequence == 0 {
            None
        } else {
            (Self::history_start(sequence)..=sequence).find(|seq| {
                *seq > revoked_through
                    && storage::get::<_, Attestation>(
                        env,
                        &DataKey::Attestation(record_hash.clone(), *seq),
                    )
                    .is_some_and(|existing| existing.attester == attester)
            })
        };

        let mut evicted_sequence = None;
        let stored_sequence = match existing_sequence {
            Some(existing_sequence) => {
                storage::remove(
                    env,
                    &DataKey::AttestationWithdrawn(record_hash.clone(), existing_sequence),
                );
                existing_sequence
            }
            None => {
                let new_sequence = sequence + 1;
                storage::set(
                    env,
                    &DataKey::AttestationSequence(record_hash.clone()),
                    &new_sequence,
                );
                if new_sequence > MAX_HISTORY {
                    let oldest_sequence = new_sequence - MAX_HISTORY;
                    env.storage()
                        .persistent()
                        .remove(&DataKey::Attestation(record_hash.clone(), oldest_sequence));
                    env.storage()
                        .persistent()
                        .remove(&DataKey::AttestationExpiry(
                            record_hash.clone(),
                            oldest_sequence,
                        ));
                    env.storage()
                        .persistent()
                        .remove(&DataKey::AttestationWithdrawn(
                            record_hash.clone(),
                            oldest_sequence,
                        ));
                    env.storage()
                        .persistent()
                        .remove(&DataKey::AttestationScope(
                            record_hash.clone(),
                            oldest_sequence,
                        ));
                    evicted_sequence = Some(oldest_sequence);
                }
                new_sequence
            }
        };

        storage::set(
            env,
            &DataKey::Attestation(record_hash.clone(), stored_sequence),
            &attestation,
        );
        storage::set(
            env,
            &DataKey::AttestationExpiry(record_hash.clone(), stored_sequence),
            &attestation_expires_at,
        );
        let scope_key = DataKey::AttestationScope(record_hash.clone(), stored_sequence);
        match scope {
            Some(scope) => {
                env.storage().persistent().set(&scope_key, &scope);
                env.storage().persistent().extend_ttl(
                    &scope_key,
                    INSTANCE_LIFETIME_THRESHOLD,
                    INSTANCE_BUMP_AMOUNT,
                );
            }
            None => env.storage().persistent().remove(&scope_key),
        }
        env.storage()
            .persistent()
            .remove(&DataKey::RecordRevoked(record_hash.clone()));

        // Maintain the fixed-size ring buffer for this record. A refresh of
        // an existing slot replaces that slot in place; a new slot appends
        // (or overwrites the oldest entry when full). Either way the write is
        // O(1) rather than rewriting the whole history vector.
        let mut ring = Self::load_history(env, &record_hash).unwrap_or_else(|| Self::empty_ring(env));
        if let Some(existing_sequence) = existing_sequence {
            let cap = MAX_HISTORY as u32;
            let mut replaced = false;
            // loop-bound: MAX_HISTORY -- <=10 ring entries, in-memory
            for i in 0..ring.len {
                let idx = (ring.head + i) % cap;
                if let Some(entry) = ring.entries.get(idx) {
                    if entry.attester == attestation.attester {
                        ring.entries.set(idx, attestation.clone());
                        replaced = true;
                        break;
                    }
                }
            }
            if !replaced {
                Self::ring_push(&mut ring, attestation.clone());
            }
            let _ = existing_sequence;
        } else {
            Self::ring_push(&mut ring, attestation.clone());
        }
        let history_key = DataKey::AttestationHistory(record_hash.clone());
        env.storage()
            .persistent()
            .set(&history_key, &HistoryLayout::V2(ring));
        env.storage().persistent().extend_ttl(
            &history_key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );

        // Keep the written entries alive independently of instance storage.
        storage::extend_ttl(
            env,
            &DataKey::Attestation(record_hash.clone(), stored_sequence),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        storage::extend_ttl(
            env,
            &DataKey::AttestationExpiry(record_hash.clone(), stored_sequence),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        storage::extend_ttl(
            env,
            &DataKey::AttestationSequence(record_hash.clone()),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        storage::extend_instance_ttl(env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        if let Some(previous_hash) = new_previous_link {
            storage::set(
                env,
                &DataKey::PreviousRecordHash(record_hash.clone()),
                &previous_hash,
            );
            storage::set(
                env,
                &DataKey::NextRecordHash(previous_hash.clone()),
                &record_hash,
            );
            storage::extend_ttl(
                env,
                &DataKey::PreviousRecordHash(record_hash.clone()),
                INSTANCE_LIFETIME_THRESHOLD,
                INSTANCE_BUMP_AMOUNT,
            );
            storage::extend_ttl(
                env,
                &DataKey::NextRecordHash(previous_hash.clone()),
                INSTANCE_LIFETIME_THRESHOLD,
                INSTANCE_BUMP_AMOUNT,
            );
            RecordVersionLinked {
                previous_record_hash: previous_hash,
                record_hash: record_hash.clone(),
                seq: storage::next_event_seq(env),
            }
            .publish(env);
        }

        AttestationRecorded {
            record_hash,
            attester: attester.clone(),
            timestamp: attestation.timestamp,
            expires_at: attestation_expires_at,
            commitment_version,
            sequence: stored_sequence,
            evicted_sequence,
            contract_kind: Symbol::new(env, "attestation_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(env),
        }
        .publish(env);

        // One-way receipt: let the registry count attestations per attester
        // for objective probation-exit criteria.
        Self::emit_attestation_receipt(env, &attester);

        Ok(attestation)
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

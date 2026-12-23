//! Storage keys and the public `#[contracttype]` types.

use soroban_sdk::{contracttype, Address, BytesN, Symbol, Vec};

/// Mirror of `facility-registry`'s `EffectiveAffiliation`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveAffiliation {
    pub affiliated: bool,
    pub attester_active: bool,
    pub facility_active: bool,
}

/// Mirror of `attester-registry`'s `ProbationState`.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbationState {
    Standard,
    Probation,
    Flagged,
}

/// Mirror of `attester-registry`'s `ProbationLimits`, decoded from
/// `get_probation_limits`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbationLimits {
    pub state: ProbationState,
    pub ends_at: u64,
    pub rate_cap: u32,
    pub rate_window_ledgers: u32,
    pub payout_eligible: bool,
}

/// Optional context an attestation was made under: the attestation class
/// checked against the attester's tier, and the facility the attester acted
/// for (validated against its affiliation at attestation time).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttestationScope {
    pub class: Option<Symbol>,
    pub facility_id: Option<u64>,
}

/// Versioned wrapper for the per-record history layout.
///
/// `V1` is the legacy `Vec<Attestation>` layout written by schema versions
/// before 4. `V2` is the fixed-size ring buffer introduced in schema 4.
/// `migrate` (and lazy conversion on first write) rewrites `V1` into `V2`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HistoryLayout {
    /// Legacy layout: attestations ordered oldest-to-newest.
    V1(Vec<Attestation>),
    /// Ring-buffer layout.
    V2(HistoryRing),
}

/// Fixed-size ring buffer of retained attestations for one record hash.
///
/// `entries` always has length `MAX_HISTORY`; only the first `len` slots are
/// meaningful. The logical oldest entry lives at `head`, and entries are
/// ordered oldest-to-newest by walking `(head + i) % MAX_HISTORY` for
/// `i in 0..len`. When full, a new write overwrites the slot at `head` and
/// advances `head`, so per-write cost is O(1) instead of O(MAX_HISTORY).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryRing {
    /// Backing storage; length is always `MAX_HISTORY`.
    pub entries: Vec<Attestation>,
    /// Index of the logical oldest entry.
    pub head: u32,
    /// Number of meaningful entries, `0..=MAX_HISTORY`.
    pub len: u32,
}

/// Internal source of patient consent for an attestation.
pub(crate) enum ConsentSource {
    /// Legacy on-chain grant written by `consent_attestation`.
    Grant(Address),
    /// Verified off-chain consent token carrying the attestation expiry.
    Token(u64),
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
pub(crate) enum DataKey {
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
    /// Revoked-leaf bitmap for one 128-leaf segment of an anchored batch.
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
    /// Number of disputes raised for a record hash (anti-spam bound).
    DisputeCount(BytesN<32>),
    /// A status-list segment commitment keyed by segment index.
    StatusListSegment(u32),
    /// The signed status-list root and its version.
    StatusListRoot,
    /// A dispute nonce already consumed by an ed25519 signer key.
    DisputeNonce(BytesN<32>, u64),
    /// Monotonic sequence stamped on emitted events.
    EventSeq,
    /// Versioned ring-buffer history for a record hash.
    AttestationHistory(BytesN<32>),
    /// Verified-field coverage an attester declared for a record hash.
    AttestationCoverage(BytesN<32>, Address),
    /// Class and facility an attestation slot was recorded under.
    AttestationScope(BytesN<32>, u64),
    /// The configured `facility-registry`.
    FacilityRegistry,
    /// A probationary attester's current `RateWindow` (temporary storage).
    ProbationWindow(Address),
    /// Version of the quorum policy set, bumped on every change.
    QuorumPolicyVersion,
    /// Quorum requirement captured when a record was first attested.
    RecordQuorumSnapshot(BytesN<32>),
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

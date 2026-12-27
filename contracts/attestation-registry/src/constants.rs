//! Limits, versions and time policy.

/// Maximum number of distinct attester slots retained per record hash.
/// Repeat submissions refresh an attester's existing slot; a new attester
/// beyond the limit evicts the oldest slot (FIFO).
pub(crate) const MAX_HISTORY: u64 = 10;

/// Maximum number of requests accepted by one `batch_attest` call.
pub const BATCH_LIMIT: u32 = 50;
/// Maximum number of leaves a single anchored Merkle batch may claim.
pub const MAX_BATCH_LEAVES: u32 = 1024;
/// Leaves tracked per batch leaf-revocation bitmap segment.
pub(crate) const LEAF_SEGMENT_BITS: u32 = 128;
/// Domain separator for off-chain patient consent tokens.
pub(crate) const CONSENT_TOKEN_DOMAIN: &[u8] = b"lafiya-consent-token-v1";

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

/// Maximum number of disputes that may be raised against one record hash.
pub const MAX_DISPUTES_PER_RECORD: u32 = 5;

/// Maximum number of status-list segments covered by one root.
pub const MAX_STATUS_LIST_SEGMENTS: u32 = 32;

/// Domain separator for patient dispute signatures (QR scheme).
pub const DISPUTE_DOMAIN: &str = "lafiya.attestation.dispute.v2";

/// Default maximum age (seconds) of an attestation reported as verified.
pub const DEFAULT_MAX_ATTESTATION_AGE: u64 = time::DEFAULT_MAX_ATTESTATION_AGE.seconds();

pub(crate) const ADMIN_PROPOSAL_TTL_SECONDS: u64 = time::ADMIN_PROPOSAL_TTL.seconds();

pub(crate) const CONSENT_VALIDITY_SECONDS: u64 = time::CONSENT_VALIDITY.seconds();
pub(crate) const CONSENT_TTL_THRESHOLD: u32 = time::CONSENT_TTL_THRESHOLD.ledgers();
pub(crate) const CONSENT_TTL_BUMP: u32 = time::CONSENT_TTL_BUMP.ledgers();

/// Storage schema version of this build.
pub const SCHEMA_VERSION: u32 = 4;
/// Schema version stamped on emitted audit events.
pub const EVENT_SCHEMA_VERSION: u32 = 2;

/// Interface kind reported by `get_interface`, used by clients as a weak
/// identity check when wiring contracts (not proof of authenticity).
pub const CONTRACT_KIND: &str = "lafiya_attestation_registry";

/// Version of the public contract interface (functions, errors, types).
/// Bump on any breaking ABI change; `scripts/conformance/check_snapshot.py`
/// refuses a breaking snapshot update without a bump.
pub const INTERFACE_VERSION: u32 = 3;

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

pub const FEATURES: [&str; 11] = [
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
];

/// Instance storage TTL policy:
/// - Threshold: 30 days
/// - Extend to: 90 days
/// Derived from the typed `time::INSTANCE_*` constants.
pub(crate) const INSTANCE_BUMP_AMOUNT: u32 = time::INSTANCE_BUMP_AMOUNT.ledgers();
pub(crate) const INSTANCE_LIFETIME_THRESHOLD: u32 = time::INSTANCE_LIFETIME_THRESHOLD.ledgers();

/// Upper bound on a rate-limit window (30 days of ledgers). Keeps the
/// temporary `RateWindow` entry's TTL well inside the network's maximum
/// entry TTL.
pub(crate) const MAX_RATE_WINDOW_LEDGERS: u32 = time::MAX_RATE_WINDOW.ledgers();

/// Current version of the `FieldCoverage` bitmap layout.
pub const COVERAGE_VERSION: u32 = 1;
/// Coverage bits (version 1): blood group, genotype, allergies, medications, conditions.
pub const COVERAGE_BITS_V1: u32 = 0b1_1111;

/// Maximum number of hashes returned by `get_record_lineage`.
pub const MAX_LINEAGE_DEPTH: u32 = 64;

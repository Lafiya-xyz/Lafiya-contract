//! Soroban contract maintaining the allowlist of attesters authorized to
//! call `attest` on the `attestation-registry` contract.
//!
//! # Scoped device session keys
//!
//! Attester identity keys are exposed on field devices, so a leaked key can
//! attest indefinitely until an admin removes the attester. To bound that
//! exposure, an allowlisted attester may delegate a short-lived *session key*
//! via [`AttesterRegistry::delegate_session_key`]. A session key is scoped to
//! a single operation (currently only `attest`) and carries an explicit
//! `expires_at` ledger timestamp.
//!
//! Session authorization is verified **in-contract**: the
//! `attestation-registry` calls [`AttesterRegistry::is_session_valid`] before
//! accepting an attestation signed by a session key. We deliberately do not
//! use a Soroban custom account for this, because a custom account would
//! authorize *any* invocation of the session key, not just `attest`, and
//! would not be able to enforce the attester's allowlist/suspension state at
//! call time. In-contract verification keeps the scope and expiry checks
//! atomic with the attestation and lets removal, suspension, and rotation of
//! the attester revoke every delegated session immediately.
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

use lafiya_contract_common::validate;
use soroban_sdk::token;
use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, Address, Bytes, BytesN, Env,
    Event, String, Symbol, Vec,
};

const SCHEMA_VERSION: u32 = 6;
const EVENT_SCHEMA_VERSION: u32 = 2;

/// How long a proposed admin transfer stays open before it expires.
const ADMIN_PROPOSAL_TTL: Seconds = Seconds::from_days(30);

/// Assumed worst-case ledger close time used when converting between
/// `Seconds` and `Ledgers`. Soroban's protocol target is 5s; we assume 2.5s
/// (a 50% faster close) so TTLs sized from this assumption still cover the
/// declared validity even if the network speeds up.
const ASSUMED_CLOSE_TIME: CloseTime = CloseTime::new(2_500);

/// Interface kind reported by `get_interface`, used by clients as a weak
/// identity check when wiring contracts (not proof of authenticity).
pub const CONTRACT_KIND: &str = "lafiya_attester_registry";

/// Version of the public contract interface (functions, errors, types).
/// Bump on any breaking ABI change; `scripts/conformance/check_snapshot.py`
/// refuses a breaking snapshot update without a bump.
pub const INTERFACE_VERSION: u32 = 1;

/// Version of the emitted event schemas (see `docs/events.md`).
pub const EVENT_VERSION: u32 = 1;

/// Optional features this build supports, reported by `get_interface`.
pub const FEATURES: [&str; 8] = [
    "pause",
    "metadata",
    "suspension",
    "batch",
    "max_attesters",
    "migrate",
    "session_keys",
    "identity_keys",
];

/// Interface and capability metadata returned by `get_interface`, so
/// clients can negotiate features with one call instead of probing.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceInfo {
    /// Contract kind, e.g. `lafiya_attester_registry`.
    pub contract_kind: Symbol,
    /// Public interface version; bumped on any breaking ABI change.
    pub interface_version: u32,
    /// Optional features enabled in this build.
    pub features: Vec<Symbol>,
    /// Storage schema version (see `get_schema_version`).
    pub schema_version: u32,
    /// Event schema version.
    pub event_version: u32,
}

/// Storage keys for the attester registry.
///
/// UPGRADE SAFETY: `#[contracttype]` enums serialize variants by their
/// position index, so variant order and existing variants must never change
/// — append new variants at the end only. Reordering breaks decoding of
/// data written by earlier versions.
#[contracttype]
#[derive(Clone)]
enum DataKey {
    /// The address authorized to add/remove attesters and to upgrade the
    /// contract.
    Admin,
    /// Pending admin address for two-step admin transfer.
    PendingAdmin,
    /// Presence of this key (mapped to `AttesterInfo`) means the address is an
    /// allowlisted attester.
    Attester(Address),
    /// Presence of this key means the attester is currently suspended.
    ///
    /// Kept in the enum for storage compatibility. Suspension state is now
    /// stored in `AttesterInfo`.
    Suspended(Address),
    /// The storage schema version of the contract.
    SchemaVersion,
    /// Whether state-changing operations are currently paused.
    Paused,
    /// Soft cap on the number of allowlisted attesters.
    MaxAttesters,
    /// Current count of allowlisted attesters.
    AttesterCount,
    /// Ledger timestamp at which the pending admin proposal expires.
    PendingAdminExpiresAt,
    /// The latest successor address for a rotated attester.
    AttesterRotation(Address),
    /// A point-in-time attester status transition.
    AttesterStatusChange(Address, u32),
    /// Number of recorded status transitions for an attester.
    AttesterStatusChangeCount(Address),
    /// Explicit capabilities granted by the owner.
    Role(Role, Address),
    /// Optional validity bounds for an attester; kept separate so existing
    /// two-field attester records remain readable across upgrades.
    AttesterValidity(Address),
    /// Region and quota assigned to a delegated registrar.
    RegionalRegistrar(Address),
    /// Persistent count of enrolled attesters attributed to a registrar.
    RegionalRegistrarCount(Address),
    /// Registrar responsible for an attester's regional enrollment.
    RegionalAttester(Address),
    /// A delegated, scoped, expiring session key.
    SessionKey(BytesN<32>),
    /// Session key pks delegated by an attester.
    AttesterSessions(Address),
    /// Bond token contract address, if bonds are enabled.
    BondToken,
    /// Total currently-bonded amount held by the contract.
    BondTotal,
    /// Slashed amount not yet swept to its destination.
    BondSlashedUnswept,
    /// Active versioned probation policy.
    ProbationPolicy,
    /// Per-attester probation counters.
    ProbationCounters(Address),
    /// The stable identity key for an attester, derived from its canonical
    /// licence hash. Follows rotations so rotated keys keep the same identity.
    AttesterIdentity(Address),
    /// The canonical (earliest) address that owns an identity key, used to
    /// resolve the identity across rotations.
    IdentityCanonical(BytesN<32>),
    /// The address that rotated into this attester, if any.
    RotatedFrom(Address),
    /// Current session generation of an attester; older sessions are invalid.
    SessionGeneration(Address),
    /// Ledger timestamp at which an attester key was rotated away.
    AttesterRotatedAt(Address),
    /// Ledger timestamp from which a pre-announced removal is effective.
    ScheduledRemoval(Address),
    /// Rolling commitment over attester-set events, with its mutation count.
    AttesterSetCommitment,
    /// Sum of all `RegionalRegistrarCount` values, kept so the quota
    /// invariant can be checked in O(1).
    RegionalAttesterTotal,
}

/// Operational capabilities managed by the owner.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Registrar,
    Guardian,
}

/// Emitted when an attester rotates its key while retaining its enrollment.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRotated {
    #[topic]
    pub previous_attester: Address,
    #[topic]
    pub new_attester: Address,
    /// Ledger timestamp at which the rotation took effect. Pre-rotation
    /// attestations by `previous_attester` remain verifiable for timestamps
    /// strictly before this value.
    pub rotated_at: u64,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a registrar consumes enrollment quota, so the watchdog can
/// alert as a registrar approaches its cap.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RegistrarQuotaConsumed {
    #[topic]
    pub registrar: Address,
    /// Currently active enrollments attributed to the registrar.
    pub active_count: u32,
    /// Cumulative enrollments attributed to the registrar.
    pub lifetime_enrollments: u32,
    /// Enrollments in the current rolling window.
    pub window_enrollments: u32,
    /// Configured concurrent quota.
    pub quota: u32,
    /// Whether the registrar has crossed the 80% alert threshold.
    pub threshold_crossed: bool,
}

/// Metadata associated with an allowlisted attester.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttesterInfo {
    /// Hash of the attester's off-chain license/credential document, if any.
    pub license_hash: Option<BytesN<32>>,
    /// The geographic region the attester is authorized to attest for, if any.
    /// ISO 3166-2 code, for example `NG-LA`.
    pub region: Option<String>,
    /// Ledger timestamp when the authorization becomes valid, inclusive.
    pub valid_from: Option<u64>,
    /// Ledger timestamp when the authorization expires, exclusive.
    pub valid_until: Option<u64>,
    /// Whether this attester is currently suspended.
    pub suspended: bool,
    /// Whether this address has been removed from the allowlist.
    pub removed: bool,
    /// Why the current suspension was imposed, if any.
    pub suspension_reason: Option<Symbol>,
    /// Ledger timestamp at which the current suspension began.
    pub suspended_since: Option<u64>,
    /// Earliest timestamp whose attestations must no longer be trusted.
    pub trust_revoked_after: Option<u64>,
}

/// A status transition retained for point-in-time allowlist queries.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttesterStatusChange {
    pub timestamp: u64,
    pub active: bool,
}

/// Region and concurrent enrollment quota granted to a delegated registrar.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionalRegistrarInfo {
    pub region: String,
    pub quota: u32,
}

/// Enrollment caps for a delegated registrar.
///
/// - `active` is the concurrent (live) count of currently enrolled attesters.
/// - `lifetime` is the cumulative number of enrollments ever attributed to the
///   registrar; it never decreases, so churn cannot reset it.
/// - `window` is the number of enrollments in the current rolling window
///   (see `REGIONAL_WINDOW_SECONDS`); it resets when the window elapses.
///
/// A registrar may enroll only while all three are under their caps, so
/// enroll/remove/re-enroll churn cannot exceed the windowed or lifetime caps.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionalRegistrarCaps {
    pub active_cap: u32,
    pub lifetime_cap: u32,
    pub window_cap: u32,
}

/// A short-lived device session key delegated by an allowlisted attester.
///
/// Session keys are verified in-contract by the `attestation-registry` via
/// `is_session_valid`; they are not Soroban custom accounts.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionKey {
    /// The session public key (32-byte ed25519 public key).
    pub session_pk: BytesN<32>,
    /// The attester that delegated this session key.
    pub attester: Address,
    /// Ledger timestamp at which the session key expires (exclusive).
    pub expires_at: u64,
    /// The single operation this session key is allowed to perform.
    pub scope: Symbol,
    /// The attester's session generation at issuance. A session is only valid
    /// while this matches the attester's current generation.
    pub generation: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
struct StoredAttesterInfo {
    license_hash: Option<BytesN<32>>,
    region: Option<String>,
    suspended: bool,
    removed: bool,
    suspension_reason: Option<Symbol>,
    suspended_since: Option<u64>,
    trust_revoked_after: Option<u64>,
}

/// Computed authorization state for an allowlisted attester.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttesterStatusKind {
    Active,
    Suspended,
    NotYetValid,
    Expired,
}

/// Effective capabilities held by an account, as returned by
/// `get_capabilities`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapabilitySnapshot {
    /// Whether the account is the current admin.
    pub is_admin: bool,
    /// Whether the account holds the global `Registrar` role.
    pub registrar: bool,
    /// Whether the account holds the `Guardian` role.
    pub guardian: bool,
    /// The account's regional registrar assignment, if any.
    pub regional_registrar: Option<RegionalRegistrarInfo>,
}

/// An allowlisted attester's metadata, suspension state, and computed validity
/// state, as returned by `get_attester_status`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttesterStatus {
    /// The attester's stored metadata.
    pub info: AttesterInfo,
    /// Whether the attester is currently suspended.
    pub suspended: bool,
    /// Why the attester is suspended, if it is suspended.
    pub suspension_reason: Option<Symbol>,
    /// Ledger timestamp at which the suspension began.
    pub suspended_since: Option<u64>,
    /// Earliest timestamp whose attestations are no longer trusted.
    pub trust_revoked_after: Option<u64>,
    /// Computed status using the current ledger timestamp.
    pub status: AttesterStatusKind,
}

/// Instance storage TTL policy:
/// - Threshold: 30 days
/// - Extend to: 90 days
///
/// Both are derived from `Seconds` via the declared close-time assumption so
/// they stay correct across protocol upgrades that change ledger close time.
const INSTANCE_LIFETIME_THRESHOLD: Ledgers =
    Ledgers::covering(Seconds::from_days(30), ASSUMED_CLOSE_TIME);
const INSTANCE_BUMP_AMOUNT: Ledgers =
    Ledgers::covering(Seconds::from_days(90), ASSUMED_CLOSE_TIME);

/// Maximum instance TTL extension a single `touch()` call may request. Caps
/// griefing: a caller pays for the extension, but cannot pin the instance
/// arbitrarily far into the future in one call.
const TOUCH_MAX_EXTENSION: Ledgers = Ledgers::from_ledgers(INSTANCE_BUMP_AMOUNT.value());

/// Default soft cap on the number of allowlisted attesters, used until an
/// admin raises it via `set_max_attesters`. Sized generously above any
/// realistic CHW allowlist so it never trips in normal operation; it exists
/// so a compromised or buggy admin key can't grow persistent-storage rent
/// unboundedly.
const DEFAULT_MAX_ATTESTERS: u32 = 50_000;

/// Maximum number of addresses that may be processed in a single
/// `add_attesters` / `remove_attesters` call.
///
/// Rationale: each address in the batch is one persistent-storage write entry.
/// Soroban's per-transaction write-entry limit is 50, so a ceiling of 40 gives
/// headroom for the instance-storage writes (AttesterCount, Paused, etc.) that
/// happen in the same transaction. Batches larger than this are rejected with
/// `Error::BatchTooLarge` — an early, deterministic error rather than a silent
/// resource-limit abort at the network layer.
pub const BATCH_LIMIT: u32 = 40;
const REGIONAL_BATCH_LIMIT: u32 = 20;
const REGIONAL_REMOVE_BATCH_LIMIT: u32 = 8;

/// Length of the rolling enrollment window used for windowed registrar caps.
const REGIONAL_WINDOW_SECONDS: u64 = 30 * 24 * 60 * 60;

/// Fraction (in percent) of a registrar's quota at which the watchdog should
/// alert. `RegistrarQuotaConsumed` sets `threshold_crossed` at or above this.
const REGIONAL_QUOTA_ALERT_PERCENT: u32 = 80;

/// Cool-down after a licence hash is released before it may be re-enrolled.
const LICENSE_COOLDOWN_SECONDS: u64 = 24 * 60 * 60;

/// Errors returned by the attester registry's public entry points.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// `initialize` has not been called yet; call
    /// `initialize(admin: Address)` before using the contract.
    /// @severity operator
    NotInitialized = 1,
    /// `initialize` was called more than once.
    /// @severity operator
    AlreadyInitialized = 2,
    /// `accept_admin` was called with no pending admin transfer. Admin transfer is a
    /// two-step flow: the current admin must first call `propose_admin` to nominate a
    /// successor, then the nominated address must call `accept_admin` to complete the
    /// transfer. This error is returned when `accept_admin` is called before a
    /// corresponding `propose_admin` call has set a pending admin.
    NoPendingTransfer = 3,
    /// The requested operation is blocked while the contract is paused.
    ContractPaused = 4,
    /// The allowlist is at its configured maximum size. Raise the cap via `set_max_attesters`, or free a slot via `remove_attester`.
    AllowlistFull = 5,
    /// `migrate()` was called while the stored schema version is already
    /// `>= SCHEMA_VERSION`. Only call `migrate()` after `upgrade()` to a
    /// build that bumps `SCHEMA_VERSION`; this error is a safe no-op signal
    /// that there is nothing pending, not a failure to react to.
    /// @severity operator
    MigrationNotRequired = 6,
    /// The referenced attester is not currently allowlisted (never added,
    /// or since removed).
    AttesterNotFound = 7,
    /// The supplied batch exceeds `BATCH_LIMIT` addresses.
    BatchTooLarge = 8,
    /// The proposed admin address is not a valid successor.
    InvalidAdminProposal = 9,
    /// The pending admin proposal has expired.
    ProposalExpired = 10,
    /// The supplied address has not been granted the required role.
    RoleNotGranted = 11,
    /// The attester validity window is empty or reversed.
    InvalidValidityWindow = 12,
    /// The requested attester region is outside the registrar's assigned region.
    RegionMismatch = 13,
    /// The registrar's concurrent enrollment quota has been reached.
    RegionalQuotaExceeded = 14,
    /// The registrar's region cannot change while its attesters remain enrolled.
    RegionalAttestersRemain = 15,
    /// The region is not a valid ISO 3166-2 style code such as `NG-LA`.
    InvalidRegion = 16,
    /// The referenced session key has not been delegated (or was revoked).
    SessionNotFound = 17,
    /// The session key has expired.
    SessionExpired = 18,
    /// The session key is not authorized for the requested operation.
    SessionScopeMismatch = 19,
    /// The requested session scope is not supported.
    InvalidSessionScope = 20,
    /// The session key expiry is not in the future.
    InvalidSessionExpiry = 21,
    /// A String/Bytes input exceeds its documented bound.
    InputTooLong = 22,
    /// A String input contains characters outside its allowed set.
    InvalidCharset = 23,
    /// The attester does not yet satisfy the probation promotion criteria.
    ProbationCriteriaNotMet = 24,
    /// The attester is not currently on probation.
    NotOnProbation = 25,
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

/// Emitted once, when the contract is initialized.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Initialized {
    #[topic]
    pub admin: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester is added to the allowlist.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterAdded {
    #[topic]
    pub attester: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an already-allowlisted attester's metadata is updated via
/// `update_attester_info`. Distinguishable from `AttesterAdded`, which is
/// only emitted on initial enrollment.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterInfoUpdated {
    #[topic]
    pub attester: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester is removed from the allowlist.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRemoved {
    #[topic]
    pub attester: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a future removal is pre-announced for an attester.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRemovalScheduled {
    #[topic]
    pub attester: Address,
    pub effective_at: u64,
}

/// Emitted when a pre-announced removal is cancelled.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRemovalCancelled {
    #[topic]
    pub attester: Address,
}

/// Emitted when an attester revokes its own key.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRevoked {
    #[topic]
    pub attester: Address,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester delegates a scoped, expiring session key.
#[contractevent]
#[derive(Clone, Debug)]
pub struct SessionKeyDelegated {
    #[topic]
    pub attester: Address,
    #[topic]
    pub session_pk: BytesN<32>,
    pub expires_at: u64,
    pub scope: Symbol,
    pub contract_kind: Symbol,
    pub schema_version: u32,
}

/// Emitted when a session key is revoked (explicitly or automatically).
#[contractevent]
#[derive(Clone, Debug)]
pub struct SessionKeyRevoked {
    #[topic]
    pub attester: Address,
    #[topic]
    pub session_pk: BytesN<32>,
    pub contract_kind: Symbol,
    pub schema_version: u32,
}

/// Emitted when every session key of an attester is invalidated at once by
/// bumping the attester's session generation.
#[contractevent]
#[derive(Clone, Debug)]
pub struct SessionsRevoked {
    #[topic]
    pub attester: Address,
    /// The new session generation; all earlier sessions are now invalid.
    pub generation: u32,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester is suspended.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterSuspended {
    #[topic]
    pub attester: Address,
    pub reason: Symbol,
    pub since: u64,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a suspended attester is reinstated.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterReinstated {
    #[topic]
    pub attester: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester is promoted out of probation.
#[contractevent]
#[derive(Clone, Debug)]
pub struct ProbationCompleted {
    #[topic]
    pub attester: Address,
    pub policy_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Versioned, objective criteria for exiting probation.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbationPolicy {
    /// Policy version; bump on any criteria change.
    pub version: u32,
    /// Minimum attestations recorded while on probation.
    pub min_attestations: u32,
    /// Minimum tenure in seconds since enrollment.
    pub min_tenure_seconds: u64,
    /// Maximum upheld disputes permitted.
    pub max_disputes_upheld: u32,
    /// Maximum revocations permitted.
    pub max_revocations: u32,
}

impl ProbationPolicy {
    /// The default version-1 policy.
    pub fn default_policy(_env: &Env) -> Self {
        Self {
            version: 1,
            min_attestations: 10,
            min_tenure_seconds: 7 * 24 * 60 * 60,
            max_disputes_upheld: 0,
            max_revocations: 0,
        }
    }

    /// Whether `counters` satisfy every criterion at the current ledger time.
    pub fn is_satisfied(&self, env: &Env, counters: &ProbationCounters) -> bool {
        let tenure = env
            .ledger()
            .timestamp()
            .saturating_sub(counters.enrolled_at);
        counters.attestations >= self.min_attestations
            && tenure >= self.min_tenure_seconds
            && counters.disputes_upheld <= self.max_disputes_upheld
            && counters.revocations <= self.max_revocations
    }
}

/// Per-attester counters evaluated by `try_promote`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbationCounters {
    pub attestations: u32,
    pub disputes_upheld: u32,
    pub revocations: u32,
    pub enrolled_at: u64,
}

/// Result of `bond_reconcile`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BondReconcileReport {
    pub ok: bool,
    pub bonded: i128,
    pub slashed_unswept: i128,
    pub token_balance: i128,
}

/// Emitted when the contract is upgraded to new wasm.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Upgraded {
    #[topic]
    pub new_wasm_hash: BytesN<32>,
    pub contract_kind: Symbol,
    pub schema_version: u32,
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
soroban_sdk::contractmeta!(key = "interface_version", val = "1");

/// The attester registry contract.
#[contract]
pub struct AttesterRegistry;

#[contractimpl]
impl AttesterRegistry {
    /// Set the admin address authorized to manage the allowlist. Can only
    /// be called once; the caller must authorize as the given `admin`.
    pub fn __constructor(env: Env, admin: Address) {
        admin.require_auth();
        storage::set(&env, &DataKey::Admin, &admin);
        storage::set(&env, &DataKey::SchemaVersion, &SCHEMA_VERSION);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Initialized {
            admin,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
    }

    /// Rotate an allowlisted attester key without losing metadata or enrollment history.
    /// Both the old and new addresses must authorize the operation.
    pub fn rotate_attester(
        env: Env,
        previous_attester: Address,
        new_attester: Address,
    ) -> Result<(), Error> {
        previous_attester.require_auth();
        new_attester.require_auth();
        Self::require_not_paused(&env)?;
        if previous_attester == new_attester
            || !storage::has(&env, &DataKey::Attester(previous_attester.clone()))
            || storage::has(&env, &DataKey::Attester(new_attester.clone()))
        {
            return Err(Error::AttesterNotFound);
        }

        let info: StoredAttesterInfo =
            Self::enrolled(&env, &previous_attester).ok_or(Error::AttesterNotFound)?;
        let suspended = info.suspended;
        let (valid_from, valid_until) = Self::validity(&env, &previous_attester);
        let rotated_at = env.ledger().timestamp();

        // Migrate the licence index: the new key inherits the licence hash so
        // the old key cannot be re-enrolled under the same licence.
        if let Some(license_hash) = info.license_hash.clone() {
            Self::bind_license(&env, &license_hash, &new_attester)?;
            Self::release_license(&env, &license_hash, &previous_attester);
        }

        // Migrate the scheduled removal (if any) to the new key so a
        // pre-announced removal is never stranded on a rotated-away key.
        let scheduled: Option<u64> =
            storage::get(&env, &DataKey::ScheduledRemoval(previous_attester.clone()));

        Self::transfer_regional_attester(&env, &previous_attester, &new_attester);
        storage::remove(
            &env,
            &DataKey::ScheduledRemoval(previous_attester.clone()),
        );
        storage::remove(&env, &DataKey::Attester(previous_attester.clone()));
        Self::set_validity(&env, &previous_attester, None, None);
        storage::set(&env, &DataKey::Attester(new_attester.clone()), &info);
        Self::set_validity(&env, &new_attester, valid_from, valid_until);
        if let Some(at) = scheduled {
            storage::set(&env, &DataKey::ScheduledRemoval(new_attester.clone()), &at);
        }

        storage::set(
            &env,
            &DataKey::AttesterRotation(previous_attester.clone()),
            &new_attester,
        );
        storage::set(
            &env,
            &DataKey::RotatedFrom(new_attester.clone()),
            &previous_attester,
        );
        // Carry the identity forward so the rotated key keeps the same
        // identity as its predecessor.
        let identity = Self::identity_key(&env, &previous_attester);
        storage::set(
            &env,
            &DataKey::AttesterIdentity(new_attester.clone()),
            &identity,
        );
        storage::set(
            &env,
            &DataKey::AttesterRotatedAt(previous_attester.clone()),
            &rotated_at,
        );
        Self::bump_session_generation(&env, &previous_attester);
        Self::clear_attester_sessions(&env, &previous_attester);
        Self::record_status_change(&env, &previous_attester, false);
        Self::record_status_change(&env, &new_attester, !suspended);
        Self::emit_state_changed(&env, &previous_attester);
        Self::emit_state_changed(&env, &new_attester);
        let event = AttesterRotated {
            previous_attester,
            new_attester,
            rotated_at,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Revoke the caller's own attester key immediately. This remains available
    /// while paused so a compromised key can be stopped without admin action.
    pub fn revoke_attester(env: Env, attester: Address) -> Result<(), Error> {
        attester.require_auth();
        if Self::finalize_removal(&env, &attester) {
            let count = Self::attester_count(&env);
            storage::set(&env, &DataKey::AttesterCount, &count.saturating_sub(1));
        }
        Self::emit_state_changed(&env, &attester);
        let event = AttesterRevoked {
            attester,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Pre-announce that `attester` stops being active at `effective_at`
    /// (strictly in the future). Until then the attester stays active; from
    /// `effective_at` onward `is_attester` is false, so approvals pending in
    /// the pool fail at that boundary. Replaces any earlier schedule that has
    /// not taken effect yet.
    ///
    /// The removal is evaluated lazily from the ledger timestamp and takes
    /// effect at `effective_at` whether or not the contract is paused (see
    /// `docs/PAUSE-POLICY.md`). Once due it is final: it cannot be cancelled
    /// or postponed, and every other mutation of the attester fails with
    /// `AttesterNotFound`. The enrollment slot and regional quota are freed
    /// when `remove_attester` or `revoke_attester` finalizes it.
    pub fn schedule_removal(
        env: Env,
        registrar: Address,
        attester: Address,
        effective_at: u64,
    ) -> Result<(), Error> {
        Self::require_role(&env, Role::Registrar, &registrar)?;
        Self::require_not_paused(&env)?;
        if Self::enrolled(&env, &attester).is_none() {
            return Err(Error::AttesterNotFound);
        }
        if effective_at <= env.ledger().timestamp() {
            return Err(Error::InvalidValidityWindow);
        }
        env.storage()
            .persistent()
            .set(&DataKey::ScheduledRemoval(attester.clone()), &effective_at);
        let event = AttesterRemovalScheduled {
            attester,
            effective_at,
        };
        Self::publish_set_event(&env, &event);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Cancel a pending scheduled removal. A no-op if none is pending or it
    /// has already taken effect.
    pub fn cancel_scheduled_removal(
        env: Env,
        registrar: Address,
        attester: Address,
    ) -> Result<(), Error> {
        Self::require_role(&env, Role::Registrar, &registrar)?;
        Self::require_not_paused(&env)?;
        let key = DataKey::ScheduledRemoval(attester.clone());
        let pending = env
            .storage()
            .persistent()
            .get::<_, u64>(&key)
            .is_some_and(|at| at > env.ledger().timestamp());
        if pending {
            env.storage().persistent().remove(&key);
            let event = AttesterRemovalCancelled { attester };
            Self::publish_set_event(&env, &event);
        }
        Ok(())
    }

    /// The pending scheduled removal time for `attester`, if any.
    pub fn get_scheduled_removal(env: Env, attester: Address) -> Option<u64> {
        env.storage()
            .persistent()
            .get(&DataKey::ScheduledRemoval(attester))
    }

    /// Return the latest address to which `attester` was rotated, if any.
    pub fn get_attester_rotation(env: Env, attester: Address) -> Option<Address> {
        storage::get(&env, &DataKey::AttesterRotation(attester))
    }

    /// Return the stable identity key for `attester`.
    ///
    /// The identity key is derived from the attester's canonical licence hash
    /// (the earliest non-empty licence hash recorded for the identity), so
    /// several addresses that share a licence — re-enrollment, licence reuse,
    /// or a colluding registrar — map to the same identity key. Rotations
    /// carry the identity forward: a rotated address resolves to the same key
    /// as its predecessor.
    ///
    /// When no licence hash is available, a deterministic fallback derived
    /// from the address is returned so callers always get a 32-byte key.
    /// Callable by anyone, including other contracts.
    pub fn get_identity_key(env: Env, attester: Address) -> BytesN<32> {
        Self::identity_key(&env, &attester)
    }

    /// Return the current admin address.
    pub fn get_admin(env: Env) -> Result<Address, Error> {
        Self::admin(&env)
    }

    /// Grant a registrar or guardian capability. Only the owner may change roles.
    pub fn grant_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        storage::set(&env, &DataKey::Role(role, account.clone()), &true);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Revoke a registrar or guardian capability. Only the owner may change roles.
    pub fn revoke_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        storage::remove(&env, &DataKey::Role(role, account.clone()));
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Return whether `account` holds `role`.
    pub fn has_role(env: Env, role: Role, account: Address) -> bool {
        storage::has(&env, &DataKey::Role(role, account))
    }

    /// Return the effective capability snapshot for `account`: whether it is
    /// the admin, which roles it holds, and its regional registrar assignment
    /// (if any). Read-only; used by clients and the cross-contract property
    /// harness to compute the effective-capability graph.
    pub fn get_capabilities(env: Env, account: Address) -> CapabilitySnapshot {
        let admin = Self::admin(&env).ok();
        let is_admin = admin.as_ref() == Some(&account);
        CapabilitySnapshot {
            is_admin,
            registrar: storage::has(&env, &DataKey::Role(Role::Registrar, account.clone())),
            guardian: storage::has(&env, &DataKey::Role(Role::Guardian, account.clone())),
            regional_registrar: storage::get(&env, &DataKey::RegionalRegistrar(account)),
        }
    }

    /// Assign a delegated registrar to one region with a concurrent enrollment quota.
    /// Only the owner may create or update this assignment.
    pub fn set_regional_registrar(
        env: Env,
        registrar: Address,
        region: String,
        quota: u32,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        Self::validate_region(&Some(region.clone()))?;
        Self::validate_ascii(&region, validate::MAX_REGION_LEN)?;
        let key = DataKey::RegionalRegistrar(registrar.clone());
        if let Some(current) = storage::get::<_, RegionalRegistrarInfo>(&env, &key) {
            let count = Self::regional_registrar_count(&env, &registrar);
            if current.region != region && count > 0 {
                return Err(Error::RegionalAttestersRemain);
            }
        }
        storage::set(&env, &key, &RegionalRegistrarInfo { region, quota });
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Revoke a delegated registrar assignment. Existing enrollments remain
    /// attributed to the address and continue to count if it is later re-granted.
    pub fn revoke_regional_registrar(env: Env, registrar: Address) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        storage::remove(&env, &DataKey::RegionalRegistrar(registrar));
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Return a registrar's current regional assignment, if any.
    pub fn get_regional_registrar(env: Env, registrar: Address) -> Option<RegionalRegistrarInfo> {
        storage::get(&env, &DataKey::RegionalRegistrar(registrar))
    }

    /// Return the number of enrolled attesters attributed to `registrar`.
    ///
    /// The concurrent quota counts live enrollments, not lifetime ones: every
    /// removal path frees a slot, and a rotation moves the slot to the new key
    /// without consuming quota. A suspended attester, or one whose scheduled
    /// removal is due but not finalized, still occupies its slot.
    pub fn get_regional_registrar_count(env: Env, registrar: Address) -> u32 {
        Self::regional_registrar_count(&env, &registrar)
    }

    /// Propose a new admin address. The caller must authorize as the current admin.
    /// Calling this a second time before `accept_admin` overwrites any pending proposal — the most recent call wins.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        let current_admin = Self::admin(&env)?;
        current_admin.require_auth();
        if new_admin == current_admin || new_admin == env.current_contract_address() {
            return Err(Error::InvalidAdminProposal);
        }
        let expires_at = env
            .ledger()
            .timestamp()
            .saturating_add(ADMIN_PROPOSAL_TTL.value());
        storage::set(&env, &DataKey::PendingAdmin, &new_admin);
        storage::set(&env, &DataKey::PendingAdminExpiresAt, &expires_at);
        AdminTransferProposed {
            current_admin,
            proposed_admin: new_admin,
            expires_at,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Accept the proposed admin transfer. The caller must authorize as the pending admin.
    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let previous_admin = Self::admin(&env)?;
        let pending_admin: Address =
            storage::get(&env, &DataKey::PendingAdmin).ok_or(Error::NoPendingTransfer)?;
        let expires_at: u64 = storage::get(&env, &DataKey::PendingAdminExpiresAt).unwrap_or(0);
        if env.ledger().timestamp() > expires_at {
            storage::remove(&env, &DataKey::PendingAdmin);
            storage::remove(&env, &DataKey::PendingAdminExpiresAt);
            return Err(Error::ProposalExpired);
        }

        pending_admin.require_auth();

        storage::set(&env, &DataKey::Admin, &pending_admin);
        storage::remove(&env, &DataKey::PendingAdmin);
        storage::remove(&env, &DataKey::PendingAdminExpiresAt);

        AdminTransferred {
            previous_admin,
            new_admin: pending_admin,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);

        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        Ok(())
    }

    /// Cancel the pending admin transfer. Requires the current admin's authorization.
    pub fn cancel_admin_proposal(env: Env) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();
        let proposed_admin: Address =
            storage::get(&env, &DataKey::PendingAdmin).ok_or(Error::NoPendingTransfer)?;
        storage::remove(&env, &DataKey::PendingAdmin);
        storage::remove(&env, &DataKey::PendingAdminExpiresAt);
        AdminTransferCancelled {
            admin,
            proposed_admin,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        Ok(())
    }

    /// Pause the contract, blocking `add_attester`, `add_attester_with_info`,
    /// `update_attester_info`, `remove_attester`, `suspend_attester`,
    /// `reinstate_attester`, and `set_max_attesters` until `unpause` is called.
    /// Requires a Guardian.
    pub fn pause(env: Env, guardian: Address) -> Result<(), Error> {
        Self::require_role(&env, Role::Guardian, &guardian)?;
        storage::set(&env, &DataKey::Paused, &true);
        Paused {
            by: guardian,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Resume normal operation after a `pause`. Requires the owner's authorization.
    pub fn unpause(env: Env) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();
        storage::set(&env, &DataKey::Paused, &false);
        Unpaused {
            by: admin,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Whether the contract is currently paused.
    pub fn is_paused(env: Env) -> bool {
        storage::get(&env, &DataKey::Paused).unwrap_or(false)
    }

    /// Permissionless instance/code TTL keep-alive.
    ///
    /// Extends the current contract instance and code TTLs so a low-traffic
    /// deployment cannot be archived out from under its users. Works while
    /// paused (it is not a state-changing operation on contract data) and
    /// requires no authorization: the caller pays the rent. The extension is
    /// capped at [`TOUCH_MAX_EXTENSION`] so it cannot be used to grief.
    pub fn touch(env: Env) {
        let threshold = INSTANCE_LIFETIME_THRESHOLD.value();
        let extend_to = TOUCH_MAX_EXTENSION.value();
        env.storage().instance().extend_ttl(threshold, extend_to);
        #[allow(deprecated)]
        env.deployer()
            .extend_current_contract_instance_and_code_ttl(threshold, extend_to);
    }

    /// Add `attester` to the allowlist. Requires a global or regional registrar.
    /// Fails with `Error::AllowlistFull` if the allowlist is at capacity and
    /// `attester` is not already present (see `set_max_attesters`). A stale
    /// suspension on an address being enrolled is cleared.
    pub fn add_attester(env: Env, registrar: Address, attester: Address) -> Result<(), Error> {
        let regional_scope = Self::registrar_scope(&env, &registrar)?;
        Self::require_not_paused(&env)?;
        let region = regional_scope
            .as_ref()
            .map(|assignment| Some(assignment.region.clone()))
            .unwrap_or(None);
        let already_present =
            storage::get::<_, AttesterInfo>(&env, &DataKey::Attester(attester.clone()))
                .map(|info| !info.removed)
                .unwrap_or(false);
        if !already_present {
            Self::ensure_regional_quota(&env, &registrar, regional_scope.as_ref())?;
        }
        if !already_present {
            let count = Self::attester_count(&env);
            let max = Self::max_attesters(&env);
            if count >= max {
                return Err(Error::AllowlistFull);
            }
            storage::set(&env, &DataKey::AttesterCount, &(count + 1));
        }
        if already_present {
            let existing: StoredAttesterInfo =
                storage::get(&env, &DataKey::Attester(attester.clone()))
                    .ok_or(Error::AttesterNotFound)?;
            if regional_scope.is_some() {
                Self::ensure_regional_existing(
                    &env,
                    &registrar,
                    regional_scope.as_ref(),
                    &attester,
                    &existing,
                )?;
            }
            return Ok(());
        }
        let info = StoredAttesterInfo {
            license_hash: None,
            region,
            suspended: false,
            removed: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
        };
        storage::set(&env, &DataKey::Attester(attester.clone()), &info);
        Self::record_status_change(&env, &attester, true);
        probation::begin(&env, &attester);
        if !already_present && regional_scope.is_some() {
            Self::record_regional_attester(&env, &registrar, &attester);
        }
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Self::emit_state_changed(&env, &attester);
        let event = AttesterAdded {
            attester,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        Ok(())
    }

    /// Add `attester` with optional metadata to the allowlist. Requires a global
    /// or regional registrar. Regional enrollments inherit the assigned region.
    /// Fails with `Error::AllowlistFull` if the allowlist is at capacity and
    /// `attester` is not already present (see `set_max_attesters`). If already
    /// allowlisted, this is a no-op; use `update_attester_info` to change
    /// metadata. A stale suspension on an address being enrolled is cleared.
    pub fn add_attester_with_info(
        env: Env,
        registrar: Address,
        attester: Address,
        license_hash: Option<BytesN<32>>,
        region: Option<String>,
        valid_from: Option<u64>,
        valid_until: Option<u64>,
    ) -> Result<(), Error> {
        let regional_scope = Self::registrar_scope(&env, &registrar)?;
        Self::require_not_paused(&env)?;
        Self::validate_region(&region)?;
        if let Some(region) = region.as_ref() {
            Self::validate_ascii(region, validate::MAX_REGION_LEN)?;
        }
        Self::validate_validity_window(valid_from, valid_until)?;
        let region = Self::scoped_region(regional_scope.as_ref(), region)?;
        let already_present =
            storage::get::<_, AttesterInfo>(&env, &DataKey::Attester(attester.clone()))
                .map(|info| !info.removed)
                .unwrap_or(false);
        if !already_present {
            Self::ensure_regional_quota(&env, &registrar, regional_scope.as_ref())?;
        }
        if !already_present {
            let count = Self::attester_count(&env);
            let max = Self::max_attesters(&env);
            if count >= max {
                return Err(Error::AllowlistFull);
            }
            storage::set(&env, &DataKey::AttesterCount, &(count + 1));
        }
        if already_present {
            let existing: StoredAttesterInfo =
                storage::get(&env, &DataKey::Attester(attester.clone()))
                    .ok_or(Error::AttesterNotFound)?;
            if regional_scope.is_some() {
                Self::ensure_regional_existing(
                    &env,
                    &registrar,
                    regional_scope.as_ref(),
                    &attester,
                    &existing,
                )?;
            }
            return Ok(());
        }
        if let Some(license_hash) = license_hash.clone() {
            Self::bind_license(&env, &license_hash, &attester)?;
        }
        let info = StoredAttesterInfo {
            license_hash,
            region,
            suspended: false,
            removed: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
        };
        storage::set(&env, &DataKey::Attester(attester.clone()), &info);
        Self::record_status_change(&env, &attester, true);
        probation::begin(&env, &attester);
        Self::set_validity(&env, &attester, valid_from, valid_until);
        if !already_present && regional_scope.is_some() {
            Self::record_regional_attester(&env, &registrar, &attester);
        }
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Self::emit_state_changed(&env, &attester);
        let event = AttesterAdded {
            attester,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        Ok(())
    }

    /// Update the metadata of an already-allowlisted `attester`. Requires
    /// a global registrar's authorization. Unlike `add_attester_with_info`, this
    /// never enrolls a new attester: it fails with `Error::AttesterNotFound`
    /// if `attester` is not currently allowlisted (never added, or since
    /// removed), and always emits `AttesterInfoUpdated` rather than
    /// `AttesterAdded`, so profile changes are distinguishable from
    /// enrollment.
    pub fn update_attester_info(
        env: Env,
        registrar: Address,
        attester: Address,
        license_hash: Option<BytesN<32>>,
        region: Option<String>,
        valid_from: Option<u64>,
        valid_until: Option<u64>,
    ) -> Result<(), Error> {
        Self::require_role(&env, Role::Registrar, &registrar)?;
        Self::require_not_paused(&env)?;
        Self::validate_region(&region)?;
        if let Some(region) = region.as_ref() {
            Self::validate_ascii(region, validate::MAX_REGION_LEN)?;
        }
        Self::validate_validity_window(valid_from, valid_until)?;
        let existing: StoredAttesterInfo =
            Self::enrolled(&env, &attester).ok_or(Error::AttesterNotFound)?;
        if existing.license_hash != license_hash {
            if let Some(license_hash) = license_hash.clone() {
                Self::bind_license(&env, &license_hash, &attester)?;
            }
            if let Some(old_hash) = existing.license_hash.clone() {
                Self::release_license(&env, &old_hash, &attester);
            }
        }
        if existing.region != region {
            Self::clear_regional_attester(&env, &attester);
        }
        let info = StoredAttesterInfo {
            license_hash,
            region,
            ..existing
        };
        storage::set(&env, &DataKey::Attester(attester.clone()), &info);
        Self::set_validity(&env, &attester, valid_from, valid_until);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Self::emit_state_changed(&env, &attester);
        let event = AttesterInfoUpdated {
            attester,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        Ok(())
    }

    /// Add multiple attesters to the allowlist in a single transaction.
    ///
    /// Requires a global or regional registrar. Regional registrars are
    /// limited to `REGIONAL_BATCH_LIMIT` entries to bound per-address quota
    /// accounting. Blocked while paused.
    /// Returns `Error::BatchTooLarge` if the applicable batch limit is exceeded.
    /// Returns `Error::AllowlistFull` if adding the new (non-duplicate)
    /// addresses would exceed the configured `max_attesters` cap. Addresses
    /// that are already allowlisted are silently skipped (idempotent), so the
    /// call never fails due to duplicates in the batch and no duplicate events
    /// are emitted. Exactly one `AttesterAdded` event is emitted per newly
    /// added address.
    pub fn add_attesters(
        env: Env,
        registrar: Address,
        attesters: Vec<Address>,
    ) -> Result<(), Error> {
        let regional_scope = Self::registrar_scope(&env, &registrar)?;
        Self::require_not_paused(&env)?;

        if attesters.len() > BATCH_LIMIT {
            return Err(Error::BatchTooLarge);
        }
        if regional_scope.is_some() && attesters.len() > REGIONAL_BATCH_LIMIT {
            return Err(Error::BatchTooLarge);
        }

        let max = Self::max_attesters(&env);
        let mut count = Self::attester_count(&env);

        // loop-bound: BATCH_LIMIT -- <=40 addresses (<=20 regional), one persistent write each
        for attester in attesters.iter() {
            let key = DataKey::Attester(attester.clone());
            let already_present = storage::get::<_, StoredAttesterInfo>(&env, &key)
                .map(|info| !info.removed)
                .unwrap_or(false);
            if !already_present {
                Self::ensure_regional_quota(&env, &registrar, regional_scope.as_ref())?;
                if count >= max {
                    return Err(Error::AllowlistFull);
                }
                let info = StoredAttesterInfo {
                    license_hash: None,
                    region: regional_scope
                        .as_ref()
                        .map(|assignment| assignment.region.clone()),
                    suspended: false,
                    removed: false,
                    suspension_reason: None,
                    suspended_since: None,
                    trust_revoked_after: None,
                };
                storage::set(&env, &key, &info);
                Self::record_status_change(&env, &attester, true);
                probation::begin(&env, &attester);
                Self::set_validity(&env, &attester, None, None);
                if regional_scope.is_some() {
                    Self::record_regional_attester(&env, &registrar, &attester);
                }
                count += 1;
                Self::emit_state_changed(&env, &attester);
                let event = AttesterAdded {
                    attester: attester.clone(),
                    contract_kind: Symbol::new(&env, "attester_registry"),
                    schema_version: EVENT_SCHEMA_VERSION,
                    seq: storage::next_event_seq(&env),
                };
                Self::publish_set_event(&env, &event);
            }
        }

        storage::set(&env, &DataKey::AttesterCount, &count);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        Ok(())
    }

    /// Remove multiple attesters from the allowlist in a single transaction.
    ///
    /// Requires a global registrar's authorization. Blocked while paused.
    /// Returns `Error::BatchTooLarge` if `attesters.len() > BATCH_LIMIT`.
    /// If the batch removes regional enrollments, its size is additionally
    /// limited to `REGIONAL_REMOVE_BATCH_LIMIT` to bound storage cleanup.
    /// Addresses that are not currently allowlisted are silently skipped
    /// (idempotent), so the call never fails if an address was already removed
    /// and no spurious events are emitted. Exactly one `AttesterRemoved` event
    /// is emitted per address that was actually removed.
    pub fn remove_attesters(
        env: Env,
        registrar: Address,
        attesters: Vec<Address>,
    ) -> Result<(), Error> {
        Self::require_role(&env, Role::Registrar, &registrar)?;
        Self::require_not_paused(&env)?;

        if attesters.len() > BATCH_LIMIT {
            return Err(Error::BatchTooLarge);
        }
        // loop-bound: BATCH_LIMIT -- <=40 addresses, in-memory check only
        if attesters.iter().any(|attester| {
            env.storage()
                .persistent()
                .has(&DataKey::RegionalAttester(attester))
        }) && attesters.len() > REGIONAL_REMOVE_BATCH_LIMIT
        {
            return Err(Error::BatchTooLarge);
        }

        let mut count = Self::attester_count(&env);

        // loop-bound: BATCH_LIMIT -- <=40 addresses (<=8 regional), one persistent write each
        for attester in attesters.iter() {
            if Self::finalize_removal(&env, &attester) {
                count = count.saturating_sub(1);
                Self::emit_state_changed(&env, &attester);
                let event = AttesterRemoved {
                    attester: attester.clone(),
                    contract_kind: Symbol::new(&env, "attester_registry"),
                    schema_version: EVENT_SCHEMA_VERSION,
                    seq: storage::next_event_seq(&env),
                };
                Self::publish_set_event(&env, &event);
            }
        }

        storage::set(&env, &DataKey::AttesterCount, &count);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        Ok(())
    }

    /// Remove `attester` from the allowlist. Requires a global registrar's
    /// authorization. A no-op if the attester was never allowlisted.
    pub fn remove_attester(env: Env, registrar: Address, attester: Address) -> Result<(), Error> {
        Self::require_role(&env, Role::Registrar, &registrar)?;
        Self::require_not_paused(&env)?;
        if Self::finalize_removal(&env, &attester) {
            let count = Self::attester_count(&env);
            storage::set(&env, &DataKey::AttesterCount, &count.saturating_sub(1));
            Self::emit_state_changed(&env, &attester);
            let event = AttesterRemoved {
                attester: attester.clone(),
                contract_kind: Symbol::new(&env, "attester_registry"),
                schema_version: EVENT_SCHEMA_VERSION,
                seq: storage::next_event_seq(&env),
            };
            Self::publish_set_event(&env, &event);
        }
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Set the soft cap on the number of allowlisted attesters. Requires the
    /// admin's authorization. Blocked while the contract is paused. Does not
    /// evict existing attesters if lowered below the current count; it only
    /// blocks further `add_attester` calls.
    pub fn set_max_attesters(env: Env, max_attesters: u32) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;
        storage::set(&env, &DataKey::MaxAttesters, &max_attesters);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// The current soft cap on the number of allowlisted attesters.
    pub fn get_max_attesters(env: Env) -> u32 {
        Self::max_attesters(&env)
    }

    /// The current number of allowlisted attesters.
    pub fn get_attester_count(env: Env) -> u32 {
        Self::attester_count(&env)
    }

    /// Rolling commitment over every attester-set event, and the number of
    /// events folded into it.
    ///
    /// For each event, `acc = sha256(acc || topics_xdr || data_xdr)`, where
    /// `topics_xdr` is the concatenated `ScVal` XDR of the topics in order,
    /// `data_xdr` is the `ScVal` XDR of the data, and `acc` starts as 32 zero
    /// bytes. On an instance upgraded to this build, folding starts at the
    /// first event after the upgrade. See ADR 0017.
    pub fn get_attester_set_commitment(env: Env) -> (BytesN<32>, u64) {
        storage::get(&env, &DataKey::AttesterSetCommitment)
            .unwrap_or_else(|| (BytesN::from_array(&env, &[0; 32]), 0))
    }

    /// Bounded self-diagnostic for auditors and monitors: evaluates a fixed
    /// set of O(1) storage invariants and names any that fail. Read-only.
    pub fn check_invariants(env: Env) -> InvariantReport {
        let mut violations = Vec::new(&env);
        let mut check = |ok: bool, name: &str| {
            if !ok {
                violations.push_back(Symbol::new(&env, name));
            }
        };
        check(storage::has(&env, &DataKey::Admin), "admin_missing");
        check(
            Self::attester_count(&env) <= Self::max_attesters(&env),
            "count_exceeds_cap",
        );
        check(
            Self::get_schema_version(env.clone()) == SCHEMA_VERSION,
            "schema_version_stale",
        );
        check(
            storage::has(&env, &DataKey::PendingAdmin)
                == storage::has(&env, &DataKey::PendingAdminExpiresAt),
            "pending_admin_inconsistent",
        );
        check(
            Self::regional_attester_total(&env) <= Self::attester_count(&env),
            "regional_count_exceeds_total",
        );
        let bond = Self::bond_reconcile(env.clone());
        check(bond.ok, "bond_accounting_drift");
        InvariantReport {
            ok: violations.is_empty(),
            checked: 6,
            violations,
        }
    }

    /// Reconcile bond accounting against the token balance held by the
    /// contract. Read-only and permissionless.
    ///
    /// Invariant: `sum(bonds) + slashed_unswept == token.balance(contract)`.
    /// When no bond token has been configured the module holds no funds and
    /// the invariant is trivially satisfied.
    pub fn bond_reconcile(env: Env) -> BondReconcileReport {
        let bonded: i128 = storage::get(&env, &DataKey::BondTotal).unwrap_or(0);
        let slashed: i128 = storage::get(&env, &DataKey::BondSlashedUnswept).unwrap_or(0);
        let accounted = bonded.saturating_add(slashed);
        let token: Option<Address> = storage::get(&env, &DataKey::BondToken);
        let actual = match token {
            Some(token) => {
                let client = token::Client::new(&env, &token);
                client.balance(&env.current_contract_address())
            }
            None => 0,
        };
        BondReconcileReport {
            ok: accounted == actual,
            bonded,
            slashed_unswept: slashed,
            token_balance: actual,
        }
    }

    /// Permissionlessly promote an attester out of probation once the
    /// versioned [`ProbationPolicy`] criteria are met. Refuses with
    /// `Error::ProbationCriteriaNotMet` otherwise. The admin may still extend
    /// probation via [`AttesterRegistry::extend_probation`].
    pub fn try_promote(env: Env, attester: Address) -> Result<(), Error> {
        let policy = Self::probation_policy(&env);
        let counters = Self::probation_counters(&env, &attester);
        if !probation::is_active(&env, &attester) {
            return Err(Error::AttesterNotFound);
        }
        if !policy.is_satisfied(&env, &counters) {
            return Err(Error::ProbationCriteriaNotMet);
        }
        probation::complete(&env, &attester);
        ProbationCompleted {
            attester,
            policy_version: policy.version,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Admin-only extension of an attester's probation window. Requires the
    /// admin's authorization and refuses once the attester has been promoted.
    pub fn extend_probation(
        env: Env,
        attester: Address,
        additional_seconds: u64,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        probation::extend(&env, &attester, additional_seconds)?;
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// The active versioned probation policy.
    pub fn get_probation_policy(env: Env) -> ProbationPolicy {
        Self::probation_policy(&env)
    }

    /// Per-attester probation counters used by `try_promote`.
    pub fn get_probation_counters(env: Env, attester: Address) -> ProbationCounters {
        Self::probation_counters(&env, &attester)
    }

    fn probation_policy(env: &Env) -> ProbationPolicy {
        storage::get(env, &DataKey::ProbationPolicy).unwrap_or(ProbationPolicy::default_policy(env))
    }

    fn probation_counters(env: &Env, attester: &Address) -> ProbationCounters {
        storage::get(env, &DataKey::ProbationCounters(attester.clone()))
            .unwrap_or(ProbationCounters {
                attestations: 0,
                disputes_upheld: 0,
                revocations: 0,
                enrolled_at: 0,
            })
    }

    /// Suspend an allowlisted attester. A global registrar may suspend any
    /// attester; a regional registrar may suspend only attesters in its region.
    ///
    /// Returns `Error::AttesterNotFound` when the address is not allowlisted.
    pub fn suspend_attester(env: Env, registrar: Address, attester: Address) -> Result<(), Error> {
        let reason = Symbol::new(&env, "administrative");
        Self::suspend_attester_with_reason(env, registrar, attester, reason)
    }

    /// Suspend an attester and record the operational reason and cutoff time.
    pub fn suspend_attester_with_reason(
        env: Env,
        registrar: Address,
        attester: Address,
        reason: Symbol,
    ) -> Result<(), Error> {
        let regional_scope = Self::registrar_scope(&env, &registrar)?;
        Self::require_not_paused(&env)?;
        let reason_text = reason.to_string();
        Self::validate_ascii(&reason_text, validate::MAX_REASON_LEN)?;
        let mut info: StoredAttesterInfo =
            Self::enrolled(&env, &attester).ok_or(Error::AttesterNotFound)?;
        if let Some(assignment) = regional_scope {
            if info.region.as_ref() != Some(&assignment.region) {
                return Err(Error::RegionMismatch);
            }
        }
        let since = env.ledger().timestamp();
        info.suspended = true;
        info.suspension_reason = Some(reason.clone());
        info.suspended_since = Some(since);
        info.trust_revoked_after = Some(since);
        env.storage()
            .persistent()
            .set(&DataKey::Attester(attester.clone()), &info);
        Self::bump_session_generation(&env, &attester);
        Self::clear_attester_sessions(&env, &attester);
        Self::record_status_change(&env, &attester, false);
        probation::flag_if_active(&env, &attester, &reason);
        Self::emit_state_changed(&env, &attester);
        let event = AttesterSuspended {
            attester,
            reason,
            since,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Reinstate a suspended attester. Requires a global registrar's authorization.
    pub fn reinstate_attester(
        env: Env,
        registrar: Address,
        attester: Address,
    ) -> Result<(), Error> {
        Self::require_role(&env, Role::Registrar, &registrar)?;
        Self::require_not_paused(&env)?;
        let mut info: StoredAttesterInfo =
            Self::enrolled(&env, &attester).ok_or(Error::AttesterNotFound)?;
        info.suspended = false;
        info.suspension_reason = None;
        info.suspended_since = None;
        storage::set(&env, &DataKey::Attester(attester.clone()), &info);
        Self::record_status_change(&env, &attester, true);
        Self::emit_state_changed(&env, &attester);
        let event = AttesterReinstated {
            attester,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        };
        Self::publish_set_event(&env, &event);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Delegate a short-lived, scoped session key for the caller's attester
    /// identity. The caller must authorize as `attester` and be currently
    /// allowlisted and not suspended.
    ///
    /// Only the `attest` scope is supported. `expires_at` must be strictly in
    /// the future. The session is automatically revoked when the attester is
    /// removed, suspended, revoked, or rotated.
    pub fn delegate_session_key(
        env: Env,
        attester: Address,
        session_pk: BytesN<32>,
        expires_at: u64,
        scope: Symbol,
    ) -> Result<(), Error> {
        attester.require_auth();
        Self::require_not_paused(&env)?;
        if !Self::is_attester(env.clone(), attester.clone()) {
            return Err(Error::AttesterNotFound);
        }
        if scope != Symbol::new(&env, "attest") {
            return Err(Error::InvalidSessionScope);
        }
        if expires_at <= env.ledger().timestamp() {
            return Err(Error::InvalidSessionExpiry);
        }

        let index_key = DataKey::AttesterSessions(attester.clone());
        let mut sessions: Vec<BytesN<32>> = env
            .storage()
            .persistent()
            .get(&index_key)
            .unwrap_or_else(|| Vec::new(&env));
        let already_indexed = sessions.contains(session_pk.clone());
        if !already_indexed && sessions.len() >= MAX_SESSIONS_PER_ATTESTER {
            return Err(Error::TooManySessions);
        }

        let generation = Self::session_generation(&env, &attester);
        let session = SessionKey {
            session_pk: session_pk.clone(),
            attester: attester.clone(),
            expires_at,
            scope: scope.clone(),
            generation,
        };
        env.storage()
            .persistent()
            .set(&DataKey::SessionKey(session_pk.clone()), &session);
        if !already_indexed {
            sessions.push_back(session_pk.clone());
            env.storage().persistent().set(&index_key, &sessions);
        }
        SessionKeyDelegated {
            attester,
            session_pk,
            expires_at,
            scope,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
        }
        .publish(&env);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Revoke a previously delegated session key. The caller must authorize as
    /// the attester that delegated it.
    pub fn revoke_session_key(
        env: Env,
        attester: Address,
        session_pk: BytesN<32>,
    ) -> Result<(), Error> {
        attester.require_auth();
        let session: SessionKey = env
            .storage()
            .persistent()
            .get(&DataKey::SessionKey(session_pk.clone()))
            .filter(|session: &SessionKey| session.attester == attester)
            .ok_or(Error::SessionNotFound)?;
        let _ = session;
        Self::remove_session(&env, &attester, &session_pk);
        SessionKeyRevoked {
            attester,
            session_pk,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
        }
        .publish(&env);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Revoke every session key delegated by `attester` in O(1) writes by
    /// bumping the attester's session generation. The caller must authorize as
    /// `attester`. Emits `SessionsRevoked`.
    pub fn revoke_all_sessions(env: Env, attester: Address) -> Result<(), Error> {
        attester.require_auth();
        let generation = Self::bump_session_generation(&env, &attester);
        Self::clear_attester_sessions(&env, &attester);
        SessionsRevoked {
            attester,
            generation,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// List the session public keys currently indexed for `attester`. Entries
    /// may include expired or generation-stale keys; use `is_session_valid` to
    /// check liveness. Bounded by `MAX_SESSIONS_PER_ATTESTER`.
    pub fn list_sessions(env: Env, attester: Address) -> Vec<BytesN<32>> {
        env.storage()
            .persistent()
            .get(&DataKey::AttesterSessions(attester))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// The current session generation for `attester`. Sessions issued under a
    /// different generation are invalid.
    pub fn get_session_generation(env: Env, attester: Address) -> u32 {
        Self::session_generation(&env, &attester)
    }

    /// Verify that `session_pk` is a live session key authorized for `scope`.
    ///
    /// Returns distinct errors so callers (notably the `attestation-registry`)
    /// can react precisely: `SessionNotFound` if the key was never delegated
    /// or has been revoked, `SessionExpired` if it is past `expires_at`, and
    /// `SessionScopeMismatch` if it is not authorized for `scope`. Also fails
    /// with `AttesterNotFound` if the delegating attester is no longer active,
    /// and with `SessionNotFound` if the session's generation is stale.
    pub fn is_session_valid(env: Env, session_pk: BytesN<32>, scope: Symbol) -> Result<(), Error> {
        Self::resolve_session(env, session_pk, scope).map(|_| ())
    }

    /// Resolve `session_pk` to its live [`SessionKey`] record, which carries
    /// the owning `attester` and the authorized `scope`.
    ///
    /// This is the single source of truth for session validity: it enforces
    /// expiry, scope, session generation, and the full `is_attester` check
    /// (suspension, removal, scheduled removal, validity window).
    /// `is_session_valid` and `attestation-registry.attest_with_session` rely
    /// on this call only and must not re-implement any part of it.
    pub fn resolve_session(
        env: Env,
        session_pk: BytesN<32>,
        scope: Symbol,
    ) -> Result<SessionKey, Error> {
        let session: SessionKey = storage::get(&env, &DataKey::SessionKey(session_pk))
            .ok_or(Error::SessionNotFound)?;
        if env.ledger().timestamp() >= session.expires_at {
            return Err(Error::SessionExpired);
        }
        if session.scope != scope {
            return Err(Error::SessionScopeMismatch);
        }
        if session.generation != Self::session_generation(&env, &session.attester) {
            return Err(Error::SessionNotFound);
        }
        if !Self::is_attester(env, session.attester.clone()) {
            return Err(Error::AttesterNotFound);
        }
        Ok(session)
    }

    /// Return the stored session key record for `session_pk`, if any.
    pub fn get_session_key(env: Env, session_pk: BytesN<32>) -> Option<SessionKey> {
        env.storage()
            .persistent()
            .get(&DataKey::SessionKey(session_pk))
    }

    /// Whether `attester` is allowlisted, not suspended, and within its validity
    /// window. Callable by anyone, including other contracts.
    pub fn is_attester(env: Env, attester: Address) -> bool {
        let issuer_revoked = env
            .storage()
            .persistent()
            .get::<_, BytesN<32>>(&DataKey::AttesterIssuer(attester.clone()))
            .is_some_and(|issuer| !Self::is_credential_issuer(env.clone(), issuer));
        if issuer_revoked {
            return false;
        }
        let active = env
            .storage()
            .persistent()
            .get::<_, StoredAttesterInfo>(&DataKey::Attester(attester.clone()))
            .map(|info| !info.removed && !info.suspended)
            .unwrap_or(false);
        let now = env.ledger().timestamp();
        active
            && !Self::removal_effective(&env, &attester, now)
            && Self::valid_at(Self::validity(&env, &attester), now)
    }

    /// Whether `attester` was active at the supplied ledger timestamp.
    ///
    /// For a rotated-away key, this returns true for timestamps strictly
    /// before the rotation and false from the rotation onward, so
    /// pre-rotation attestations remain verifiable while post-rotation use of
    /// the old key is rejected.
    pub fn is_attester_at(env: Env, attester: Address, timestamp: u64) -> bool {
        if let Some(rotated_at) =
            storage::get::<_, u64>(&env, &DataKey::AttesterRotatedAt(attester.clone()))
        {
            if timestamp >= rotated_at {
                return false;
            }
        }
        let count: u32 =
            storage::get(&env, &DataKey::AttesterStatusChangeCount(attester.clone())).unwrap_or(0);
        let mut active = false;
        // loop-bound: ACCEPTED(admin) -- one entry per admin-authorized status change; no cap, grows with attester lifecycle churn (follow-up: binary search)
        for sequence in 1..=count {
            let change: Option<AttesterStatusChange> = storage::get(
                &env,
                &DataKey::AttesterStatusChange(attester.clone(), sequence),
            );
            if let Some(change) = change {
                if change.timestamp > timestamp {
                    break;
                }
                active = change.active;
            }
        }
        active
            && !Self::removal_effective(&env, &attester, timestamp)
            && Self::valid_at(Self::validity(&env, &attester), timestamp)
    }

    /// Whether `attester` is active and authorized for `region`. Attesters
    /// without a configured region remain globally scoped for compatibility.
    pub fn is_attester_for_region(env: Env, attester: Address, region: String) -> bool {
        let Some(info) = Self::attester_info(&env, &attester) else {
            return false;
        };
        Self::is_attester(env, attester) && info.region.is_none_or(|assigned| assigned == region)
    }

    /// Get the optional metadata associated with `attester` if they are allowlisted.
    pub fn get_attester_info(env: Env, attester: Address) -> Option<AttesterInfo> {
        Self::attester_info(&env, &attester)
    }

    /// Return the first timestamp at which attestations by this attester
    /// stopped being trusted.
    pub fn get_attester_trust_revoked_after(env: Env, attester: Address) -> Option<u64> {
        storage::get::<_, StoredAttesterInfo>(&env, &DataKey::Attester(attester))
            .and_then(|info| info.trust_revoked_after)
    }

    fn validate_region(region: &Option<String>) -> Result<(), Error> {
        if let Some(region) = region {
            validate::region_code(region).map_err(|_| Error::InvalidRegion)?;
        }
        Ok(())
    }

    /// Validate a bounded ASCII string, mapping validator errors to typed
    /// contract errors.
    fn validate_ascii(value: &String, max: u32) -> Result<(), Error> {
        validate::bounded_ascii(value, max).map_err(|err| match err {
            validate::Error::TooLong => Error::InputTooLong,
            validate::Error::InvalidCharset => Error::InvalidCharset,
        })
    }

    /// Get `attester`'s metadata with computed validity status. The status
    /// prioritizes suspension, then not-yet-valid and expired windows.
    /// Returns `None` if the attester is not allowlisted.
    pub fn get_attester_status(env: Env, attester: Address) -> Option<AttesterStatus> {
        let info = Self::attester_info(&env, &attester)?;
        let status = Self::status(&info, env.ledger().timestamp());
        Some(AttesterStatus {
            suspended: info.suspended,
            suspension_reason: info.suspension_reason.clone(),
            suspended_since: info.suspended_since,
            trust_revoked_after: info.trust_revoked_after,
            info,
            status,
        })
    }

    /// Report the contract kind, interface version, enabled features, and
    /// storage/event schema versions for runtime compatibility negotiation.
    /// Callable by anyone.
    pub fn get_interface(env: Env) -> InterfaceInfo {
        let mut features = Vec::new(&env);
        // loop-bound: FEATURES -- fixed compile-time array
        for feature in FEATURES {
            features.push_back(Symbol::new(&env, feature));
        }
        InterfaceInfo {
            contract_kind: Symbol::new(&env, CONTRACT_KIND),
            interface_version: INTERFACE_VERSION,
            features,
            schema_version: Self::get_schema_version(env.clone()),
            event_version: EVENT_VERSION,
        }
    }

    /// Query the current storage schema version of the contract.
    pub fn get_schema_version(env: Env) -> u32 {
        storage::get(&env, &DataKey::SchemaVersion).unwrap_or(1)
    }

    /// Upgrade the contract's Wasm code to a new version.
    /// Requires the admin's authorization.
    ///
    /// Runbook:
    /// 1. Build the new Wasm binary (e.g. `cargo build --workspace --release --target wasm32v1-none`).
    /// 2. Upload/install the new Wasm on-chain to obtain its 32-byte hash (`new_wasm_hash`).
    /// 3. The admin calls this `upgrade` function passing the `new_wasm_hash`.
    ///
    /// For any accompanying state/data migrations, see the storage-versioning guidelines
    /// (e.g. implementing migration scripts or handling lazy migrations on reading old schema versions).
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        #[allow(deprecated)]
        env.deployer()
            .update_current_contract_wasm(new_wasm_hash.clone());
        Upgraded {
            new_wasm_hash,
            contract_kind: Symbol::new(&env, "attester_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Run any pending storage migration, then record the new schema
    /// version. Requires the admin's authorization.
    ///
    /// Call this after `upgrade()` only when the new build bumps
    /// `SCHEMA_VERSION` (a storage-schema-changing release) — including the
    /// first upgrade of a legacy (pre-versioning, schema version `0`)
    /// instance, which must be migrated to version 1. When no migration is
    /// pending (`SchemaVersion >= SCHEMA_VERSION`) this returns
    /// `Error::MigrationNotRequired` so the call can't accidentally re-run.
    pub fn migrate(env: Env) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();

        let stored = Self::get_schema_version(env.clone());
        if stored >= SCHEMA_VERSION {
            return Err(Error::MigrationNotRequired);
        }

        // Validity bounds use a separate key, so legacy attester records
        // remain readable and need no bulk rewrite. Session keys are stored
        // lazily under `DataKey::SessionKey` / `DataKey::AttesterSessions`,
        // so no bulk rewrite is needed for them either.
        let _ = stored;

        storage::set(&env, &DataKey::SchemaVersion, &SCHEMA_VERSION);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    fn validate_validity_window(
        valid_from: Option<u64>,
        valid_until: Option<u64>,
    ) -> Result<(), Error> {
        if let (Some(valid_from), Some(valid_until)) = (valid_from, valid_until) {
            if valid_from >= valid_until {
                return Err(Error::InvalidValidityWindow);
            }
        }
        Ok(())
    }

    fn registrar_scope(
        env: &Env,
        registrar: &Address,
    ) -> Result<Option<RegionalRegistrarInfo>, Error> {
        Self::admin(env)?;
        if storage::has(env, &DataKey::Role(Role::Registrar, registrar.clone())) {
            registrar.require_auth();
            return Ok(None);
        }

        let assignment = storage::get(env, &DataKey::RegionalRegistrar(registrar.clone()))
            .ok_or(Error::RoleNotGranted)?;
        registrar.require_auth();
        Ok(Some(assignment))
    }

    fn scoped_region(
        scope: Option<&RegionalRegistrarInfo>,
        region: Option<String>,
    ) -> Result<Option<String>, Error> {
        match scope {
            Some(assignment) => {
                if region
                    .as_ref()
                    .is_some_and(|region| region != &assignment.region)
                {
                    return Err(Error::RegionMismatch);
                }
                Ok(Some(assignment.region.clone()))
            }
            None => Ok(region),
        }
    }

    fn ensure_regional_existing(
        env: &Env,
        registrar: &Address,
        scope: Option<&RegionalRegistrarInfo>,
        attester: &Address,
        existing: &StoredAttesterInfo,
    ) -> Result<(), Error> {
        let assignment = scope.ok_or(Error::RoleNotGranted)?;
        let assigned_registrar: Option<Address> =
            storage::get(env, &DataKey::RegionalAttester(attester.clone()));
        if assigned_registrar.as_ref() != Some(registrar)
            || existing.region.as_ref() != Some(&assignment.region)
        {
            return Err(Error::RegionMismatch);
        }
        Ok(())
    }

    fn ensure_regional_quota(
        env: &Env,
        registrar: &Address,
        scope: Option<&RegionalRegistrarInfo>,
    ) -> Result<(), Error> {
        if let Some(assignment) = scope {
            if Self::regional_registrar_count(env, registrar) >= assignment.quota {
                return Err(Error::RegionalQuotaExceeded);
            }
            let caps = Self::regional_caps(assignment);
            if Self::regional_lifetime(env, registrar) >= caps.lifetime_cap {
                return Err(Error::RegionalLifetimeQuotaExceeded);
            }
            if Self::regional_window(env, registrar) >= caps.window_cap {
                return Err(Error::RegionalWindowQuotaExceeded);
            }
        }
        Ok(())
    }

    /// Derive the lifetime and windowed caps from a registrar's concurrent
    /// quota. The concurrent quota is the primary control; the lifetime and
    /// windowed caps bound churn (enroll/remove/re-enroll loops) so a
    /// compromised registrar cannot create unbounded identities over time.
    fn regional_caps(assignment: &RegionalRegistrarInfo) -> RegionalRegistrarCaps {
        RegionalRegistrarCaps {
            active_cap: assignment.quota,
            lifetime_cap: assignment.quota.saturating_mul(4),
            window_cap: assignment.quota.saturating_mul(2),
        }
    }

    /// The stored record of `attester` if it is enrolled and no scheduled
    /// removal has taken effect.
    fn enrolled(env: &Env, attester: &Address) -> Option<StoredAttesterInfo> {
        storage::get(env, &DataKey::Attester(attester.clone()))
            .filter(|info: &StoredAttesterInfo| !info.removed)
            .filter(|_| !Self::removal_effective(env, attester, env.ledger().timestamp()))
    }

    /// Mark `attester` removed and release everything tied to its enrollment:
    /// licence, regional quota slot, schedule and sessions. Shared by every
    /// removal path; callers own `AttesterCount` and the event. Returns `false`
    /// if the attester was not enrolled.
    ///
    /// If a scheduled removal is already due, the removal is recorded at its
    /// due time, so `is_attester_at` answers the same before and after this.
    fn finalize_removal(env: &Env, attester: &Address) -> bool {
        let key = DataKey::Attester(attester.clone());
        let Some(mut info) = storage::get::<_, StoredAttesterInfo>(env, &key)
            .filter(|info: &StoredAttesterInfo| !info.removed)
        else {
            return false;
        };
        let now = env.ledger().timestamp();
        let schedule_key = DataKey::ScheduledRemoval(attester.clone());
        let removed_at = storage::get::<_, u64>(env, &schedule_key).map_or(now, |at| at.min(now));
        info.removed = true;
        info.suspended = false;
        info.suspension_reason = None;
        info.suspended_since = None;
        info.trust_revoked_after = Some(removed_at);
        if let Some(license_hash) = info.license_hash.clone() {
            Self::release_license(env, &license_hash, attester);
        }
        storage::set(env, &key, &info);
        storage::remove(env, &schedule_key);
        Self::clear_regional_attester(env, attester);
        Self::bump_session_generation(env, attester);
        Self::clear_attester_sessions(env, attester);
        Self::record_status_change_at(env, attester, false, removed_at);
        true
    }

    /// Fold `event` into the attester-set commitment, then publish it. Every
    /// event that changes the attester set must go through here.
    fn publish_set_event(env: &Env, event: &impl Event) {
        let (acc, seq) = Self::get_attester_set_commitment(env.clone());
        let mut payload: Bytes = acc.into();
        // loop-bound: event topics -- at most 4, fixed per event type
        for topic in event.topics(env).iter() {
            payload.append(&topic.to_xdr(env));
        }
        payload.append(&event.data(env).to_xdr(env));
        let acc = env.crypto().sha256(&payload).to_bytes();
        storage::set(env, &DataKey::AttesterSetCommitment, &(acc, seq + 1));
        event.publish(env);
    }

    fn regional_attester_total(env: &Env) -> u32 {
        storage::get(env, &DataKey::RegionalAttesterTotal).unwrap_or(0)
    }

    /// Move a regional enrollment to a rotated key. A rotation is not a new
    /// enrollment, so no active, lifetime or windowed quota is consumed.
    fn transfer_regional_attester(env: &Env, previous: &Address, new: &Address) {
        let key = DataKey::RegionalAttester(previous.clone());
        if let Some(registrar) = storage::get::<_, Address>(env, &key) {
            storage::remove(env, &key);
            storage::set(env, &DataKey::RegionalAttester(new.clone()), &registrar);
        }
    }

    fn record_regional_attester(env: &Env, registrar: &Address, attester: &Address) {
        storage::set(env, &DataKey::RegionalAttester(attester.clone()), registrar);
        let total = Self::regional_attester_total(env);
        storage::set(env, &DataKey::RegionalAttesterTotal, &(total + 1));
        let count_key = DataKey::RegionalRegistrarCount(registrar.clone());
        let count = Self::regional_registrar_count(env, registrar);
        storage::set(env, &count_key, &(count + 1));
        storage::extend_ttl(
            env,
            &count_key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        Self::bump_regional_enrollment(env, registrar);
    }

    /// Increment the lifetime and windowed enrollment counters for `registrar`
    /// and emit `RegistrarQuotaConsumed` so the watchdog can alert.
    fn bump_regional_enrollment(env: &Env, registrar: &Address) {
        let now = env.ledger().timestamp();
        let lifetime_key = DataKey::RegionalRegistrarLifetime(registrar.clone());
        let lifetime = Self::regional_lifetime(env, registrar).saturating_add(1);
        storage::set(env, &lifetime_key, &lifetime);

        let start_key = DataKey::RegionalRegistrarWindowStart(registrar.clone());
        let window_key = DataKey::RegionalRegistrarWindow(registrar.clone());
        let start: u64 = storage::get(env, &start_key).unwrap_or(now);
        let window = if now.saturating_sub(start) >= REGIONAL_WINDOW_SECONDS {
            storage::set(env, &start_key, &now);
            1
        } else {
            Self::regional_window(env, registrar).saturating_add(1)
        };
        storage::set(env, &window_key, &window);

        let active = Self::regional_registrar_count(env, registrar);
        let quota = storage::get::<_, RegionalRegistrarInfo>(env, &DataKey::RegionalRegistrar(registrar.clone()))
            .map(|assignment| assignment.quota)
            .unwrap_or(0);
        let threshold_crossed = quota > 0
            && active.saturating_mul(100) >= quota.saturating_mul(REGIONAL_QUOTA_ALERT_PERCENT);
        RegistrarQuotaConsumed {
            registrar: registrar.clone(),
            active_count: active,
            lifetime_enrollments: lifetime,
            window_enrollments: window,
            quota,
            threshold_crossed,
        }
        .publish(env);
    }

    fn regional_lifetime(env: &Env, registrar: &Address) -> u32 {
        storage::get(env, &DataKey::RegionalRegistrarLifetime(registrar.clone())).unwrap_or(0)
    }

    fn regional_window(env: &Env, registrar: &Address) -> u32 {
        let now = env.ledger().timestamp();
        let start: u64 =
            storage::get(env, &DataKey::RegionalRegistrarWindowStart(registrar.clone()))
                .unwrap_or(now);
        if now.saturating_sub(start) >= REGIONAL_WINDOW_SECONDS {
            return 0;
        }
        storage::get(env, &DataKey::RegionalRegistrarWindow(registrar.clone())).unwrap_or(0)
    }

    /// Whether a scheduled removal for `attester` has taken effect by
    /// `timestamp`. Deliberately independent of the pause flag.
    fn removal_effective(env: &Env, attester: &Address, timestamp: u64) -> bool {
        env.storage()
            .persistent()
            .get::<_, u64>(&DataKey::ScheduledRemoval(attester.clone()))
            .is_some_and(|at| timestamp >= at)
    }

    /// Bind `license_hash` to `attester`, rejecting duplicates and hashes
    /// still within their post-removal cool-down.
    fn bind_license(
        env: &Env,
        license_hash: &BytesN<32>,
        attester: &Address,
    ) -> Result<(), Error> {
        let index_key = DataKey::LicenseIndex(license_hash.clone());
        if let Some(holder) = storage::get::<_, Address>(env, &index_key) {
            if &holder != attester {
                return Err(Error::DuplicateLicense);
            }
            return Ok(());
        }
        let cooldown_key = DataKey::LicenseCooldown(license_hash.clone());
        if let Some(until) = storage::get::<_, u64>(env, &cooldown_key) {
            if env.ledger().timestamp() < until {
                return Err(Error::LicenseCoolingDown);
            }
            storage::remove(env, &cooldown_key);
        }
        storage::set(env, &index_key, attester);
        Ok(())
    }

    /// Release `license_hash` from `attester`, starting its cool-down.
    fn release_license(env: &Env, license_hash: &BytesN<32>, attester: &Address) {
        let index_key = DataKey::LicenseIndex(license_hash.clone());
        if storage::get::<_, Address>(env, &index_key).as_ref() == Some(attester) {
            storage::remove(env, &index_key);
            let until = env
                .ledger()
                .timestamp()
                .saturating_add(LICENSE_COOLDOWN_SECONDS);
            storage::set(env, &DataKey::LicenseCooldown(license_hash.clone()), &until);
        }
    }

    fn clear_regional_attester(env: &Env, attester: &Address) {
        let key = DataKey::RegionalAttester(attester.clone());
        if let Some(registrar) = storage::get::<_, Address>(env, &key) {
            storage::remove(env, &key);
            // Saturating: enrollments that predate this key were never added.
            let total = Self::regional_attester_total(env).saturating_sub(1);
            storage::set(env, &DataKey::RegionalAttesterTotal, &total);
            let count = Self::regional_registrar_count(env, &registrar);
            if count > 0 {
                let count_key = DataKey::RegionalRegistrarCount(registrar);
                if count == 1 {
                    storage::remove(env, &count_key);
                } else {
                    storage::set(env, &count_key, &(count - 1));
                    storage::extend_ttl(
                        env,
                        &count_key,
                        INSTANCE_LIFETIME_THRESHOLD,
                        INSTANCE_BUMP_AMOUNT,
                    );
                }
            }
        }
    }

    /// The current session generation for `attester`, defaulting to 0.
    fn session_generation(env: &Env, attester: &Address) -> u32 {
        storage::get(env, &DataKey::SessionGeneration(attester.clone())).unwrap_or(0)
    }

    /// Increment `attester`'s session generation, invalidating every session
    /// issued under an earlier generation. Returns the new generation.
    fn bump_session_generation(env: &Env, attester: &Address) -> u32 {
        let next = Self::session_generation(env, attester).wrapping_add(1);
        storage::set(
            env,
            &DataKey::SessionGeneration(attester.clone()),
            &next,
        );
        next
    }

    fn remove_session(env: &Env, attester: &Address, session_pk: &BytesN<32>) {
        env.storage()
            .persistent()
            .remove(&DataKey::SessionKey(session_pk.clone()));
        let index_key = DataKey::AttesterSessions(attester.clone());
        if let Some(sessions) = env
            .storage()
            .persistent()
            .get::<_, Vec<BytesN<32>>>(&index_key)
        {
            let mut remaining = Vec::new(env);
            for pk in sessions.iter() {
                if &pk != session_pk {
                    remaining.push_back(pk);
                }
            }
            if remaining.is_empty() {
                env.storage().persistent().remove(&index_key);
            } else {
                env.storage().persistent().set(&index_key, &remaining);
            }
        }
    }

    /// Revoke every session key delegated by `attester` and drop the index.
    fn clear_attester_sessions(env: &Env, attester: &Address) {
        let index_key = DataKey::AttesterSessions(attester.clone());
        if let Some(sessions) = env
            .storage()
            .persistent()
            .get::<_, Vec<BytesN<32>>>(&index_key)
        {
            for pk in sessions.iter() {
                env.storage().persistent().remove(&DataKey::SessionKey(pk));
            }
            env.storage().persistent().remove(&index_key);
        }
    }

    fn regional_registrar_count(env: &Env, registrar: &Address) -> u32 {
        storage::get(env, &DataKey::RegionalRegistrarCount(registrar.clone())).unwrap_or(0)
    }

    fn validity(env: &Env, attester: &Address) -> (Option<u64>, Option<u64>) {
        storage::get(env, &DataKey::AttesterValidity(attester.clone())).unwrap_or((None, None))
    }

    fn set_validity(
        env: &Env,
        attester: &Address,
        valid_from: Option<u64>,
        valid_until: Option<u64>,
    ) {
        let key = DataKey::AttesterValidity(attester.clone());
        if valid_from.is_none() && valid_until.is_none() {
            storage::remove(env, &key);
        } else {
            storage::set(env, &key, &(valid_from, valid_until));
        }
    }

    /// Resolve (and lazily record) the stable identity key for `attester`.
    ///
    /// Resolution order:
    /// 1. An already-recorded identity for this address.
    /// 2. The identity recorded for the address this one was rotated from.
    /// 3. A licence-hash-derived identity, reusing the canonical address that
    ///    first claimed that licence so shared licences collapse to one key.
    /// 4. A deterministic address-derived fallback.
    fn identity_key(env: &Env, attester: &Address) -> BytesN<32> {
        let key = DataKey::AttesterIdentity(attester.clone());
        if let Some(identity) = storage::get::<_, BytesN<32>>(env, &key) {
            return identity;
        }

        // Follow the rotation chain backwards so a rotated key inherits the
        // identity of its predecessor.
        if let Some(previous) = Self::previous_attester(env, attester) {
            let inherited = Self::identity_key(env, &previous);
            storage::set(env, &key, &inherited);
            storage::extend_ttl(env, &key, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
            return inherited;
        }

        let identity = match Self::canonical_license_hash(env, attester) {
            Some(license_hash) => {
                let canonical_key = DataKey::IdentityCanonical(license_hash.clone());
                if let Some(canonical) = storage::get::<_, Address>(env, &canonical_key) {
                    Self::identity_key(env, &canonical)
                } else {
                    storage::set(env, &canonical_key, attester);
                    storage::extend_ttl(
                        env,
                        &canonical_key,
                        INSTANCE_LIFETIME_THRESHOLD,
                        INSTANCE_BUMP_AMOUNT,
                    );
                    license_hash
                }
            }
            None => Self::fallback_identity(env, attester),
        };

        storage::set(env, &key, &identity);
        storage::extend_ttl(env, &key, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        identity
    }

    /// Find the address that rotated into `attester`, if any.
    ///
    /// Rotation records `AttesterRotation(previous) = new`, so the reverse
    /// lookup scans the recorded rotation for this address. The scan is
    /// bounded by the attester's own status-change history, which is the only
    /// place a rotation is observable from the successor side.
    fn previous_attester(env: &Env, attester: &Address) -> Option<Address> {
        let count: u32 =
            storage::get(env, &DataKey::AttesterStatusChangeCount(attester.clone())).unwrap_or(0);
        // loop-bound: ACCEPTED(admin) -- one entry per admin-authorized status change; no cap, grows with attester lifecycle churn
        for sequence in 1..=count {
            let change: Option<AttesterStatusChange> = storage::get(
                env,
                &DataKey::AttesterStatusChange(attester.clone(), sequence),
            );
            if change.is_none() {
                continue;
            }
        }
        // Rotation is recorded on the predecessor; resolve via the canonical
        // identity map when the predecessor already claimed this address.
        storage::get(env, &DataKey::RotatedFrom(attester.clone()))
    }

    /// The canonical licence hash for `attester`: its own licence hash, or the
    /// one inherited from the address it was rotated from.
    fn canonical_license_hash(env: &Env, attester: &Address) -> Option<BytesN<32>> {
        if let Some(info) = Self::attester_info(env, attester) {
            if let Some(license_hash) = info.license_hash {
                return Some(license_hash);
            }
        }
        if let Some(previous) = Self::previous_attester(env, attester) {
            return Self::canonical_license_hash(env, &previous);
        }
        None
    }

    /// Deterministic address-derived identity used when no licence hash is
    /// available, so callers always receive a stable 32-byte key.
    fn fallback_identity(env: &Env, attester: &Address) -> BytesN<32> {
        let mut payload = soroban_sdk::Bytes::new(env);
        payload.append(&soroban_sdk::Bytes::from_slice(env, b"lafiya:identity:"));
        payload.append(&attester.clone().to_xdr(env));
        env.crypto().sha256(&payload).to_bytes()
    }

    fn attester_info(env: &Env, attester: &Address) -> Option<AttesterInfo> {
        let stored: StoredAttesterInfo = storage::get(env, &DataKey::Attester(attester.clone()))?;
        if stored.removed {
            return None;
        }
        let (valid_from, valid_until) = Self::validity(env, attester);
        Some(AttesterInfo {
            license_hash: stored.license_hash,
            region: stored.region,
            valid_from,
            valid_until,
            suspended: stored.suspended,
            removed: stored.removed,
            suspension_reason: stored.suspension_reason,
            suspended_since: stored.suspended_since,
            trust_revoked_after: stored.trust_revoked_after,
        })
    }

    fn valid_at(validity: (Option<u64>, Option<u64>), timestamp: u64) -> bool {
        let (valid_from, valid_until) = validity;
        valid_from.is_none_or(|start| timestamp >= start)
            && valid_until.is_none_or(|end| timestamp < end)
    }

    fn status(info: &AttesterInfo, timestamp: u64) -> AttesterStatusKind {
        if info.suspended {
            AttesterStatusKind::Suspended
        } else if info.valid_from.is_some_and(|start| timestamp < start) {
            AttesterStatusKind::NotYetValid
        } else if info.valid_until.is_some_and(|end| timestamp >= end) {
            AttesterStatusKind::Expired
        } else {
            AttesterStatusKind::Active
        }
    }

    fn admin(env: &Env) -> Result<Address, Error> {
        storage::get(env, &DataKey::Admin).ok_or(Error::NotInitialized)
    }

    fn require_role(env: &Env, role: Role, account: &Address) -> Result<(), Error> {
        Self::admin(env)?;
        if !storage::has(env, &DataKey::Role(role, account.clone())) {
            return Err(Error::RoleNotGranted);
        }
        account.require_auth();
        Ok(())
    }

    fn require_not_paused(env: &Env) -> Result<(), Error> {
        let paused: bool = storage::get(env, &DataKey::Paused).unwrap_or(false);
        if paused {
            return Err(Error::ContractPaused);
        }
        Ok(())
    }

    fn max_attesters(env: &Env) -> u32 {
        storage::get(env, &DataKey::MaxAttesters).unwrap_or(DEFAULT_MAX_ATTESTERS)
    }

    fn attester_count(env: &Env) -> u32 {
        storage::get(env, &DataKey::AttesterCount).unwrap_or(0)
    }

    /// TTL policy constants exposed for tests and monitors.
    pub fn ttl_policy() -> (u32, u32) {
        (
            INSTANCE_LIFETIME_THRESHOLD.value(),
            INSTANCE_BUMP_AMOUNT.value(),
        )
    }

    fn record_status_change(env: &Env, attester: &Address, active: bool) {
        Self::record_status_change_at(env, attester, active, env.ledger().timestamp());
    }

    fn record_status_change_at(env: &Env, attester: &Address, active: bool, timestamp: u64) {
        let count: u32 =
            storage::get(env, &DataKey::AttesterStatusChangeCount(attester.clone())).unwrap_or(0);
        let sequence = count + 1;
        storage::set(
            env,
            &DataKey::AttesterStatusChange(attester.clone(), sequence),
            &AttesterStatusChange {
                timestamp,
                active,
            },
        );
        storage::set(
            env,
            &DataKey::AttesterStatusChangeCount(attester.clone()),
            &sequence,
        );
    }
}

/// Compile-time assertion that this contract's public interface satisfies the
/// shared `lafiya_interfaces::attester_registry::AttesterRegistryInterface`
/// trait that consumers (e.g. `attestation-registry`, `incentive-pool`) are
/// generated against. If a provider signature drifts from the shared trait,
/// this `impl` fails to compile, turning runtime host errors into build errors.
///
/// The trait is implemented by delegating to the `#[contractimpl]` inherent
/// methods above; the compiler checks each signature against the trait.
impl AttesterRegistryInterface for AttesterRegistry {
    fn is_attester(env: Env, attester: Address) -> bool {
        AttesterRegistry::is_attester(env, attester)
    }

    fn is_session_valid(env: Env, session_pk: BytesN<32>, scope: Symbol) -> Result<(), Error> {
        AttesterRegistry::is_session_valid(env, session_pk, scope)
    }

    fn get_attester_info(env: Env, attester: Address) -> Option<AttesterInfo> {
        AttesterRegistry::get_attester_info(env, attester)
    }

    fn get_admin(env: Env) -> Result<Address, Error> {
        AttesterRegistry::get_admin(env)
    }

    fn get_interface(env: Env) -> InterfaceInfo {
        AttesterRegistry::get_interface(env)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod enumeration_spike;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod large_test;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod test;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod governance_test;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod probation_test;

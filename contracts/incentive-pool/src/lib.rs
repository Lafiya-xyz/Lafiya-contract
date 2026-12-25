#![no_std]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]
#![allow(missing_docs)] // soroban macros generate undocumented public items

//! # Incentive Pool
//!
//! Bounded USDC payout/escrow contract for the M2 milestone.
//! Donors fund the pool, an approver authorizes work items, and
//! approved allowlisted attesters claim per-item payouts with
//! per-attestation replay protection.
//!
//! Payout integrity rules implemented here:
//!
//! - **Epoch budgets (#846):** a `propose`/`apply` epoch-config change takes
//!   effect only at the next epoch boundary. The config that governed an
//!   epoch at its start keeps governing it for the whole epoch, so no
//!   propose/apply/approve interleaving can exceed the per-epoch cap that was
//!   in force. `get_epoch_config_effective_at(epoch_start)` exposes the
//!   governing config for any epoch start.
//! - **Non-standard SEP-41 tokens (#847):** claims and vesting payouts verify
//!   the recipient can receive (`can_receive`) before transferring, verify the
//!   pool's observed balance delta after transferring, and refuse to mark a
//!   work item claimed unless the transfer succeeded. Clawback-induced
//!   negative drift blocks claims until `resolve_drift`, which emits
//!   `ClawbackObserved`.
//! - **Vesting precision (#848):** vesting uses floored linear shares
//!   computed by an overflow-safe decomposition valid up to `i128::MAX`
//!   grants (see `accounting::vested_amount`); the final claim after vesting
//!   ends releases the exact rounding remainder.
//! - **Attestation-linked payouts (#849):** approvals derived from an
//!   attestation record their `record_hash`; `claim` re-checks the
//!   attester's attestation status and the record's verification state at
//!   claim time, refusing payouts for revoked/withdrawn attestations and
//!   holding payouts for disputed records until the dispute clears.

use lafiya_contract_common::{InvariantReport, InvariantViolation, Ledgers, Seconds};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, token, xdr::ToXdr, Address,
    Bytes, BytesN, Env, Map, Symbol, Vec,
};

// Cross-contract client traits are generated from the shared
// `lafiya-interfaces` crate so that a provider signature change breaks
// this crate's build instead of surfacing as a runtime host error.
// See ADR 0002.
pub use lafiya_interfaces::{
    AttesterAttestationStatus, AttesterRegistryClient, AttestationRegistryClient, VerificationState,
};

mod accounting;

const SCHEMA_VERSION: u32 = 1;

/// Domain separator for work-item id derivation (see `derive_work_item_id`).
const WORK_ITEM_DOMAIN: &[u8] = b"LAFIYA-WORK-ITEM-v1";

/// Domain separator for vesting grant id derivation.
const VESTING_GRANT_DOMAIN: &[u8] = b"LAFIYA-VESTING-GRANT-v1";

/// Maximum number of items accepted by `approve_work_items`.
///
/// Each item writes one persistent `WorkItem` entry; the batch additionally
/// writes the instance entry and one epoch counter (18 writes at cap). Each
/// item typically reads 4 entries (84 reads at cap with distinct attesters),
/// under the per-transaction read/write entry limits. See
/// `budgets/incentive-pool-batch-approval.json` for the footprint analysis.
pub const MAX_BATCH_APPROVALS: u32 = 16;

/// Base for the index-bearing error returned by `approve_work_items`:
/// `BATCH_ERROR_BASE + index * 100 + inner_error_code`.
pub const BATCH_ERROR_BASE: u32 = 10_000;

/// Delay before a newly designated payout address takes effect (48 hours).
/// Gives an attester time to notice and suspend a takeover of their key.
pub const PAYOUT_ADDRESS_DELAY: Seconds = Seconds::from_hours(48);

/// Delay before a proposed epoch-budget change can be applied (48 hours).
pub const EPOCH_CONFIG_DELAY: Seconds = Seconds::from_hours(48);

/// Timelock applied to payout-rate changes (2 days), in ledger seconds.
pub const SCHEDULE_TIMELOCK_SECS: u64 = 2 * 24 * 60 * 60;

/// Maximum length in bytes of the optional approval metadata blob (#681).
pub const MAX_METADATA_BYTES: u32 = 1_024;

/// Instance storage TTL policy: threshold 30 days, extend to 90 days.
/// Expressed in ledgers via the close-time assumption in
/// `lafiya_contract_common::time` (docs/architecture/storage-versioning.md).
const INSTANCE_BUMP_AMOUNT: Ledgers = Ledgers::covering(Seconds::from_days(90));
const INSTANCE_LIFETIME_THRESHOLD: Ledgers = Ledgers::covering(Seconds::from_days(30));

/// Persistent storage TTL policy for hot-path counters (totals, caps,
/// reservations): threshold 30 days, extend to 90 days.
const PERSISTENT_BUMP_AMOUNT: u32 = 1_555_200;
const PERSISTENT_LIFETIME_THRESHOLD: u32 = 518_400;

/// Default approval lifetime: 90 days, in seconds of ledger time.
/// Also applied to work items approved before expiry existed (ADR 0018).
pub const DEFAULT_APPROVAL_TTL_SECS: Seconds = Seconds::from_days(90);

/// Default upper bound on any approval lifetime: 365 days.
pub const DEFAULT_MAX_APPROVAL_TTL_SECS: Seconds = Seconds::from_days(365);

/// Minimum interval between permissionless `touch()` calls. Bounds the
/// griefing surface: a caller cannot force an extension more often than
/// this, and extensions are paid by the caller anyway.
pub const TOUCH_MIN_INTERVAL: Seconds = Seconds::from_hours(1);

/// Storage keys for the incentive pool.
///
/// UPGRADE SAFETY: `#[contracttype]` enums serialize variants by their
/// position index, so variant order and existing variants must never change
/// — append new variants at the end only. Reordering breaks decoding of
/// data written by earlier versions.
#[contracttype]
#[derive(Clone)]
enum DataKey {
    /// The address authorized to manage pool funds, set configuration,
    /// and upgrade the contract.
    Admin,
    /// Pending admin address for two-step admin transfer.
    PendingAdmin,
    /// The address authorized to approve work items for payout.
    Approver,
    /// Whether state-changing operations are currently paused.
    Paused,
    /// The storage schema version of the contract.
    SchemaVersion,
    /// The USDC (or other soroban-token) contract address held by this pool.
    Token,
    /// The deployed `attester-registry` contract consulted on every `claim`.
    AttesterRegistry,
    /// Cumulative amount deposited into the pool (i128).
    TotalDeposited,
    /// Cumulative amount paid out from the pool (i128).
    TotalPaid,
    /// Per-claim payout cap. Default: `i128::MAX` (uncapped).
    MaxPerClaim,
    /// Per-attester cumulative claim cap. Default: `i128::MAX` (uncapped).
    MaxPerAttester,
    /// Work-item info: stores the approved attester, payout amount,
    /// and approval timestamp. Absent key means the item is not approved.
    WorkItem(BytesN<32>),
    /// Whether a work item has been claimed. Absent means not yet claimed.
    WorkItemClaimed(BytesN<32>),
    /// Cumulative amount paid to a given attester across all claims.
    AttesterTotalClaimed(Address),
    /// The deployed `attestation-registry` consulted on approvals and claims.
    AttestationRegistry,
    /// Payout recipient binding for an attester (`PayoutBinding`).
    PayoutBinding(Address),
    /// Active epoch budget configuration (`EpochConfig`).
    EpochConfig,
    /// Proposed epoch budget configuration awaiting its delay.
    PendingEpochConfig,
    /// Amount approved in the epoch starting at the given timestamp.
    EpochApproved(u64),
    /// A vesting grant (`VestingGrant`), keyed by grant id.
    VestingGrant(BytesN<32>),
    /// Legacy per-grant claimed counter. Superseded by `VestingGrant.claimed`;
    /// retained for storage-index compatibility.
    VestingClaimed(BytesN<32>),
    /// Monotonic counter used to derive vesting grant ids.
    VestingGrantCount,
    // ── Variants appended after the original layout. Order is frozen. ──
    /// Whether a custody drift has been detected and claims are blocked.
    DriftDetected,
    /// Current payout-schedule version (u32).
    ScheduleVersion,
    /// Highest payout-schedule version ever applied (u32).
    ScheduleVersionHighWater,
    /// Pending (timelocked) payout-rate change for a schedule cell.
    PendingPayoutRate(u32, u32),
    /// Active payout-rate entry for a schedule cell.
    PayoutRate(u32, u32),
    /// Schedule version a specific work item was priced at.
    WorkItemScheduleVersion(BytesN<32>),
    /// Total reserved for unclaimed work items and vesting grants (i128).
    TotalReserved,
    /// Reserved amount backing live vesting grants only (i128).
    VestingReserved,
    /// Reserved amount backing approved, unclaimed work items only (i128).
    ItemReserved,
    /// Tombstone marking a cancelled work item.
    WorkItemCancelled(BytesN<32>),
    /// Tombstone marking a swept (expired, released) work item.
    WorkItemSwept(BytesN<32>),
    /// Current-shape work item record (`WorkItem`).
    WorkItemV2(BytesN<32>),
    /// Attestation record hash backing an approved work item (#849).
    WorkItemRecordHash(BytesN<32>),
    /// Whether a work item payout is held pending dispute resolution (#849).
    WorkItemHeld(BytesN<32>),
    /// Ledger timestamp of the last permissionless `touch()`.
    LastTouch,
    /// Default approval TTL override (u64 seconds).
    DefaultApprovalTtl,
    /// Maximum approval TTL override (u64 seconds).
    MaxApprovalTtl,
    /// Superseded epoch config, still governing epochs that started before
    /// `EpochConfigBoundary` (#846).
    EpochConfigPrev,
    /// First epoch boundary (u64) at which the active epoch config governs.
    EpochConfigBoundary,
}

/// One entry of an `approve_work_items` batch.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalInput {
    pub record_hash: BytesN<32>,
    pub attester: Address,
    pub payout_amount: i128,
}

/// Payout recipient for an attester. `pending` replaces `current` once
/// `effective_at` has passed.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayoutBinding {
    pub current: Option<Address>,
    pub pending: Option<Address>,
    pub effective_at: u64,
}

/// Period budget bounding total approvals per epoch.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpochConfig {
    /// Epoch length in seconds. Epochs start at multiples of this value.
    pub epoch_length: u64,
    /// Maximum total `payout_amount` approved within one epoch.
    pub epoch_budget: i128,
    /// When true, the unused budget of the immediately preceding epoch is
    /// added to the current one (one epoch of carry, never compounding).
    pub rollover: bool,
}

/// An epoch config change waiting for `EPOCH_CONFIG_DELAY`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingEpochConfig {
    pub config: EpochConfig,
    pub effective_at: u64,
}

/// On-chain record of an approved work item.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkItem {
    /// The attester authorized to claim payout for this item.
    pub attester: Address,
    /// The payout amount for this item.
    pub payout_amount: i128,
    /// Ledger timestamp when the item was approved.
    pub approved_at: u64,
    /// Ledger timestamp after which the item can no longer be claimed.
    /// The item is claimable while `now < expires_at`.
    pub expires_at: u64,
}

/// Pre-expiry work-item shape, still stored under `DataKey::WorkItem` for
/// items approved before the upgrade. Read-only.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
struct LegacyWorkItem {
    attester: Address,
    payout_amount: i128,
    approved_at: u64,
}

/// Result of `reconcile`: internal accounting versus custody.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reconciliation {
    /// `total_deposited - total_paid`: what the pool believes it holds.
    pub accounted: i128,
    /// The pool's actual token balance.
    pub actual_balance: i128,
    /// `actual_balance - accounted`. Negative means custody shortfall.
    pub drift: i128,
}

/// A payout-rate schedule entry for (`work_type`, `region_class`).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayoutRate {
    pub amount: i128,
    pub version: u32,
}

/// A timelocked payout-rate change for a schedule cell.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingPayoutRate {
    pub amount: i128,
    pub eta: u64,
}

/// A CHW retention bonus that vests linearly after a cliff.
///
/// `total` is reserved in the pool from creation until it is either claimed
/// or forfeited. The vested amount at time `t` is:
/// - `0` while `t < start + cliff`
/// - `total * (t - start - cliff) / duration` afterwards, capped at `total`
///
/// Integer division floors, so the contract never over-pays; the final
/// claim after `start + cliff + duration` releases any rounding remainder
/// exactly (see `accounting::vested_amount` for the overflow-safe math and
/// the documented maximum grant size of `i128::MAX`).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VestingGrant {
    /// The attester entitled to the vested funds.
    pub attester: Address,
    /// Total amount reserved for this grant. Must satisfy `total <= i128::MAX`
    /// (the documented maximum supported grant size).
    pub total: i128,
    /// Ledger timestamp at which the schedule starts.
    pub start: u64,
    /// Seconds after `start` before any amount vests. `cliff <= duration`.
    pub cliff: u64,
    /// Seconds of linear vesting after the cliff. Must be positive.
    pub duration: u64,
    /// Cumulative amount already paid out.
    pub claimed: i128,
    /// Set when the grant was forfeited; the unvested remainder returned
    /// to the pool. A forfeited grant can never be claimed again.
    pub forfeited_at: Option<u64>,
}

// ──────────────────────────── Events ────────────────────────────

#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferred {
    #[topic]
    pub previous_admin: Address,
    #[topic]
    pub new_admin: Address,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Initialized {
    #[topic]
    pub admin: Address,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PoolFunded {
    #[topic]
    pub funder: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PoolWithdrawn {
    #[topic]
    pub to: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct BalanceMismatch {
    #[topic]
    pub context: Symbol,
    pub expected: i128,
    pub observed: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct DriftResolved {
    #[topic]
    pub by: Address,
    pub drift: i128,
}

/// Published by `resolve_drift` when the accepted drift was negative,
/// i.e. custody decreased without a pool operation (issuer clawback).
#[contractevent]
#[derive(Clone, Debug)]
pub struct ClawbackObserved {
    #[topic]
    pub by: Address,
    pub drift: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct WorkItemApproved {
    #[topic]
    pub work_item_id: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub payout_amount: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutRateProposed {
    #[topic]
    pub work_type: u32,
    #[topic]
    pub region_class: u32,
    pub amount: i128,
    pub eta: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutRateApplied {
    #[topic]
    pub work_type: u32,
    #[topic]
    pub region_class: u32,
    pub amount: i128,
    pub version: u32,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutClaimed {
    #[topic]
    pub work_item_id: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub recipient: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutAddressScheduled {
    #[topic]
    pub attester: Address,
    pub recipient: Address,
    pub effective_at: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationRegistryRepointed {
    #[topic]
    pub previous: Option<Address>,
    #[topic]
    pub new: Address,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct EpochConfigProposed {
    pub epoch_length: u64,
    pub epoch_budget: i128,
    pub rollover: bool,
    pub effective_at: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct EpochConfigApplied {
    pub epoch_length: u64,
    pub epoch_budget: i128,
    pub rollover: bool,
    /// First epoch boundary at which the applied config governs (#846).
    pub effective_from: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRegistryRepointed {
    #[topic]
    pub previous: Address,
    #[topic]
    pub new: Address,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct VestingGrantCreated {
    #[topic]
    pub grant_id: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub total: i128,
    pub start: u64,
    pub cliff: u64,
    pub duration: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct VestingClaimed {
    #[topic]
    pub grant_id: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub recipient: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct VestingForfeited {
    #[topic]
    pub grant_id: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub returned: i128,
    pub by: Address,
}

/// Published when a claim is parked because its backing attestation record
/// is disputed (#849). Cleared implicitly when the dispute clears.
#[contractevent]
#[derive(Clone, Debug)]
pub struct WorkItemHeld {
    #[topic]
    pub work_item_id: BytesN<32>,
    #[topic]
    pub record_hash: BytesN<32>,
}

/// Published when a previously held payout resumes because the dispute
/// covering its record hash cleared (#849).
#[contractevent]
#[derive(Clone, Debug)]
pub struct WorkItemHeldReleased {
    #[topic]
    pub work_item_id: BytesN<32>,
    #[topic]
    pub record_hash: BytesN<32>,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Paused {
    #[topic]
    pub by: Address,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Unpaused {
    #[topic]
    pub by: Address,
}

// ──────────────────────────── Errors ────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// The contract has not been initialized yet.
    NotInitialized = 1,
    /// The contract is already initialized; double-initialization is rejected.
    AlreadyInitialized = 2,
    /// No admin transfer is pending.
    NoPendingTransfer = 3,
    /// The contract is paused; state-changing calls are rejected until
    /// an admin calls `unpause`.
    ContractPaused = 4,
    /// The configured attester-registry address is invalid or unreachable.
    InvalidRegistryWiring = 5,
    /// The configured token address is invalid or unreachable.
    InvalidToken = 6,
    /// The pool does not hold enough tokens to cover the requested payout.
    InsufficientPoolBalance = 7,
    /// This work item has already been approved.
    WorkItemAlreadyApproved = 8,
    /// This work item has not been approved by the approver.
    WorkItemNotApproved = 9,
    /// This work item has already been claimed (replay protection).
    WorkItemAlreadyClaimed = 10,
    /// The claiming attester is not currently allowlisted.
    AttesterNotAllowlisted = 11,
    /// The payout would exceed the per-attester cumulative claim cap.
    AttesterClaimCapExceeded = 12,
    /// The payout would exceed the per-claim cap.
    PayoutCapExceeded = 13,
    /// The token transfer call returned an error.
    TransferFailed = 14,
    /// A non-positive amount was provided where a positive amount is required.
    NonPositiveAmount = 15,
    /// A cumulative counter update would overflow or underflow `i128`.
    ArithmeticOverflow = 16,
    /// The work item's approval has expired; it can only be swept.
    WorkItemExpired = 17,
    /// `sweep_expired` was called on a work item that has not expired yet.
    WorkItemNotExpired = 18,
    /// The work item was cancelled; it cannot be claimed or re-approved.
    WorkItemCancelled = 19,
    /// The requested approval TTL is zero or exceeds the configured maximum.
    InvalidApprovalTtl = 20,
    /// The caller is neither the approver nor the admin.
    Unauthorized = 21,
    /// The pool's token balance diverged from internal accounting; claims
    /// are blocked until the admin calls `resolve_drift`.
    ReconciliationRequired = 22,
    /// A token transfer moved a different amount than requested.
    TokenBalanceMismatch = 23,
    /// The vesting grant does not exist.
    VestingGrantNotFound = 24,
    /// The vesting grant has already been forfeited.
    VestingGrantForfeited = 27,
    /// Nothing has vested yet, or the vested amount was already claimed.
    NothingToClaim = 26,
    /// The vesting schedule is invalid (zero duration, a cliff longer than
    /// the duration, or a start in the past).
    InvalidVestingSchedule = 28,
    /// The attester has no active (unrevoked, unwithdrawn) attestation for
    /// the record hash backing the work item.
    AttestationNotActive = 35,
    /// The approval would exceed the epoch-budget cap in force.
    EpochBudgetExceeded = 36,
    /// Epoch length or budget is invalid (zero / negative).
    InvalidEpochConfig = 37,
    /// No pending epoch configuration exists.
    NoPendingEpochConfig = 38,
    /// The admin delay for the pending change has not elapsed.
    DelayNotElapsed = 39,
    /// The batch is empty or larger than `MAX_BATCH_APPROVALS`.
    BatchSizeInvalid = 40,
    /// The same work item appears twice in one batch.
    DuplicateWorkItemInBatch = 41,
    /// No payout-rate entry exists for the requested schedule cell.
    ScheduleEntryNotFound = 42,
    /// No pending payout-rate change exists for the schedule cell.
    NoPendingScheduleChange = 43,
    /// The payout-rate timelock has not elapsed yet.
    TimelockNotElapsed = 44,
    /// The attester is allowlisted but currently ineligible for payouts
    /// (probation).
    PayoutNotEligible = 45,
    /// `touch` was called within `TOUCH_MIN_INTERVAL` of the previous call.
    TouchTooSoon = 46,
    /// A cross-contract dependency trapped or returned an unexpected type.
    DependencyError = 47,
    /// The work item was approved for an attester key that has since been
    /// rotated away; re-approve it under the successor key via
    /// `reapprove_rotated_work_item`.
    WorkItemAttesterRotated = 48,
    /// The payout recipient cannot currently receive the pool token
    /// (revoked trustline authorization) (#847).
    RecipientCannotReceive = 33,
    /// The payout is held pending dispute resolution over its backing
    /// attestation (#849).
    WorkItemHeld = 34,
    /// An input exceeded its documented maximum length (#681).
    InputTooLong = 30,
    /// An input contained characters outside its permitted charset (#681).
    InvalidInputCharset = 31,
}

// ──────────────────────────── Contract ────────────────────────────

/// Version of the public contract interface (functions, errors, types).
/// Bumped for the epoch-boundary views, the attestation-linked claim gate,
/// the SEP-41 claim hardening and the vesting API rename.
pub const INTERFACE_VERSION: u32 = 2;

// Source-provenance metadata (SEP-46 `contractmetav0`); policy in
// docs/stability-policy.md, enforced by scripts/check_wasm_meta.py.
soroban_sdk::contractmeta!(
    key = "source_repo",
    val = "github:Lafiya-xyz/Lafiya-contract"
);
soroban_sdk::contractmeta!(key = "home_domain", val = "lafiya-xyz.github.io");
soroban_sdk::contractmeta!(key = "crate_name", val = env!("CARGO_PKG_NAME"));
soroban_sdk::contractmeta!(key = "crate_version", val = env!("CARGO_PKG_VERSION"));
soroban_sdk::contractmeta!(key = "source_rev", val = env!("LAFIYA_GIT_COMMIT"));
soroban_sdk::contractmeta!(key = "interface_version", val = "2");

#[contract]
pub struct IncentivePool;

#[contractimpl]
impl IncentivePool {
    /// Initialize the pool. Sets the admin, approver, token contract,
    /// attester-registry contract, and default caps. Can only be called once.
    ///
    /// The caller must authorize as `admin`. Best-effort interface checks are
    /// performed against both `attester_registry` and `token`.
    pub fn initialize(
        env: Env,
        admin: Address,
        approver: Address,
        token: Address,
        attester_registry: Address,
        max_per_claim: i128,
        max_per_attester: i128,
    ) -> Result<(), Error> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(Error::AlreadyInitialized);
        }
        admin.require_auth();

        // Best-effort sanity check: verify attester_registry implements
        // the is_attester interface.
        let registry = AttesterRegistryClient::new(&env, &attester_registry);
        let throwaway = env.current_contract_address();
        if registry.try_is_attester(&throwaway).is_err() {
            return Err(Error::InvalidRegistryWiring);
        }

        // Best-effort sanity check: verify token implements the token
        // interface by calling balance with the contract address.
        let token_client = token::Client::new(&env, &token);
        let self_addr = env.current_contract_address();
        if token_client.try_balance(&self_addr).is_err() {
            return Err(Error::InvalidToken);
        }

        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Approver, &approver);
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage()
            .instance()
            .set(&DataKey::AttesterRegistry, &attester_registry);
        env.storage()
            .instance()
            .set(&DataKey::MaxPerClaim, &max_per_claim);
        env.storage()
            .persistent()
            .set(&DataKey::MaxPerAttester, &max_per_attester);
        env.storage()
            .persistent()
            .set(&DataKey::TotalDeposited, &0_i128);
        env.storage().persistent().set(&DataKey::TotalPaid, &0_i128);
        env.storage()
            .persistent()
            .set(&DataKey::TotalReserved, &0_i128);
        env.storage()
            .persistent()
            .set(&DataKey::VestingReserved, &0_i128);
        env.storage()
            .persistent()
            .set(&DataKey::ItemReserved, &0_i128);
        env.storage()
            .instance()
            .set(&DataKey::SchemaVersion, &SCHEMA_VERSION);

        Initialized { admin }.publish(&env);
        Ok(())
    }

    // ── Configuration getters ──

    /// Return the current admin address.
    pub fn get_admin(env: Env) -> Result<Address, Error> {
        Self::admin(&env)
    }

    /// Return the current approver address.
    pub fn get_approver(env: Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Approver)
            .ok_or(Error::NotInitialized)
    }

    /// Return the configured token contract address.
    pub fn get_token(env: Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)
    }

    /// Return the configured attester-registry contract address.
    pub fn get_attester_registry(env: Env) -> Result<Address, Error> {
        Self::attester_registry(&env)
    }

    /// Return the per-claim payout cap.
    pub fn get_max_per_claim(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::MaxPerClaim)
            .unwrap_or(i128::MAX)
    }

    /// Return the per-attester cumulative claim cap.
    pub fn get_max_per_attester(env: Env) -> i128 {
        Self::max_per_attester(&env)
    }

    /// Return the cumulative amount deposited into the pool.
    pub fn get_total_deposited(env: Env) -> i128 {
        Self::total_deposited(&env)
    }

    /// Return the cumulative amount paid out from the pool.
    pub fn get_total_paid(env: Env) -> i128 {
        Self::total_paid(&env)
    }

    /// Return the total reserved for unclaimed work items and live vesting
    /// grants.
    pub fn get_total_reserved(env: Env) -> i128 {
        Self::total_reserved(&env)
    }

    /// Return the reserved amount backing live vesting grants only.
    pub fn get_reserved_vesting(env: Env) -> i128 {
        Self::vesting_reserved(&env)
    }

    /// Alias of [`Self::get_reserved_vesting`], used by the stateful and
    /// fuzz property harnesses.
    pub fn get_total_vesting_reserved(env: Env) -> i128 {
        Self::vesting_reserved(&env)
    }

    /// Alias of [`Self::get_reserved_vesting`]: the pool's reserved payout
    /// liabilities (unvested and vested-but-unclaimed grant amounts).
    pub fn get_reserved_liabilities(env: Env) -> i128 {
        Self::vesting_reserved(&env)
    }

    /// Whether a work item has been approved.
    pub fn is_work_item_approved(env: Env, work_item_id: BytesN<32>) -> bool {
        Self::has_work_item(&env, &work_item_id)
    }

    /// Whether a work item has been claimed.
    pub fn is_work_item_claimed(env: Env, work_item_id: BytesN<32>) -> bool {
        Self::is_claimed(&env, &work_item_id)
    }

    /// Whether a work item's payout is currently held pending dispute
    /// resolution (#849).
    pub fn is_work_item_held(env: Env, work_item_id: BytesN<32>) -> bool {
        Self::is_held(&env, &work_item_id)
    }

    /// The attestation record hash backing a work item, when the item was
    /// approved through the attestation-linked path (#849).
    pub fn get_work_item_record_hash(env: Env, work_item_id: BytesN<32>) -> Option<BytesN<32>> {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemRecordHash(work_item_id))
    }

    /// Return the work item details, if approved. Legacy items report
    /// `expires_at = approved_at + DEFAULT_APPROVAL_TTL_SECS`.
    pub fn get_work_item(env: Env, work_item_id: BytesN<32>) -> Option<WorkItem> {
        Self::load_work_item(&env, &work_item_id).ok()
    }

    /// Return the cumulative amount claimed by an attester.
    pub fn get_attester_total_claimed(env: Env, attester: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::AttesterTotalClaimed(attester))
            .unwrap_or(0)
    }

    // ── Admin: two-step transfer ──

    /// Propose a new admin address. Requires admin auth.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        let current_admin = Self::admin(&env)?;
        current_admin.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::PendingAdmin, &new_admin);
        Ok(())
    }

    /// Accept the proposed admin transfer. Requires pending-admin auth.
    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let previous_admin = Self::admin(&env)?;
        let pending_admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingAdmin)
            .ok_or(Error::NoPendingTransfer)?;

        pending_admin.require_auth();

        env.storage()
            .instance()
            .set(&DataKey::Admin, &pending_admin);
        env.storage().instance().remove(&DataKey::PendingAdmin);

        AdminTransferred {
            previous_admin,
            new_admin: pending_admin,
        }
        .publish(&env);

        Ok(())
    }

    // ── Admin: approver management ──

    /// Set the approver address authorized to approve work items.
    /// Requires admin auth.
    pub fn set_approver(env: Env, new_approver: Address) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::Approver, &new_approver);
        Ok(())
    }

    // ── Admin: registry repointing ──

    /// Change the attester-registry contract. Requires admin auth.
    pub fn set_attester_registry(env: Env, new_registry: Address) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();

        let previous = Self::attester_registry(&env)?;

        env.storage()
            .instance()
            .set(&DataKey::AttesterRegistry, &new_registry);

        AttesterRegistryRepointed {
            previous,
            new: new_registry,
        }
        .publish(&env);

        Ok(())
    }

    /// Set or repoint the attestation-registry used as proof of work (#849).
    /// Requires admin auth. Passing `None` decouples the pool from the
    /// attestation registry; approvals and claims then skip the attestation
    /// gate.
    pub fn set_attestation_registry(env: Env, new_registry: Option<Address>) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        if let Some(registry) = new_registry.clone() {
            if registry == env.current_contract_address() {
                return Err(Error::InvalidRegistryWiring);
            }
        }
        let previous: Option<Address> = env.storage().instance().get(&DataKey::AttestationRegistry);
        match new_registry.clone() {
            Some(registry) => env
                .storage()
                .instance()
                .set(&DataKey::AttestationRegistry, &registry),
            None => env
                .storage()
                .instance()
                .remove(&DataKey::AttestationRegistry),
        }
        AttestationRegistryRepointed {
            previous,
            new: new_registry.unwrap_or_else(|| env.current_contract_address()),
        }
        .publish(&env);
        Ok(())
    }

    /// The configured attestation-registry, if the pool is attestation-linked.
    pub fn get_attestation_registry(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::AttestationRegistry)
    }

    // ── Admin: cap configuration ──

    /// Set the per-claim payout cap. Requires admin auth.
    pub fn set_max_per_claim(env: Env, max: i128) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::MaxPerClaim, &max);
        Ok(())
    }

    /// Set the per-attester cumulative claim cap. Requires admin auth.
    /// Stored persistently so `claim` never reads the shared instance entry.
    pub fn set_max_per_attester(env: Env, max: i128) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        env.storage()
            .persistent()
            .set(&DataKey::MaxPerAttester, &max);
        Self::bump_persistent(&env, &DataKey::MaxPerAttester);
        Ok(())
    }

    // ── Admin: fund / withdraw ──

    /// Deposit `amount` tokens from the caller into the pool.
    /// Requires admin auth.
    ///
    /// Only the observed change in the pool's token balance is credited, so
    /// fee-on-transfer tokens cannot inflate `TotalDeposited`. If the
    /// observed delta differs from `amount`, a `BalanceMismatch` event is
    /// emitted and `claim` is blocked until the admin calls `resolve_drift`.
    pub fn fund(env: Env, amount: i128) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();
        Self::require_not_paused(&env)?;

        if amount <= 0 {
            return Err(Error::NonPositiveAmount);
        }

        let token_addr = Self::token(&env)?;
        let pool_addr = env.current_contract_address();
        let token_client = token::Client::new(&env, &token_addr);

        let before = token_client.balance(&pool_addr);
        token_client.transfer(&admin, &pool_addr, &amount);
        let after = token_client.balance(&pool_addr);
        let received = after
            .checked_sub(before)
            .ok_or(Error::ArithmeticOverflow)?;
        if received <= 0 {
            return Err(Error::TokenBalanceMismatch);
        }
        if received != amount {
            env.storage().instance().set(&DataKey::DriftDetected, &true);
            BalanceMismatch {
                context: Symbol::new(&env, "fund"),
                expected: amount,
                observed: received,
            }
            .publish(&env);
        }

        let deposited = Self::total_deposited(&env)
            .checked_add(received)
            .ok_or(Error::ArithmeticOverflow)?;
        env.storage()
            .persistent()
            .set(&DataKey::TotalDeposited, &deposited);
        Self::bump_persistent(&env, &DataKey::TotalDeposited);
        Self::bump_instance(&env);

        PoolFunded {
            funder: admin,
            amount: received,
        }
        .publish(&env);

        Ok(())
    }

    /// Withdraw `amount` tokens from the pool to `to`. Requires admin auth.
    /// This is the recovery mechanism for excess or misallocated funds.
    /// Reserved liabilities (open work items and unclaimed vesting grants)
    /// are excluded from the withdrawable balance.
    pub fn withdraw(env: Env, to: Address, amount: i128) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;

        if amount <= 0 {
            return Err(Error::NonPositiveAmount);
        }

        let total_paid = Self::total_paid(&env);
        let available = Self::total_deposited(&env)
            .checked_sub(total_paid)
            .ok_or(Error::ArithmeticOverflow)?
            .checked_sub(Self::total_reserved(&env))
            .ok_or(Error::ArithmeticOverflow)?;
        if amount > available {
            return Err(Error::InsufficientPoolBalance);
        }

        let token_addr = Self::token(&env)?;
        let pool_addr = env.current_contract_address();
        let token_client = token::Client::new(&env, &token_addr);

        token_client.transfer(&pool_addr, &to, &amount);

        // Withdrawn funds leave the pool, so count them against the
        // deposited balance; otherwise `claim` would believe they are still
        // available and fail at the token transfer.
        let new_paid = total_paid
            .checked_add(amount)
            .ok_or(Error::ArithmeticOverflow)?;
        env.storage()
            .persistent()
            .set(&DataKey::TotalPaid, &new_paid);
        Self::bump_persistent(&env, &DataKey::TotalPaid);
        Self::bump_instance(&env);

        PoolWithdrawn { to, amount }.publish(&env);

        Ok(())
    }

    // ── Admin: reconciliation ──

    /// Compare internal accounting with the pool's actual token balance.
    pub fn reconcile(env: Env) -> Result<Reconciliation, Error> {
        Self::reconciliation(&env)
    }

    /// Whether a balance mismatch is blocking `claim`.
    pub fn is_drift_detected(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::DriftDetected)
            .unwrap_or(false)
    }

    /// Read-only self-diagnostic: check the pool's solvency and accounting
    /// invariants and return a shared `InvariantReport`.
    ///
    /// Checks, in order:
    /// - `token.balance >= vesting_reserved` (custody covers grant reserves)
    /// - `total_paid <= total_deposited` (accounting never over-pays)
    /// - `epoch_approved <= epoch_cap` for the current epoch
    /// - `schedule_version` monotonicity (never below the last applied one)
    /// - pause and role consistency (admin/approver/token/registry present)
    ///
    /// Never mutates state and performs a bounded number of reads: the
    /// instance entries plus one token balance call.
    pub fn check_invariants(env: Env) -> InvariantReport {
        let mut report = InvariantReport::with_env(&env);

        // Solvency: custody must cover outstanding vesting reserves.
        let reserved = Self::vesting_reserved(&env);
        let balance = match Self::token(&env) {
            Ok(token_addr) => {
                token::Client::new(&env, &token_addr).balance(&env.current_contract_address())
            }
            Err(_) => 0,
        };
        if balance < reserved {
            report.push(InvariantViolation::Insolvent);
        }

        // Accounting: payouts can never exceed deposits.
        let deposited = Self::total_deposited(&env);
        let paid = Self::total_paid(&env);
        if paid > deposited {
            report.push(InvariantViolation::PaidExceedsDeposited);
        }

        // Epoch budget: approvals in the current epoch stay within the cap
        // in force for that epoch (#846).
        if let Some(epoch) = EpochState::load(&env) {
            if epoch.approved > epoch.available {
                report.push(InvariantViolation::EpochCapExceeded);
            }
        }

        // Schedule version monotonicity: the stored version must never be
        // below the highest version recorded on an applied schedule entry.
        let version = Self::get_schedule_version(env.clone());
        let high_water: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ScheduleVersionHighWater)
            .unwrap_or(0);
        if version < high_water {
            report.push(InvariantViolation::ScheduleVersionRegressed);
        }

        // Pause and role consistency: required roles must be configured.
        if Self::admin(&env).is_err() {
            report.push(InvariantViolation::RoleInconsistent);
        }
        if Self::approver(&env).is_err() {
            report.push(InvariantViolation::RoleInconsistent);
        }
        if Self::token(&env).is_err() {
            report.push(InvariantViolation::RoleInconsistent);
        }
        if Self::attester_registry(&env).is_err() {
            report.push(InvariantViolation::RoleInconsistent);
        }
        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused && Self::admin(&env).is_err() {
            report.push(InvariantViolation::PauseStateInconsistent);
        }

        report
    }

    /// Accept the observed token balance as the new accounting baseline and
    /// unblock `claim`. Positive drift (e.g. a direct transfer) is credited
    /// as a deposit; negative drift (e.g. clawback) is debited and reported
    /// through a `ClawbackObserved` event before the `DriftResolved` one.
    /// Requires admin auth. Fails if the debit would make `total_paid`
    /// exceed `total_deposited`.
    pub fn resolve_drift(env: Env) -> Result<Reconciliation, Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();

        let rec = Self::reconciliation(&env)?;
        let deposited = Self::total_deposited(&env)
            .checked_add(rec.drift)
            .ok_or(Error::ArithmeticOverflow)?;
        if deposited < Self::total_paid(&env) {
            return Err(Error::InsufficientPoolBalance);
        }
        env.storage()
            .persistent()
            .set(&DataKey::TotalDeposited, &deposited);
        Self::bump_persistent(&env, &DataKey::TotalDeposited);
        env.storage()
            .instance()
            .set(&DataKey::DriftDetected, &false);

        if rec.drift < 0 {
            ClawbackObserved {
                by: admin.clone(),
                drift: rec.drift,
            }
            .publish(&env);
        }
        DriftResolved {
            by: admin,
            drift: rec.drift,
        }
        .publish(&env);

        Ok(rec)
    }

    // ── Admin: approval TTL configuration ──

    /// Return `(default_ttl_secs, max_ttl_secs)` for work-item approvals.
    pub fn get_approval_ttl(env: Env) -> (u64, u64) {
        (Self::default_ttl(&env), Self::max_ttl(&env))
    }

    /// Set the default and maximum approval TTL in seconds. Requires admin
    /// auth. Both must be positive and `default_ttl <= max_ttl`. Applies to
    /// new approvals only; existing items keep their `expires_at`.
    pub fn set_approval_ttl(env: Env, default_ttl: u64, max_ttl: u64) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        if default_ttl == 0 || default_ttl > max_ttl {
            return Err(Error::InvalidApprovalTtl);
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultApprovalTtl, &default_ttl);
        env.storage()
            .instance()
            .set(&DataKey::MaxApprovalTtl, &max_ttl);
        Ok(())
    }

    // ── Approver: approve work items ──

    /// Derive the work-item id for an attestation:
    /// `sha256("LAFIYA-WORK-ITEM-v1" || record_hash || attester.to_xdr())`.
    /// One attestation (record hash + attester) maps to exactly one work
    /// item, so an attestation can back at most one payout.
    pub fn derive_work_item_id(env: Env, record_hash: BytesN<32>, attester: Address) -> BytesN<32> {
        let mut preimage = Bytes::from_slice(&env, WORK_ITEM_DOMAIN);
        preimage.append(&Bytes::from(record_hash));
        preimage.append(&Bytes::from(attester.to_xdr(&env)));
        env.crypto().sha256(&preimage).into()
    }

    /// Approve `work_item_id` for `attester` with an explicit payout amount.
    ///
    /// Override path for exceptional cases (see
    /// `docs/specs/incentive-pool-payout-schedule.md`): requires approver
    /// **and** admin auth, records schedule version `0`, and does not link
    /// the item to an attestation record hash.
    pub fn approve_work_item(
        env: Env,
        work_item_id: BytesN<32>,
        attester: Address,
        payout_amount: i128,
    ) -> Result<(), Error> {
        Self::approver(&env)?.require_auth();
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;

        let mut ctx = ApprovalCtx::load(&env)?;
        Self::approve_core(
            &env,
            &mut ctx,
            &work_item_id,
            &attester,
            payout_amount,
            0,
            None,
        )?;
        ctx.commit(&env);
        Ok(())
    }

    /// Like [`Self::approve_work_item`], carrying an optional metadata blob
    /// bounded by [`MAX_METADATA_BYTES`] and restricted to printable ASCII
    /// (#681).
    pub fn approve_work_item_with_metadata(
        env: Env,
        work_item_id: BytesN<32>,
        attester: Address,
        payout_amount: i128,
        metadata: Bytes,
    ) -> Result<(), Error> {
        if metadata.len() > MAX_METADATA_BYTES {
            return Err(Error::InputTooLong);
        }
        for byte in metadata.iter() {
            if !(0x20..=0x7e).contains(&byte) {
                return Err(Error::InvalidInputCharset);
            }
        }
        Self::approve_work_item(env, work_item_id, attester, payout_amount)
    }

    /// Approve the work item backed by `attester`'s active attestation of
    /// `record_hash` (#849). Requires the approver's auth. The attestation
    /// must be active in the attestation-registry when one is configured.
    /// Returns the derived work-item id; the id-to-record-hash link is
    /// stored so `claim` re-checks the attestation at payout time.
    pub fn approve_attested_work_item(
        env: Env,
        record_hash: BytesN<32>,
        attester: Address,
        payout_amount: i128,
    ) -> Result<BytesN<32>, Error> {
        Self::approver(&env)?.require_auth();
        Self::require_not_paused(&env)?;

        let mut ctx = ApprovalCtx::load(&env)?;
        let id = Self::derive_work_item_id(env.clone(), record_hash.clone(), attester.clone());
        Self::approve_core(
            &env,
            &mut ctx,
            &id,
            &attester,
            payout_amount,
            0,
            Some(record_hash),
        )?;
        ctx.commit(&env);
        Ok(id)
    }

    /// Approve up to `MAX_BATCH_APPROVALS` attestation-backed work items in
    /// one transaction. All-or-nothing: the first invalid entry aborts the
    /// whole batch with contract error
    /// `BATCH_ERROR_BASE + index * 100 + inner_code`. The approver is
    /// authorized once and each distinct attester is looked up in the
    /// attester-registry once. One `WorkItemApproved` event is emitted per
    /// item. Items are charged against the epoch budget cumulatively, in
    /// order.
    pub fn approve_work_items(
        env: Env,
        items: Vec<ApprovalInput>,
    ) -> Result<Vec<BytesN<32>>, soroban_sdk::Error> {
        Self::approver(&env)?.require_auth();
        Self::require_not_paused(&env)?;

        let len = items.len();
        if len == 0 || len > MAX_BATCH_APPROVALS as usize {
            return Err(Error::BatchSizeInvalid.into());
        }

        let mut ctx = match ApprovalCtx::load(&env) {
            Ok(ctx) => ctx,
            Err(e) => return Err(e.into()),
        };
        let mut seen: Map<BytesN<32>, ()> = Map::new(&env);
        let mut ids = Vec::new(&env);
        for (index, item) in items.iter().enumerate() {
            let fail = |e: Error| {
                soroban_sdk::Error::from_contract_error(
                    BATCH_ERROR_BASE + (index as u32) * 100 + e as u32,
                )
            };
            let id = Self::derive_work_item_id(
                env.clone(),
                item.record_hash.clone(),
                item.attester.clone(),
            );
            if seen.contains_key(id.clone()) {
                return Err(fail(Error::DuplicateWorkItemInBatch));
            }
            seen.set(id.clone(), ());
            Self::approve_core(
                &env,
                &mut ctx,
                &id,
                &item.attester,
                item.payout_amount,
                0,
                Some(item.record_hash.clone()),
            )
            .map_err(fail)?;
            ids.push_back(id);
        }
        ctx.commit(&env);
        Ok(ids)
    }

    /// Approve a work item priced from the payout schedule entry for
    /// (`work_type`, `region_class`). Requires the approver's auth. The
    /// schedule version used is recorded against the work item.
    pub fn approve_scheduled_work_item(
        env: Env,
        work_item_id: BytesN<32>,
        attester: Address,
        work_type: u32,
        region_class: u32,
    ) -> Result<(), Error> {
        Self::approver(&env)?.require_auth();
        Self::require_not_paused(&env)?;
        let rate = Self::get_payout_rate(env.clone(), work_type, region_class)
            .ok_or(Error::ScheduleEntryNotFound)?;
        let mut ctx = ApprovalCtx::load(&env)?;
        Self::approve_core(
            &env,
            &mut ctx,
            &work_item_id,
            &attester,
            rate.amount,
            rate.version,
            None,
        )?;
        ctx.commit(&env);
        Ok(())
    }

    /// Schedule version used to price a work item (`0` = override path or
    /// approved before the schedule existed).
    pub fn get_work_item_schedule_version(env: Env, work_item_id: BytesN<32>) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemScheduleVersion(work_item_id))
            .unwrap_or(0)
    }

    /// Re-point an approved-but-unclaimed work item at a rotated successor
    /// key (issue #675). Requires the approver's auth; the successor must be
    /// allowlisted. Emits a fresh `WorkItemApproved` event.
    pub fn reapprove_rotated_work_item(
        env: Env,
        work_item_id: BytesN<32>,
        successor: Address,
    ) -> Result<(), Error> {
        Self::approver(&env)?.require_auth();
        Self::require_not_paused(&env)?;

        let mut item = Self::open_work_item(&env, &work_item_id)?;
        let registry = AttesterRegistryClient::new(&env, &Self::attester_registry(&env)?);
        if !registry.is_attester(&successor) {
            return Err(Error::WorkItemAttesterRotated);
        }
        item.attester = successor.clone();
        env.storage()
            .persistent()
            .set(&DataKey::WorkItemV2(work_item_id.clone()), &item);
        Self::bump_persistent(&env, &DataKey::WorkItemV2(work_item_id.clone()));

        WorkItemApproved {
            work_item_id,
            attester: successor,
            payout_amount: item.payout_amount,
        }
        .publish(&env);
        Ok(())
    }

    // ── Admin: payout schedule (timelocked) ──

    /// Propose a payout amount for (`work_type`, `region_class`). Takes
    /// effect only after `SCHEDULE_TIMELOCK_SECS` via `apply_payout_rate`.
    /// Requires admin auth. Emits `PayoutRateProposed`.
    pub fn propose_payout_rate(
        env: Env,
        work_type: u32,
        region_class: u32,
        amount: i128,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        if amount <= 0 {
            return Err(Error::NonPositiveAmount);
        }
        let eta = env.ledger().timestamp() + SCHEDULE_TIMELOCK_SECS;
        env.storage().persistent().set(
            &DataKey::PendingPayoutRate(work_type, region_class),
            &PendingPayoutRate { amount, eta },
        );
        PayoutRateProposed {
            work_type,
            region_class,
            amount,
            eta,
        }
        .publish(&env);
        Ok(())
    }

    /// Apply a pending payout-schedule change once its timelock elapsed.
    /// Callable by anyone. Bumps the schedule version and emits
    /// `PayoutRateApplied`.
    pub fn apply_payout_rate(env: Env, work_type: u32, region_class: u32) -> Result<u32, Error> {
        let key = DataKey::PendingPayoutRate(work_type, region_class);
        let pending: PendingPayoutRate = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::NoPendingScheduleChange)?;
        if env.ledger().timestamp() < pending.eta {
            return Err(Error::TimelockNotElapsed);
        }
        let version = Self::get_schedule_version(env.clone())
            .checked_add(1)
            .ok_or(Error::ArithmeticOverflow)?;
        env.storage()
            .instance()
            .set(&DataKey::ScheduleVersion, &version);
        let high_water: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ScheduleVersionHighWater)
            .unwrap_or(0);
        if version > high_water {
            env.storage()
                .instance()
                .set(&DataKey::ScheduleVersionHighWater, &version);
        }
        env.storage().persistent().remove(&key);
        env.storage().persistent().set(
            &DataKey::PayoutRate(work_type, region_class),
            &PayoutRate {
                amount: pending.amount,
                version,
            },
        );
        Self::bump_persistent(&env, &DataKey::PayoutRate(work_type, region_class));
        PayoutRateApplied {
            work_type,
            region_class,
            amount: pending.amount,
            version,
        }
        .publish(&env);
        Ok(version)
    }

    /// Active schedule entry for (`work_type`, `region_class`), if any.
    pub fn get_payout_rate(env: Env, work_type: u32, region_class: u32) -> Option<PayoutRate> {
        env.storage()
            .persistent()
            .get(&DataKey::PayoutRate(work_type, region_class))
    }

    /// Pending (timelocked) schedule change for the pair, if any.
    pub fn get_pending_payout_rate(
        env: Env,
        work_type: u32,
        region_class: u32,
    ) -> Option<PendingPayoutRate> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingPayoutRate(work_type, region_class))
    }

    /// Current payout-schedule version (`0` before any change is applied).
    pub fn get_schedule_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ScheduleVersion)
            .unwrap_or(0)
    }

    // ── Admin: epoch budgets (boundary-effective, #846) ──

    /// Propose a new epoch budget. Takes effect via `apply_epoch_config`
    /// once `EPOCH_CONFIG_DELAY` has elapsed, and only at the next epoch
    /// boundary after that. Requires admin auth.
    pub fn propose_epoch_config(
        env: Env,
        epoch_length: u64,
        epoch_budget: i128,
        rollover: bool,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        if epoch_length == 0 || epoch_budget < 0 {
            return Err(Error::InvalidEpochConfig);
        }
        let effective_at = env.ledger().timestamp() + EPOCH_CONFIG_DELAY.get();
        let pending = PendingEpochConfig {
            config: EpochConfig {
                epoch_length,
                epoch_budget,
                rollover,
            },
            effective_at,
        };
        env.storage()
            .instance()
            .set(&DataKey::PendingEpochConfig, &pending);
        EpochConfigProposed {
            epoch_length,
            epoch_budget,
            rollover,
            effective_at,
        }
        .publish(&env);
        Ok(())
    }

    /// Apply the pending epoch budget after its delay. Requires admin auth.
    ///
    /// #846 semantics: the applied config governs only epochs that *start*
    /// at or after the next epoch boundary computed from the superseded
    /// config's `epoch_length`. The epoch currently in flight keeps being
    /// measured and capped by the superseded config for its entire length,
    /// so no propose/apply/approve interleaving can push approvals past the
    /// per-epoch cap that was in force when the epoch began.
    pub fn apply_epoch_config(env: Env) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        let pending: PendingEpochConfig = env
            .storage()
            .instance()
            .get(&DataKey::PendingEpochConfig)
            .ok_or(Error::NoPendingEpochConfig)?;
        let now = env.ledger().timestamp();
        if now < pending.effective_at {
            return Err(Error::DelayNotElapsed);
        }
        let previous = Self::epoch_config_in_force(&env, now);
        let boundary = match previous {
            None => now,
            Some(prev) => {
                let length = prev.epoch_length;
                (now / length + 1) * length
            }
        };
        let c = pending.config;
        env.storage()
            .instance()
            .set(&DataKey::EpochConfigPrev, &previous);
        env.storage()
            .instance()
            .set(&DataKey::EpochConfigBoundary, &boundary);
        env.storage().instance().set(&DataKey::EpochConfig, &c);
        env.storage()
            .instance()
            .remove(&DataKey::PendingEpochConfig);
        EpochConfigApplied {
            epoch_length: c.epoch_length,
            epoch_budget: c.epoch_budget,
            rollover: c.rollover,
            effective_from: boundary,
        }
        .publish(&env);
        Ok(())
    }

    /// The active epoch budget configuration.
    pub fn get_epoch_config(env: Env) -> Option<EpochConfig> {
        env.storage().instance().get(&DataKey::EpochConfig)
    }

    /// The pending (delay-eligible) epoch configuration, if any.
    pub fn get_pending_epoch_config(env: Env) -> Option<PendingEpochConfig> {
        env.storage().instance().get(&DataKey::PendingEpochConfig)
    }

    /// The epoch configuration that governs the epoch starting at
    /// `epoch_start` (#846): the active config for epochs at or after the
    /// boundary recorded when it was applied, the superseded config before
    /// that. `None` when no epoch budget has ever been configured.
    pub fn get_epoch_config_effective_at(env: Env, epoch_start: u64) -> Option<EpochConfig> {
        Self::epoch_config_for(&env, epoch_start)
    }

    /// Amount approved in the epoch starting at `epoch_start`.
    pub fn get_epoch_approved(env: Env, epoch_start: u64) -> i128 {
        Self::epoch_approved(&env, epoch_start)
    }

    /// Remaining approval budget in the current epoch under the config in
    /// force for that epoch, or `None` when no epoch budget is configured.
    pub fn get_epoch_remaining(env: Env) -> Option<i128> {
        EpochState::load(&env).map(|e| e.available - e.approved)
    }

    // ── Attester: payout recipient ──

    /// Designate the address that receives this attester's payouts.
    /// Requires attester auth; the attester must be allowlisted (a
    /// suspended attester cannot redirect funds), and the recipient must
    /// currently be able to receive the pool token (#847). Takes effect
    /// after `PAYOUT_ADDRESS_DELAY`.
    pub fn set_payout_address(
        env: Env,
        attester: Address,
        recipient: Address,
    ) -> Result<(), Error> {
        attester.require_auth();
        Self::require_not_paused(&env)?;
        let registry = AttesterRegistryClient::new(&env, &Self::attester_registry(&env)?);
        if !registry.is_attester(&attester) {
            return Err(Error::AttesterNotAllowlisted);
        }
        if !Self::can_receive(env.clone(), recipient.clone())? {
            return Err(Error::RecipientCannotReceive);
        }
        let now = env.ledger().timestamp();
        let effective_at = now + PAYOUT_ADDRESS_DELAY.get();
        let binding = PayoutBinding {
            current: Self::resolve_payout(&env, &attester, now),
            pending: Some(recipient.clone()),
            effective_at,
        };
        env.storage()
            .persistent()
            .set(&DataKey::PayoutBinding(attester.clone()), &binding);
        Self::bump_persistent(&env, &DataKey::PayoutBinding(attester.clone()));
        PayoutAddressScheduled {
            attester,
            recipient,
            effective_at,
        }
        .publish(&env);
        Ok(())
    }

    /// The address that would receive `attester`'s payout right now.
    pub fn get_payout_address(env: Env, attester: Address) -> Address {
        Self::resolve_payout(&env, &attester, env.ledger().timestamp()).unwrap_or(attester)
    }

    /// The attester's payout binding, if one has been scheduled.
    pub fn get_payout_binding(env: Env, attester: Address) -> Option<PayoutBinding> {
        env.storage()
            .persistent()
            .get(&DataKey::PayoutBinding(attester))
    }

    // ── Attester: claim payout ──

    /// Claim payout for an approved work item. Requires the approved
    /// attester's auth. Pays the attester's bound payout address (see
    /// `set_payout_address`), defaulting to the attester itself. Enforces
    /// replay protection, expiry, per-attester cap, attestation liveness
    /// (#849), recipient receivability (#847) and pool custody checks.
    /// Transfers tokens on success and only then marks the item claimed.
    ///
    /// Rotation policy (issue #675): a work item approved for a key that
    /// has since been rotated away is not paid to the successor key
    /// automatically. The old key is no longer allowlisted, so `claim` fails
    /// with `AttesterNotAllowlisted`; the approver must re-approve the item
    /// under the successor key via `reapprove_rotated_work_item`.
    pub fn claim(env: Env, work_item_id: BytesN<32>) -> Result<(), Error> {
        Self::require_not_paused(&env)?;

        let work_item = Self::open_work_item(&env, &work_item_id)?;
        let attester = work_item.attester.clone();
        attester.require_auth();

        // Verify the attester is still allowlisted (may have been suspended
        // since approval, or rotated away).
        let registry_id = Self::attester_registry(&env)?;
        let registry = AttesterRegistryClient::new(&env, &registry_id);
        if !registry.is_attester(&attester) {
            return Err(Error::AttesterNotAllowlisted);
        }
        // A registry without probation support leaves payouts open.
        if let Ok(Ok(false)) = registry.try_is_payout_eligible(&attester) {
            return Err(Error::PayoutNotEligible);
        }

        // Attestation-linked payout gate (#849): when the item records its
        // backing record hash and an attestation registry is configured,
        // refuse payouts whose attestation was revoked or withdrawn, and
        // hold payouts whose record is disputed until the dispute clears.
        Self::enforce_attestation_liveness(&env, &work_item_id, &attester)?;

        // Enforce the per-attester cumulative cap. The cap is read from the
        // persistent config entry (not the shared instance entry).
        let max_per_attester = Self::max_per_attester(&env);
        let attester_claimed: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::AttesterTotalClaimed(attester.clone()))
            .unwrap_or(0);
        let new_attester_claimed = attester_claimed
            .checked_add(work_item.payout_amount)
            .ok_or(Error::ArithmeticOverflow)?;
        if new_attester_claimed > max_per_attester {
            return Err(Error::AttesterClaimCapExceeded);
        }

        // Verify the pool holds enough unreserved custody for the payout
        // (pure accounting; preserves `reserved + paid <= deposited`).
        let new_paid = Self::total_paid(&env)
            .checked_add(work_item.payout_amount)
            .ok_or(Error::ArithmeticOverflow)?;
        if new_paid.checked_add(Self::total_reserved(&env)).ok_or(Error::ArithmeticOverflow)?
            > Self::total_deposited(&env)
        {
            return Err(Error::InsufficientPoolBalance);
        }

        // Custody check: refuse to pay out while accounting and the actual
        // token balance disagree (fee-on-transfer, clawback, rebasing).
        let rec = Self::reconciliation(&env)?;
        if Self::is_drift_detected(env.clone()) || rec.drift < 0 {
            return Err(Error::ReconciliationRequired);
        }

        // Execute the token transfer and verify the observed balance delta.
        // On failure the transaction is rolled back, so the item is never
        // marked claimed without a successful transfer (#847).
        let token_addr = Self::token(&env)?;
        let pool_addr = env.current_contract_address();
        let token_client = token::Client::new(&env, &token_addr);

        let recipient = Self::get_payout_address(env.clone(), attester.clone());
        // Preflight the recipient's trustline/authorization state so a
        // revoked authorization surfaces as a typed error (#847).
        if !Self::can_receive(env.clone(), recipient.clone())? {
            return Err(Error::RecipientCannotReceive);
        }
        let before = token_client.balance(&pool_addr);
        if !matches!(
            token_client.try_transfer(&pool_addr, &recipient, &work_item.payout_amount),
            Ok(Ok(()))
        ) {
            return Err(Error::TransferFailed);
        }
        let after = token_client.balance(&pool_addr);
        let observed = after
            .checked_sub(before)
            .ok_or(Error::ArithmeticOverflow)?;
        if observed != work_item.payout_amount {
            return Err(Error::TokenBalanceMismatch);
        }

        // Persist state updates after the verified transfer. Every write
        // below is a persistent entry keyed by the work item or attester.
        env.storage()
            .persistent()
            .set(&DataKey::WorkItemClaimed(work_item_id.clone()), &true);
        env.storage()
            .persistent()
            .set(&DataKey::TotalPaid, &new_paid);
        env.storage().persistent().set(
            &DataKey::AttesterTotalClaimed(attester.clone()),
            &new_attester_claimed,
        );
        if env
            .storage()
            .persistent()
            .has(&DataKey::WorkItemV2(work_item_id.clone()))
        {
            Self::release_item_reservation(&env, work_item.payout_amount)?;
        }
        if Self::is_held(&env, &work_item_id) {
            Self::clear_held(&env, &work_item_id);
        }

        // The claimant pays to keep replay-protection and cap entries live.
        Self::bump_persistent(&env, &DataKey::WorkItemV2(work_item_id.clone()));
        Self::bump_persistent(&env, &DataKey::WorkItem(work_item_id.clone()));
        Self::bump_persistent(&env, &DataKey::WorkItemClaimed(work_item_id.clone()));
        Self::bump_persistent(&env, &DataKey::AttesterTotalClaimed(attester.clone()));
        Self::bump_persistent(&env, &DataKey::TotalPaid);

        PayoutClaimed {
            work_item_id,
            attester,
            recipient,
            amount: work_item.payout_amount,
        }
        .publish(&env);

        Ok(())
    }

    // ── Admin: vesting grants ──

    /// Create a linearly-vesting retention grant for `attester`. Requires
    /// admin auth. `total` is reserved in the pool immediately, so it can
    /// never be withdrawn while the grant is outstanding. `duration` must be
    /// positive, `cliff <= duration`, `start` must not be in the past, and
    /// the attester must be allowlisted. The documented maximum supported
    /// grant size is `i128::MAX` (#848). Returns the grant id.
    pub fn create_vesting_grant(
        env: Env,
        attester: Address,
        total: i128,
        start: u64,
        cliff: u64,
        duration: u64,
    ) -> Result<BytesN<32>, Error> {
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;

        if total <= 0 {
            return Err(Error::NonPositiveAmount);
        }
        if duration == 0 || cliff > duration || start < env.ledger().timestamp() {
            return Err(Error::InvalidVestingSchedule);
        }

        let registry = AttesterRegistryClient::new(&env, &Self::attester_registry(&env)?);
        if !registry.is_attester(&attester) {
            return Err(Error::AttesterNotAllowlisted);
        }

        // The grant must be fully backed by unreserved pool funds.
        let available = Self::total_deposited(&env)
            .checked_sub(Self::total_paid(&env))
            .ok_or(Error::ArithmeticOverflow)?
            .checked_sub(Self::total_reserved(&env))
            .ok_or(Error::ArithmeticOverflow)?;
        if total > available {
            return Err(Error::InsufficientPoolBalance);
        }

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::VestingGrantCount)
            .unwrap_or(0);
        let next = count.checked_add(1).ok_or(Error::ArithmeticOverflow)?;
        env.storage()
            .instance()
            .set(&DataKey::VestingGrantCount, &next);

        let mut preimage = Bytes::from_slice(&env, VESTING_GRANT_DOMAIN);
        preimage.append(&Bytes::from(attester.to_xdr(&env)));
        preimage.append(&Bytes::from_slice(&env, &next.to_be_bytes()));
        let grant_id: BytesN<32> = env.crypto().sha256(&preimage).into();

        let grant = VestingGrant {
            attester: attester.clone(),
            total,
            start,
            cliff,
            duration,
            claimed: 0,
            forfeited_at: None,
        };
        env.storage()
            .persistent()
            .set(&DataKey::VestingGrant(grant_id.clone()), &grant);

        Self::reserve_vesting(&env, total)?;
        Self::bump_persistent(&env, &DataKey::VestingGrant(grant_id.clone()));
        Self::bump_instance(&env);

        VestingGrantCreated {
            grant_id: grant_id.clone(),
            attester,
            total,
            start,
            cliff,
            duration,
        }
        .publish(&env);

        Ok(grant_id)
    }

    /// Claim the vested-but-unclaimed amount of a grant. Requires the
    /// grant's attester auth, the attester to still be allowlisted, and the
    /// recipient to be able to receive the pool token (#847). Pays the
    /// attester's bound payout address.
    pub fn claim_vested(env: Env, grant_id: BytesN<32>) -> Result<i128, Error> {
        Self::require_not_paused(&env)?;

        let mut grant: VestingGrant = env
            .storage()
            .persistent()
            .get(&DataKey::VestingGrant(grant_id.clone()))
            .ok_or(Error::VestingGrantNotFound)?;
        if grant.forfeited_at.is_some() {
            return Err(Error::VestingGrantForfeited);
        }
        grant.attester.require_auth();

        let registry = AttesterRegistryClient::new(&env, &Self::attester_registry(&env)?);
        if !registry.is_attester(&grant.attester) {
            return Err(Error::AttesterNotAllowlisted);
        }
        if let Ok(Ok(false)) = registry.try_is_payout_eligible(&grant.attester) {
            return Err(Error::PayoutNotEligible);
        }

        let now = env.ledger().timestamp();
        let vested = Self::vested_amount(&grant, now);
        let claimable = vested
            .checked_sub(grant.claimed)
            .ok_or(Error::ArithmeticOverflow)?;
        if claimable <= 0 {
            return Err(Error::NothingToClaim);
        }

        // Accounting gate: the payout must stay within unreserved custody.
        let new_paid = Self::total_paid(&env)
            .checked_add(claimable)
            .ok_or(Error::ArithmeticOverflow)?;
        if new_paid.checked_add(Self::total_reserved(&env)).ok_or(Error::ArithmeticOverflow)?
            > Self::total_deposited(&env)
        {
            return Err(Error::InsufficientPoolBalance);
        }

        // Custody check: refuse to pay while accounting and the actual
        // token balance disagree.
        let rec = Self::reconciliation(&env)?;
        if Self::is_drift_detected(env.clone()) || rec.drift < 0 {
            return Err(Error::ReconciliationRequired);
        }

        let token_addr = Self::token(&env)?;
        let pool_addr = env.current_contract_address();
        let token_client = token::Client::new(&env, &token_addr);
        let recipient = Self::get_payout_address(env.clone(), grant.attester.clone());
        if !Self::can_receive(env.clone(), recipient.clone())? {
            return Err(Error::RecipientCannotReceive);
        }
        let before = token_client.balance(&pool_addr);
        if !matches!(
            token_client.try_transfer(&pool_addr, &recipient, &claimable),
            Ok(Ok(()))
        ) {
            return Err(Error::TransferFailed);
        }
        let after = token_client.balance(&pool_addr);
        let observed = after
            .checked_sub(before)
            .ok_or(Error::ArithmeticOverflow)?;
        if observed != claimable {
            return Err(Error::TokenBalanceMismatch);
        }

        grant.claimed = vested;
        env.storage()
            .persistent()
            .set(&DataKey::VestingGrant(grant_id.clone()), &grant);

        env.storage()
            .persistent()
            .set(&DataKey::TotalPaid, &new_paid);

        // Release the paid portion of the vesting reservation.
        Self::release_vesting_reservation(&env, claimable)?;
        Self::bump_persistent(&env, &DataKey::VestingGrant(grant_id.clone()));
        Self::bump_persistent(&env, &DataKey::TotalPaid);
        Self::bump_instance(&env);

        VestingClaimed {
            grant_id,
            attester: grant.attester,
            recipient,
            amount: claimable,
        }
        .publish(&env);

        Ok(claimable)
    }

    /// Forfeit a grant after the attester was removed for cause. Callable by
    /// the admin. The unvested remainder (and any vested-but-unclaimed
    /// amount) is returned to the pool by releasing its reservation.
    pub fn forfeit_vesting_grant(env: Env, grant_id: BytesN<32>) -> Result<i128, Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();

        let mut grant: VestingGrant = env
            .storage()
            .persistent()
            .get(&DataKey::VestingGrant(grant_id.clone()))
            .ok_or(Error::VestingGrantNotFound)?;
        if grant.forfeited_at.is_some() {
            return Err(Error::VestingGrantForfeited);
        }

        let now = env.ledger().timestamp();
        let vested = Self::vested_amount(&grant, now);
        // Only the unvested remainder is forfeited; anything already vested
        // but unclaimed stays reserved for the attester to claim.
        let returned = grant
            .total
            .checked_sub(vested)
            .ok_or(Error::ArithmeticOverflow)?;

        grant.forfeited_at = Some(now);
        env.storage()
            .persistent()
            .set(&DataKey::VestingGrant(grant_id.clone()), &grant);

        Self::release_vesting_reservation(&env, returned)?;
        Self::bump_persistent(&env, &DataKey::VestingGrant(grant_id.clone()));
        Self::bump_instance(&env);

        VestingForfeited {
            grant_id,
            attester: grant.attester,
            returned,
            by: admin,
        }
        .publish(&env);

        Ok(returned)
    }

    /// Read a vesting grant, if it exists.
    pub fn get_vesting_grant(env: Env, grant_id: BytesN<32>) -> Option<VestingGrant> {
        env.storage()
            .persistent()
            .get(&DataKey::VestingGrant(grant_id))
    }

    /// Amount vested so far for a grant at the current ledger time (#848:
    /// floored linear share; the final claim releases the remainder).
    pub fn get_vested_amount(env: Env, grant_id: BytesN<32>) -> Option<i128> {
        let grant: VestingGrant = env
            .storage()
            .persistent()
            .get(&DataKey::VestingGrant(grant_id))?;
        Some(Self::vested_amount(&grant, env.ledger().timestamp()))
    }

    /// Linear-after-cliff vesting math, delegated to the overflow-safe pure
    /// core in `accounting` (#848). Floors, so the contract never over-pays.
    fn vested_amount(grant: &VestingGrant, now: u64) -> i128 {
        let cliff_end = match grant.start.checked_add(grant.cliff) {
            Some(v) => v,
            None => return 0,
        };
        if now < cliff_end {
            return 0;
        }
        let elapsed = now.saturating_sub(cliff_end);
        if elapsed >= grant.duration {
            return grant.total;
        }
        accounting::vested_amount(grant.total, elapsed, grant.duration)
    }

    // ── Permissionless: expiry sweep ──

    /// Release the reservation of an expired, unclaimed work item.
    /// Permissionless. Idempotent: sweeping an already-swept item is a no-op
    /// returning `Ok` without an event. Never releases a claimed or
    /// cancelled item.
    pub fn sweep_expired(env: Env, work_item_id: BytesN<32>) -> Result<(), Error> {
        if Self::is_swept(&env, &work_item_id) {
            return Ok(());
        }
        let work_item = Self::load_work_item(&env, &work_item_id)?;
        if Self::is_claimed(&env, &work_item_id) {
            return Err(Error::WorkItemAlreadyClaimed);
        }
        if Self::is_cancelled(&env, &work_item_id) {
            return Err(Error::WorkItemCancelled);
        }
        if env.ledger().timestamp() < work_item.expires_at {
            return Err(Error::WorkItemNotExpired);
        }
        if env
            .storage()
            .persistent()
            .has(&DataKey::WorkItemV2(work_item_id.clone()))
        {
            Self::release_item_reservation(&env, work_item.payout_amount)?;
        }
        env.storage()
            .persistent()
            .set(&DataKey::WorkItemSwept(work_item_id.clone()), &true);
        Self::bump_persistent(&env, &DataKey::WorkItemSwept(work_item_id));
        Ok(())
    }

    // ── Pause / unpause ──

    /// Pause the contract, blocking `fund`, `withdraw`,
    /// `approve_work_item`, and `claim` until `unpause` is called.
    /// Requires admin auth.
    pub fn pause(env: Env) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();
        env.storage().instance().set(&DataKey::Paused, &true);
        Paused { by: admin }.publish(&env);
        Ok(())
    }

    /// Resume normal operation after a `pause`. Requires admin auth.
    pub fn unpause(env: Env) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();
        env.storage().instance().set(&DataKey::Paused, &false);
        Unpaused { by: admin }.publish(&env);
        Ok(())
    }

    /// Preflight: whether `address` can currently receive the pool token.
    /// For Stellar Asset Contracts this checks that a trustline exists and
    /// is authorized by the issuer. For other tokens, falls back to whether
    /// a balance can be read for the address.
    pub fn can_receive(env: Env, address: Address) -> Result<bool, Error> {
        let token_addr = Self::token(&env)?;
        match token::StellarAssetClient::new(&env, &token_addr).try_authorized(&address) {
            Ok(Ok(authorized)) => Ok(authorized),
            _ => Ok(matches!(
                token::Client::new(&env, &token_addr).try_balance(&address),
                Ok(Ok(_))
            )),
        }
    }

    /// Whether the contract is currently paused.
    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }

    // ── Permissionless: keep-alive ──

    /// Extend the instance TTL so the contract stays callable.
    /// Permissionless and works while paused: a paused contract must not be
    /// allowed to archive. Extensions are paid by the caller, and calls are
    /// rate-limited to `TOUCH_MIN_INTERVAL` so they cannot be used to grief.
    /// Returns the ledger timestamp of the extension.
    pub fn touch(env: Env) -> Result<u64, Error> {
        let now = env.ledger().timestamp();
        if let Some(last) = env.storage().instance().get::<_, u64>(&DataKey::LastTouch) {
            if now < last.saturating_add(TOUCH_MIN_INTERVAL.get()) {
                return Err(Error::TouchTooSoon);
            }
        }
        env.storage().instance().set(&DataKey::LastTouch, &now);
        Self::bump_instance(&env);
        Ok(now)
    }

    // ── Private helpers ──

    /// Shared approval validation and persistence for every approval path.
    fn approve_core(
        env: &Env,
        ctx: &mut ApprovalCtx,
        work_item_id: &BytesN<32>,
        attester: &Address,
        payout_amount: i128,
        schedule_version: u32,
        record_hash: Option<BytesN<32>>,
    ) -> Result<(), Error> {
        if payout_amount <= 0 {
            return Err(Error::NonPositiveAmount);
        }
        if payout_amount > ctx.max_per_claim {
            return Err(Error::PayoutCapExceeded);
        }

        // Reject duplicate approval (and therefore attestation reuse),
        // including tombstones left by a cancelled item.
        if Self::is_cancelled(env, work_item_id) {
            return Err(Error::WorkItemCancelled);
        }
        if Self::has_work_item(env, work_item_id) {
            return Err(Error::WorkItemAlreadyApproved);
        }

        // Verify the attester is currently allowlisted (memoized per call).
        // A misbehaving registry (trap, wrong type, budget exhaustion) must
        // fail closed with a typed error, never trap and never fail open.
        let allowed = match ctx.allowlisted.get(attester.clone()) {
            Some(v) => v,
            None => {
                let v = match AttesterRegistryClient::new(env, &ctx.attester_registry)
                    .try_is_attester(attester)
                {
                    Ok(Ok(v)) => v,
                    _ => return Err(Error::DependencyError),
                };
                ctx.allowlisted.set(attester.clone(), v);
                v
            }
        };
        if !allowed {
            return Err(Error::AttesterNotAllowlisted);
        }

        // Proof of work (#849): when the pool is attestation-linked and the
        // approval carries a record hash, the attester must hold an active
        // attestation for that record at approval time. A misbehaving
        // registry fails closed with a typed error.
        if let (Some(record_hash), Some(registry)) =
            (record_hash.clone(), ctx.attestation_registry.clone())
        {
            let client = AttestationRegistryClient::new(env, &registry);
            let status = match client.try_get_attester_attestation_status(&record_hash, attester) {
                Ok(Ok(s)) => s,
                _ => return Err(Error::DependencyError),
            };
            if status != AttesterAttestationStatus::Active {
                return Err(Error::AttestationNotActive);
            }
            let state = match client.try_get_verification_state(&record_hash) {
                Ok(Ok(s)) => s,
                _ => return Err(Error::DependencyError),
            };
            if state != VerificationState::Verified {
                return Err(Error::AttestationNotActive);
            }
        }

        // Epoch budget under the config in force for the current epoch
        // (#846): pure arithmetic; overflow fails closed.
        if let Some(epoch) = ctx.epoch.as_mut() {
            let next = epoch
                .approved
                .checked_add(payout_amount)
                .ok_or(Error::ArithmeticOverflow)?;
            if next > epoch.available {
                return Err(Error::EpochBudgetExceeded);
            }
            epoch.approved = next;
        }

        let approved_at = env.ledger().timestamp();
        let ttl_secs = Self::default_ttl(env);
        let work_item = WorkItem {
            attester: attester.clone(),
            payout_amount,
            approved_at,
            expires_at: approved_at
                .checked_add(ttl_secs)
                .ok_or(Error::ArithmeticOverflow)?,
        };
        env.storage()
            .persistent()
            .set(&DataKey::WorkItemV2(work_item_id.clone()), &work_item);
        if schedule_version != 0 {
            env.storage().persistent().set(
                &DataKey::WorkItemScheduleVersion(work_item_id.clone()),
                &schedule_version,
            );
            Self::bump_persistent(env, &DataKey::WorkItemScheduleVersion(work_item_id.clone()));
        }
        if let Some(record_hash) = record_hash {
            env.storage()
                .persistent()
                .set(&DataKey::WorkItemRecordHash(work_item_id.clone()), &record_hash);
            Self::bump_persistent(env, &DataKey::WorkItemRecordHash(work_item_id.clone()));
        }
        Self::reserve_item(env, payout_amount)?;
        Self::bump_persistent(env, &DataKey::WorkItemV2(work_item_id.clone()));
        Self::bump_instance(env);

        WorkItemApproved {
            work_item_id: work_item_id.clone(),
            attester: attester.clone(),
            payout_amount,
        }
        .publish(env);
        Ok(())
    }

    /// Claim-time half of the attestation linkage (#849). Revoked or
    /// withdrawn attestations fail the claim outright; disputed records put
    /// the payout on hold (`WorkItemHeld`) and the same claim succeeds once
    /// the dispute clears.
    fn enforce_attestation_liveness(
        env: &Env,
        work_item_id: &BytesN<32>,
        attester: &Address,
    ) -> Result<(), Error> {
        let record_hash: Option<BytesN<32>> = env
            .storage()
            .persistent()
            .get(&DataKey::WorkItemRecordHash(work_item_id.clone()));
        let registry = match (
            record_hash.clone(),
            env.storage()
                .instance()
                .get::<_, Address>(&DataKey::AttestationRegistry),
        ) {
            (Some(record), Some(registry)) => (record, registry),
            _ => return Ok(()),
        };

        let client = AttestationRegistryClient::new(env, &registry.1);
        let status = match client.try_get_attester_attestation_status(&registry.0, attester) {
            Ok(Ok(s)) => s,
            _ => return Err(Error::DependencyError),
        };
        if status != AttesterAttestationStatus::Active {
            return Err(Error::AttestationNotActive);
        }
        let state = match client.try_get_verification_state(&registry.0) {
            Ok(Ok(s)) => s,
            _ => return Err(Error::DependencyError),
        };
        match state {
            VerificationState::Verified => {
                if Self::is_held(env, work_item_id) {
                    Self::clear_held_with_event(env, work_item_id, &registry.0);
                }
                Ok(())
            }
            VerificationState::Disputed => {
                if !Self::is_held(env, work_item_id) {
                    Self::set_held(env, work_item_id);
                    WorkItemHeld {
                        work_item_id: work_item_id.clone(),
                        record_hash: registry.0,
                    }
                    .publish(env);
                }
                Err(Error::WorkItemHeld)
            }
            _ => Err(Error::AttestationNotActive),
        }
    }

    fn is_held(env: &Env, id: &BytesN<32>) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemHeld(id.clone()))
            .unwrap_or(false)
    }

    fn set_held(env: &Env, id: &BytesN<32>) {
        env.storage()
            .persistent()
            .set(&DataKey::WorkItemHeld(id.clone()), &true);
        Self::bump_persistent(env, &DataKey::WorkItemHeld(id.clone()));
    }

    fn clear_held(env: &Env, id: &BytesN<32>) {
        env.storage()
            .persistent()
            .remove(&DataKey::WorkItemHeld(id.clone()));
    }

    fn clear_held_with_event(env: &Env, id: &BytesN<32>, record_hash: &BytesN<32>) {
        Self::clear_held(env, id);
        WorkItemHeldReleased {
            work_item_id: id.clone(),
            record_hash: record_hash.clone(),
        }
        .publish(env);
    }

    /// Reserve `amount` for an approved work item. Approvals are promises,
    /// not escrow: the reservation gates `withdraw` but is not required to
    /// be custody-backed until claim time.
    fn reserve_item(env: &Env, amount: i128) -> Result<(), Error> {
        let items = Self::item_reserved(env)
            .checked_add(amount)
            .ok_or(Error::ArithmeticOverflow)?;
        let total = Self::total_reserved(env)
            .checked_add(amount)
            .ok_or(Error::ArithmeticOverflow)?;
        env.storage()
            .persistent()
            .set(&DataKey::ItemReserved, &items);
        env.storage()
            .persistent()
            .set(&DataKey::TotalReserved, &total);
        Self::bump_persistent(env, &DataKey::ItemReserved);
        Self::bump_persistent(env, &DataKey::TotalReserved);
        Ok(())
    }

    /// Reserve `amount` for a live vesting grant. Grant reserves must be
    /// custody-backed at creation.
    fn reserve_vesting(env: &Env, amount: i128) -> Result<(), Error> {
        let vesting = Self::vesting_reserved(env)
            .checked_add(amount)
            .ok_or(Error::ArithmeticOverflow)?;
        let total = Self::total_reserved(env)
            .checked_add(amount)
            .ok_or(Error::ArithmeticOverflow)?;
        env.storage()
            .persistent()
            .set(&DataKey::VestingReserved, &vesting);
        env.storage()
            .persistent()
            .set(&DataKey::TotalReserved, &total);
        Self::bump_persistent(env, &DataKey::VestingReserved);
        Self::bump_persistent(env, &DataKey::TotalReserved);
        Ok(())
    }

    /// Release `amount` from the item reservation when an approved item is
    /// paid out or swept, flooring at zero for legacy items that were never
    /// reserved.
    fn release_item_reservation(env: &Env, amount: i128) -> Result<(), Error> {
        let items = Self::item_reserved(env).saturating_sub(amount);
        let total = Self::total_reserved(env).saturating_sub(amount);
        env.storage()
            .persistent()
            .set(&DataKey::ItemReserved, &items);
        env.storage()
            .persistent()
            .set(&DataKey::TotalReserved, &total);
        Self::bump_persistent(env, &DataKey::ItemReserved);
        Self::bump_persistent(env, &DataKey::TotalReserved);
        Ok(())
    }

    /// Release `amount` from the vesting reservation when a grant pays out
    /// or is forfeited, flooring at zero.
    fn release_vesting_reservation(env: &Env, amount: i128) -> Result<(), Error> {
        let vesting = Self::vesting_reserved(env).saturating_sub(amount);
        let total = Self::total_reserved(env).saturating_sub(amount);
        env.storage()
            .persistent()
            .set(&DataKey::VestingReserved, &vesting);
        env.storage()
            .persistent()
            .set(&DataKey::TotalReserved, &total);
        Self::bump_persistent(env, &DataKey::VestingReserved);
        Self::bump_persistent(env, &DataKey::TotalReserved);
        Ok(())
    }

    fn has_work_item(env: &Env, id: &BytesN<32>) -> bool {
        let store = env.storage().persistent();
        store.has(&DataKey::WorkItemV2(id.clone())) || store.has(&DataKey::WorkItem(id.clone()))
    }

    /// Load a work item, upgrading a legacy record on read.
    fn load_work_item(env: &Env, id: &BytesN<32>) -> Result<WorkItem, Error> {
        let store = env.storage().persistent();
        if let Some(item) = store.get::<_, WorkItem>(&DataKey::WorkItemV2(id.clone())) {
            return Ok(item);
        }
        let legacy: LegacyWorkItem = store
            .get(&DataKey::WorkItem(id.clone()))
            .ok_or(Error::WorkItemNotApproved)?;
        Ok(WorkItem {
            attester: legacy.attester,
            payout_amount: legacy.payout_amount,
            approved_at: legacy.approved_at,
            expires_at: legacy
                .approved_at
                .saturating_add(DEFAULT_APPROVAL_TTL_SECS.get()),
        })
    }

    /// Load a work item that is still claimable or cancellable: approved,
    /// not claimed, not cancelled, not swept, not expired.
    fn open_work_item(env: &Env, id: &BytesN<32>) -> Result<WorkItem, Error> {
        let item = Self::load_work_item(env, id)?;
        if Self::is_claimed(env, id) {
            return Err(Error::WorkItemAlreadyClaimed);
        }
        if Self::is_cancelled(env, id) {
            return Err(Error::WorkItemCancelled);
        }
        if Self::is_swept(env, id) || env.ledger().timestamp() >= item.expires_at {
            return Err(Error::WorkItemExpired);
        }
        Ok(item)
    }

    fn is_claimed(env: &Env, id: &BytesN<32>) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemClaimed(id.clone()))
            .unwrap_or(false)
    }

    fn is_cancelled(env: &Env, id: &BytesN<32>) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::WorkItemCancelled(id.clone()))
    }

    fn is_swept(env: &Env, id: &BytesN<32>) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemSwept(id.clone()))
            .unwrap_or(false)
    }

    fn reconciliation(env: &Env) -> Result<Reconciliation, Error> {
        let accounted = Self::total_deposited(env)
            .checked_sub(Self::total_paid(env))
            .ok_or(Error::ArithmeticOverflow)?;
        let token_client = token::Client::new(env, &Self::token(env)?);
        let actual_balance = token_client.balance(&env.current_contract_address());
        let drift = actual_balance
            .checked_sub(accounted)
            .ok_or(Error::ArithmeticOverflow)?;
        Ok(Reconciliation {
            accounted,
            actual_balance,
            drift,
        })
    }

    /// Cumulative deposits. Read from persistent storage, falling back to
    /// the legacy instance entry written by earlier versions.
    fn total_deposited(env: &Env) -> i128 {
        if let Some(v) = env.storage().persistent().get(&DataKey::TotalDeposited) {
            return v;
        }
        env.storage()
            .instance()
            .get(&DataKey::TotalDeposited)
            .unwrap_or(0)
    }

    /// Cumulative payouts. Read from persistent storage, falling back to
    /// the legacy instance entry written by earlier versions.
    fn total_paid(env: &Env) -> i128 {
        if let Some(v) = env.storage().persistent().get(&DataKey::TotalPaid) {
            return v;
        }
        env.storage()
            .instance()
            .get(&DataKey::TotalPaid)
            .unwrap_or(0)
    }

    /// Total reserved for unclaimed work items and live vesting grants.
    /// Read from persistent storage, falling back to the legacy instance
    /// entry.
    fn total_reserved(env: &Env) -> i128 {
        if let Some(v) = env.storage().persistent().get(&DataKey::TotalReserved) {
            return v;
        }
        env.storage()
            .instance()
            .get(&DataKey::TotalReserved)
            .unwrap_or(0)
    }

    /// Reserved amount backing live vesting grants only.
    fn vesting_reserved(env: &Env) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::VestingReserved)
            .unwrap_or(0)
    }

    /// Reserved amount backing approved, unclaimed work items only.
    fn item_reserved(env: &Env) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::ItemReserved)
            .unwrap_or(0)
    }

    fn max_per_attester(env: &Env) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::MaxPerAttester)
            .unwrap_or(i128::MAX)
    }

    /// The epoch config governing time `t` (#846): the active config once
    /// `t` has reached the boundary recorded at application time, the
    /// superseded config before that.
    fn epoch_config_in_force(env: &Env, t: u64) -> Option<EpochConfig> {
        Self::epoch_config_for(env, t)
    }

    fn epoch_config_for(env: &Env, epoch_marker: u64) -> Option<EpochConfig> {
        let active: Option<EpochConfig> = env.storage().instance().get(&DataKey::EpochConfig);
        if active.is_none() {
            return None;
        }
        let boundary: u64 = env
            .storage()
            .instance()
            .get(&DataKey::EpochConfigBoundary)
            .unwrap_or(0);
        if epoch_marker >= boundary {
            return active;
        }
        env.storage()
            .instance()
            .get(&DataKey::EpochConfigPrev)
            .or(active)
    }

    fn epoch_approved(env: &Env, epoch_start: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::EpochApproved(epoch_start))
            .unwrap_or(0)
    }

    fn bump_instance(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD.get(), INSTANCE_BUMP_AMOUNT.get());
    }

    fn bump_persistent(env: &Env, key: &DataKey) {
        env.storage().persistent().extend_ttl(
            key,
            PERSISTENT_LIFETIME_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
    }

    fn default_ttl(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::DefaultApprovalTtl)
            .unwrap_or(DEFAULT_APPROVAL_TTL_SECS.get())
    }

    fn max_ttl(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MaxApprovalTtl)
            .unwrap_or(DEFAULT_MAX_APPROVAL_TTL_SECS.get())
    }

    fn admin(env: &Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)
    }

    fn approver(env: &Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Approver)
            .ok_or(Error::NotInitialized)
    }

    fn token(env: &Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)
    }

    fn attester_registry(env: &Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::AttesterRegistry)
            .ok_or(Error::NotInitialized)
    }

    fn resolve_payout(env: &Env, attester: &Address, now: u64) -> Option<Address> {
        let b: PayoutBinding = env
            .storage()
            .persistent()
            .get(&DataKey::PayoutBinding(attester.clone()))?;
        match b.pending {
            Some(p) if now >= b.effective_at => Some(p),
            _ => b.current,
        }
    }

    fn require_not_paused(env: &Env) -> Result<(), Error> {
        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused {
            return Err(Error::ContractPaused);
        }
        Ok(())
    }
}

/// Test-only state manipulation helpers used to break each invariant and
/// assert that `check_invariants` reports it. Compiled only under
/// `cfg(test)`.
#[cfg(test)]
impl IncentivePool {
    pub(crate) fn test_set_total_reserved(env: &Env, value: i128) {
        env.storage()
            .persistent()
            .set(&DataKey::VestingReserved, &value);
        env.storage()
            .persistent()
            .set(&DataKey::TotalReserved, &value);
    }

    pub(crate) fn test_set_total_deposited(env: &Env, value: i128) {
        env.storage()
            .persistent()
            .set(&DataKey::TotalDeposited, &value);
    }

    pub(crate) fn test_set_total_paid(env: &Env, value: i128) {
        env.storage()
            .persistent()
            .set(&DataKey::TotalPaid, &value);
    }

    pub(crate) fn test_set_epoch_approved(env: &Env, epoch_start: u64, value: i128) {
        env.storage()
            .persistent()
            .set(&DataKey::EpochApproved(epoch_start), &value);
    }

    pub(crate) fn test_set_schedule_version(env: &Env, value: u32) {
        env.storage()
            .instance()
            .set(&DataKey::ScheduleVersion, &value);
    }

    pub(crate) fn test_set_schedule_high_water(env: &Env, value: u32) {
        env.storage()
            .instance()
            .set(&DataKey::ScheduleVersionHighWater, &value);
    }

    pub(crate) fn test_clear_admin(env: &Env) {
        env.storage().instance().remove(&DataKey::Admin);
    }

    pub(crate) fn test_set_paused(env: &Env, paused: bool) {
        env.storage().instance().set(&DataKey::Paused, &paused);
    }
}

/// Per-call approval state shared by single, batched and scheduled approval.
struct ApprovalCtx {
    attester_registry: Address,
    attestation_registry: Option<Address>,
    max_per_claim: i128,
    allowlisted: Map<Address, bool>,
    epoch: Option<EpochState>,
}

impl ApprovalCtx {
    fn load(env: &Env) -> Result<Self, Error> {
        Ok(Self {
            attester_registry: IncentivePool::attester_registry(env)?,
            attestation_registry: env
                .storage()
                .instance()
                .get(&DataKey::AttestationRegistry),
            max_per_claim: env
                .storage()
                .instance()
                .get(&DataKey::MaxPerClaim)
                .unwrap_or(i128::MAX),
            allowlisted: Map::new(env),
            epoch: EpochState::load(env),
        })
    }

    fn commit(&self, env: &Env) {
        if let Some(e) = &self.epoch {
            let key = DataKey::EpochApproved(e.start);
            env.storage()
                .persistent()
                .set(&key, &e.approved);
            env.storage().persistent().extend_ttl(
                &key,
                PERSISTENT_LIFETIME_THRESHOLD,
                PERSISTENT_BUMP_AMOUNT,
            );
        }
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD.get(), INSTANCE_BUMP_AMOUNT.get());
    }
}

/// Current-epoch accounting under the config in force for that epoch (#846).
struct EpochState {
    start: u64,
    available: i128,
    approved: i128,
}

impl EpochState {
    fn load(env: &Env) -> Option<Self> {
        let now = env.ledger().timestamp();
        let c = IncentivePool::epoch_config_in_force(env, now)?;
        let start = now / c.epoch_length * c.epoch_length;
        let prev = if c.rollover && start >= c.epoch_length {
            Some(IncentivePool::epoch_approved(env, start - c.epoch_length))
        } else {
            None
        };
        let available = accounting::epoch_available(c.epoch_budget, prev);
        Some(Self {
            start,
            available,
            approved: IncentivePool::epoch_approved(env, start),
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]
pub(crate) mod test;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod invariants_test;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod stateful_test;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod fuzz_test;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod time_test;

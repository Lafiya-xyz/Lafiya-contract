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
//!
//! Donors fund the pool, an approver authorizes work items, and approved
//! allowlisted attesters claim per-item payouts with per-attestation replay
//! protection. Token custody is isolated behind [`treasury`], approvals and
//! sweeps live in [`work_items`], vesting grants in [`vesting`], epoch
//! budgets in [`epochs`], and roles / accounting / drift in [`admin`]
//! (issues #850-#853).
//!
//! Security-relevant properties:
//! - payouts are replay-protected per work item and capped per claim,
//!   per attester and per epoch;
//! - approvals expire; expired items are returned to the available budget
//!   by a bounded, resumable `sweep_expired(cursor, limit)`;
//! - payout-address bindings take effect only after
//!   [`PAYOUT_ADDRESS_DELAY`] and can be cancelled by the attester before
//!   they activate;
//! - vesting grants are reserved liabilities: `withdraw` can never drain
//!   them;
//! - fund/claim reconcile observed token balances against internal
//!   accounting and block payouts while the two disagree.

use lafiya_contract_common::Seconds;
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, xdr::ToXdr, Address,
    Bytes, BytesN, Env, Vec,
};

// Cross-contract client traits are generated from the shared
// `lafiya-interfaces` crate so that a provider signature change breaks
// this crate's build instead of surfacing as a runtime host error.
// See ADR 0002.
pub use lafiya_interfaces::AttesterRegistryClient;

mod accounting;
mod admin;
mod epochs;
mod treasury;
mod vesting;
mod work_items;

pub use treasury::MAX_METADATA_BYTES;

const SCHEMA_VERSION: u32 = 2;

/// Domain separator for work-item id derivation (see `approve_work_items`).
const WORK_ITEM_DOMAIN: &[u8] = b"LAFIYA-WORK-ITEM-v1";

/// Domain separator for vesting grant id derivation.
const VESTING_GRANT_DOMAIN: &[u8] = b"LAFIYA-VESTING-GRANT-v1";

/// Number of seconds in one expiry-bucket day (see `sweep_expired`).
pub const DAY_SECONDS: u64 = 86_400;

/// Maximum number of items accepted by `approve_work_items`.
pub const MAX_BATCH_APPROVALS: u32 = 16;

/// Base for the index-bearing error returned by `approve_work_items`:
/// `BATCH_ERROR_BASE + index * 100 + inner_error_code`.
pub const BATCH_ERROR_BASE: u32 = 10_000;

/// Maximum number of items one `sweep_expired` call may sweep (#851).
pub const MAX_SWEEP_LIMIT: u32 = 64;

/// Delay before a newly designated payout address takes effect (48 hours).
/// Gives an attester time to notice and cancel a takeover of their key.
pub const PAYOUT_ADDRESS_DELAY: Seconds = Seconds::from_hours(48);

/// Delay before a proposed epoch-budget change can be applied (48 hours).
pub const EPOCH_CONFIG_DELAY: Seconds = Seconds::from_hours(48);

/// Default minimum notice before a proposed payout-rate change takes effect
/// (48 hours). Overridable via `set_payout_rate_limits`.
pub const DEFAULT_MIN_NOTICE_SECS: Seconds = Seconds::from_hours(48);

/// Default maximum absolute change of a payout rate, in basis points
/// (10% = 1_000 bps). Overridable via `set_payout_rate_limits`.
pub const DEFAULT_MAX_RATE_DELTA_BPS: u32 = 1_000;

/// Basis-point denominator (100%).
const BPS_DENOMINATOR: i128 = 10_000;

/// Instance storage TTL policy:
/// - Threshold: 30 days
/// - Extend to: 90 days
///
/// Expressed in ledgers via the declared close-time assumption in
/// `lafiya_contract_common::time` (see docs/architecture/storage-versioning.md).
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

/// Minimum interval between permissionless `touch()` calls.
pub const TOUCH_MIN_INTERVAL: Seconds = Seconds::from_hours(1);

/// Storage keys for the incentive pool.
///
/// UPGRADE SAFETY: `#[contracttype]` enums serialize variants by their
/// position index, so variant order and existing variants must never change
/// — append new variants at the end only. Reordering breaks decoding of
/// data written by earlier versions.
#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// The address authorized to manage pool funds and configuration.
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
    /// The deployed `attester-registry` consulted on every `claim`.
    AttesterRegistry,
    /// Cumulative amount deposited into the pool (i128).
    TotalDeposited,
    /// Cumulative amount paid out or withdrawn from the pool (i128).
    TotalPaid,
    /// Per-claim payout cap. Default: `i128::MAX` (uncapped).
    MaxPerClaim,
    /// Per-attester cumulative claim cap. Default: `i128::MAX` (uncapped).
    MaxPerAttester,
    /// Work-item record (`WorkItem`). Absent key means not approved.
    WorkItem(BytesN<32>),
    /// Whether a work item has been claimed. Absent means not yet claimed.
    WorkItemClaimed(BytesN<32>),
    /// Cumulative amount paid to a given attester across all claims.
    AttesterTotalClaimed(Address),
    /// Payout recipient binding for an attester (`PayoutBinding`).
    PayoutBinding(Address),
    /// Active epoch budget configuration (`EpochConfig`).
    EpochConfig,
    /// Proposed epoch budget configuration awaiting its delay.
    PendingEpochConfig,
    /// Total `payout_amount` approved in the current epoch (i128).
    EpochApproved,
    /// A vesting grant (`VestingGrant`), keyed by grant id.
    VestingGrant(BytesN<32>),
    /// Monotonic counter used to derive vesting grant ids.
    VestingGrantCount,
    /// Minimum notice (seconds) before a proposed payout-rate change applies.
    MinNoticeSecs,
    /// Maximum absolute payout-rate delta, in basis points.
    MaxRateDeltaBps,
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
/// `effective_at` has passed (#850).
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

/// Active payout-schedule entry for (`work_type`, `region_class`).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayoutRate {
    pub amount: i128,
    pub version: u32,
}

/// A timelocked payout-schedule change.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingPayoutRate {
    pub amount: i128,
    pub eta: u64,
}

/// A CHW retention bonus that vests linearly after a cliff.
///
/// `total` is reserved in the pool from creation until it is either claimed
/// or forfeited. The vested amount at time `t` is `0` while
/// `t < start + cliff`, then `total * (t - start - cliff) / duration`,
/// capped at `total`. Integer division floors, so the contract never
/// over-pays; the final claim releases any rounding remainder.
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
    /// to the pool. A forfeited grant's vested remainder stays claimable.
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
pub struct WorkItemSwept {
    #[topic]
    pub work_item_id: BytesN<32>,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutClaimed {
    #[topic]
    pub work_item_id: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutAddressScheduled {
    #[topic]
    pub attester: Address,
    #[topic]
    pub recipient: Address,
    pub effective_at: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct PayoutAddressCancelled {
    #[topic]
    pub attester: Address,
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
pub struct AttesterRegistryRepointed {
    #[topic]
    pub previous: Address,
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

#[contractevent]
#[derive(Clone, Debug)]
pub struct BalanceMismatch {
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

// ──────────────────────────── Errors ────────────────────────────

/// Codes 1-32 are the documented stable error surface (docs/error-codes.md);
/// 33 onward are appended additions, also documented there and in the
/// generated bindings catalog.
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
    /// The contract is paused; state-changing calls are rejected until an
    /// admin calls `unpause`.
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
    /// `sweep_expired` touched a work item that has not expired yet.
    WorkItemNotExpired = 18,
    /// The work item was cancelled; it cannot be claimed or re-approved.
    WorkItemCancelled = 19,
    /// The requested approval TTL is zero or exceeds the configured maximum.
    InvalidApprovalTtl = 20,
    /// The caller is neither the approver nor the admin.
    Unauthorized = 21,
    /// Accounting and custody diverged; `claim` is blocked until
    /// the admin calls `resolve_drift`.
    ReconciliationRequired = 22,
    /// A token transfer moved a different amount than requested.
    TokenBalanceMismatch = 23,
    /// No vesting grant exists for the supplied grant id.
    VestingGrantNotFound = 24,
    /// `claim_vested` ran before the grant's cliff elapsed.
    VestingNotStarted = 25,
    /// `claim_vested` found nothing vested-but-unclaimed.
    VestingNothingToClaim = 26,
    /// The grant was forfeited; only its vested remainder stays claimable.
    VestingGrantForfeited = 27,
    /// Zero total, zero duration, or a cliff longer than the duration.
    InvalidVestingSchedule = 28,
    /// The withdrawal would drain tokens reserved for vesting grants.
    VestingReservedLiability = 29,
    /// A bounded input exceeded its documented maximum length.
    InputTooLong = 30,
    /// A bounded input contains characters outside its allowed set.
    InvalidInputCharset = 31,
    /// A bounded input that must be non-empty was supplied empty.
    EmptyInput = 32,
    /// The batch is empty or larger than `MAX_BATCH_APPROVALS`.
    BatchSizeInvalid = 33,
    /// The same work item appears twice in one batch.
    DuplicateWorkItemInBatch = 34,
    /// The approval would exceed the current epoch budget.
    EpochBudgetExceeded = 35,
    /// No pending epoch configuration exists.
    NoPendingEpochConfig = 36,
    /// Epoch length or budget is invalid (zero / negative).
    InvalidEpochConfig = 23,
    /// The vesting grant does not exist.
    VestingGrantNotFound = 24,
    /// The vesting grant has already been forfeited.
    VestingGrantForfeited = 27,
    /// Nothing has vested yet, or the vested amount was already claimed.
    NothingToClaim = 27,
    /// The proposed payout rate differs from the current rate by more than
    /// the configured `max_rate_delta_bps`.
    RateDeltaExceeded = 28,
    /// The payout-rate notice/delta configuration is invalid.
    InvalidRateLimits = 29,
}

// ──────────────────────────── Contract ────────────────────────────

/// Version of the public contract interface (functions, errors, types).
pub const INTERFACE_VERSION: u32 = 2;

// Source-provenance metadata (SEP-46 `contractmetav0`); policy in
// docs/stability-policy.md.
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
    /// Initialize the pool: admin, approver, token contract,
    /// attester-registry contract and payout caps. Callable once.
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

        let registry = AttesterRegistryClient::new(&env, &attester_registry);
        let throwaway = env.current_contract_address();
        if registry.try_is_attester(&throwaway).is_err() {
            return Err(Error::InvalidRegistryWiring);
        }

        treasury::probe_token(&env, &token)?;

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
            .set(&DataKey::ReservedVesting, &0_i128);
        env.storage()
            .instance()
            .set(&DataKey::SchemaVersion, &SCHEMA_VERSION);
        env.storage()
            .instance()
            .set(&DataKey::DefaultApprovalTtl, &DEFAULT_APPROVAL_TTL_SECS.get());
        env.storage()
            .instance()
            .set(&DataKey::MaxApprovalTtl, &DEFAULT_MAX_APPROVAL_TTL_SECS.get());

        Initialized { admin }.publish(&env);
        Ok(())
    }

    // ── Configuration getters ──

    /// Return the current admin address.
    pub fn get_admin(env: Env) -> Result<Address, Error> {
        admin::admin(&env)
    }

    /// Return the current approver address.
    pub fn get_approver(env: Env) -> Result<Address, Error> {
        admin::approver(&env)
    }

    /// Return the configured token contract address.
    pub fn get_token(env: Env) -> Result<Address, Error> {
        treasury::token(&env)
    }

    /// Return the configured attester-registry contract address.
    pub fn get_attester_registry(env: Env) -> Result<Address, Error> {
        admin::attester_registry(&env)
    }

    /// Return the per-claim payout cap.
    pub fn get_max_per_claim(env: Env) -> Result<i128, Error> {
        admin::require_initialized(&env)?;
        Ok(env
            .storage()
            .instance()
            .get(&DataKey::MaxPerClaim)
            .unwrap_or(i128::MAX)
    }

    /// Return the per-attester cumulative claim cap.
    pub fn get_max_per_attester(env: Env) -> Result<i128, Error> {
        admin::require_initialized(&env)?;
        Ok(env
            .storage()
            .persistent()
            .get(&DataKey::MaxPerAttester)
            .unwrap_or(i128::MAX))
    }

    /// Return the cumulative amount deposited into the pool.
    pub fn get_total_deposited(env: Env) -> Result<i128, Error> {
        admin::require_initialized(&env)?;
        Ok(admin::total_deposited(&env))
    }

    /// Return the cumulative amount paid out or withdrawn from the pool.
    pub fn get_total_paid(env: Env) -> Result<i128, Error> {
        admin::require_initialized(&env)?;
        Ok(admin::total_paid(&env))
    }

    /// Whether the contract is paused.
    pub fn is_paused(env: Env) -> bool {
        admin::is_paused(&env)
    }

    /// Whether a work item has been approved.
    pub fn is_work_item_approved(env: Env, work_item_id: BytesN<32>) -> bool {
        work_items::has(&env, &work_item_id)
    }

    /// Whether a work item has been claimed.
    pub fn is_work_item_claimed(env: Env, work_item_id: BytesN<32>) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::WorkItemClaimed(work_item_id))
    }

    /// Return the work item details, if approved.
    pub fn get_work_item(env: Env, work_item_id: BytesN<32>) -> Option<WorkItem> {
        work_items::get(&env, &work_item_id)
    }

    /// Return the bounded metadata attached to a work item, if any.
    pub fn get_work_item_metadata(env: Env, work_item_id: BytesN<32>) -> Option<Bytes> {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemMetadata(work_item_id))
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
        admin::propose_admin(&env, new_admin)
    }

    /// Accept the proposed admin transfer. Requires pending-admin auth.
    pub fn accept_admin(env: Env) -> Result<(), Error> {
        admin::accept_admin(&env)
    }

    // ── Admin: configuration ──

    /// Set the approver address. Requires admin auth.
    pub fn set_approver(env: Env, new_approver: Address) -> Result<(), Error> {
        admin::set_approver(&env, new_approver)
    }

    /// Change the attester-registry contract. Requires admin auth.
    pub fn set_attester_registry(env: Env, new_registry: Address) -> Result<(), Error> {
        admin::set_attester_registry(&env, new_registry)
    }

    /// Set the per-claim payout cap. Requires admin auth.
    pub fn set_max_per_claim(env: Env, max: i128) -> Result<(), Error> {
        admin::set_max_per_claim(&env, max)
    }

    /// Set the per-attester cumulative claim cap. Requires admin auth.
    pub fn set_max_per_attester(env: Env, max: i128) -> Result<(), Error> {
        admin::set_max_per_attester(&env, max)
    }

    /// Set the default and maximum approval TTL in seconds. Requires admin
    /// auth; applies to new approvals only.
    pub fn set_approval_ttl(env: Env, default_ttl: u64, max_ttl: u64) -> Result<(), Error> {
        work_items::set_approval_ttl(&env, default_ttl, max_ttl)
    }

    /// Return `(default_ttl_secs, max_ttl_secs)` for approvals.
    pub fn get_approval_ttl(env: Env) -> (u64, u64) {
        work_items::approval_ttl(&env)
    }

    // ── Admin: fund / withdraw / reconciliation ──

    /// Deposit `amount` tokens from the admin into the pool.
    pub fn fund(env: Env, amount: i128) -> Result<(), Error> {
        admin::fund(&env, amount)
    }

    /// Withdraw `amount` tokens to `to`. Reserved vesting liabilities are
    /// excluded from the withdrawable balance. Requires admin auth.
    pub fn withdraw(env: Env, to: Address, amount: i128) -> Result<(), Error> {
        admin::withdraw(&env, &to, amount)
    }

    /// Compare internal accounting with the pool's actual token balance.
    pub fn reconcile(env: Env) -> Result<Reconciliation, Error> {
        admin::reconciliation(&env)
    }

    /// Whether a balance mismatch is blocking `claim`.
    pub fn is_drift_detected(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::DriftDetected)
            .unwrap_or(false)
    }

    /// Accept the observed token balance as the new accounting baseline and
    /// unblock `claim`. Requires admin auth.
    pub fn resolve_drift(env: Env) -> Result<Reconciliation, Error> {
        admin::resolve_drift(&env)
    }

    /// Read-only self-diagnostic (solvency, accounting, epoch budget,
    /// schedule-version monotonicity, pause/role consistency).
    pub fn check_invariants(env: Env) -> InvariantReport {
        admin::check_invariants(&env)
    }

    // ── Pause ──

    /// Pause state-changing operations. Requires admin auth.
    pub fn pause(env: Env) -> Result<(), Error> {
        admin::pause(&env)
    }

    /// Resume state-changing operations. Requires admin auth.
    pub fn unpause(env: Env) -> Result<(), Error> {
        admin::unpause(&env)
    }

    // ── Approver: work items ──

    /// Approve a work item for `attester` with an explicit payout amount.
    /// Requires approver auth.
    pub fn approve_work_item(
        env: Env,
        work_item_id: BytesN<32>,
        attester: Address,
        payout_amount: i128,
    ) -> Result<(), Error> {
        work_items::approve(&env, &work_item_id, &attester, payout_amount, 0, None)
    }

    /// Approve a work item, attaching bounded printable-ASCII metadata.
    /// Requires approver auth.
    pub fn approve_work_item_with_metadata(
        env: Env,
        work_item_id: BytesN<32>,
        attester: Address,
        payout_amount: i128,
        metadata: Bytes,
    ) -> Result<(), Error> {
        treasury::validate_metadata(&env, &metadata)?;
        work_items::approve(
            &env,
            &work_item_id,
            &attester,
            payout_amount,
            0,
            Some(metadata),
        )
    }

    /// Approve up to `MAX_BATCH_APPROVALS` work items in one transaction.
    /// All-or-nothing; the first invalid entry aborts the batch with
    /// contract error `BATCH_ERROR_BASE + index * 100 + inner_code`.
    pub fn approve_work_items(
        env: Env,
        items: Vec<ApprovalInput>,
    ) -> Result<Vec<BytesN<32>>, soroban_sdk::Error> {
        work_items::approve_batch(&env, items)
    }

    /// Approve a work item priced from the payout schedule entry for
    /// (`work_type`, `region_class`), recording the schedule version used.
    pub fn approve_scheduled_work_item(
        env: Env,
        work_item_id: BytesN<32>,
        attester: Address,
        work_type: u32,
        region_class: u32,
    ) -> Result<(), Error> {
        let rate = work_items::payout_rate(&env, work_type, region_class)
            .ok_or(Error::ScheduleEntryNotFound)?;
        work_items::approve(
            &env,
            &work_item_id,
            &attester,
            rate.amount,
            rate.version,
            None,
        )
    }

    /// Payout-schedule version a work item was priced with (`0` = override).
    pub fn get_work_item_schedule_version(env: Env, work_item_id: BytesN<32>) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemScheduleVersion(work_item_id))
            .unwrap_or(0)
    }

    // ── Payout schedule (timelocked) ──

    /// Minimum notice (seconds) before a proposed payout-rate change applies.
    pub fn get_min_notice_secs(env: Env) -> u64 {
        Self::min_notice_secs(&env)
    }

    /// Maximum absolute payout-rate delta, in basis points.
    pub fn get_max_rate_delta_bps(env: Env) -> u32 {
        Self::max_rate_delta_bps(&env)
    }

    /// Set the payout-rate notice and delta limits. Requires admin auth.
    /// `min_notice_secs` must be positive and `max_rate_delta_bps` must be
    /// at most 10_000 (100%). Applies to proposals made after this call.
    pub fn set_payout_rate_limits(
        env: Env,
        min_notice_secs: u64,
        max_rate_delta_bps: u32,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        if min_notice_secs == 0 || max_rate_delta_bps as i128 > BPS_DENOMINATOR {
            return Err(Error::InvalidRateLimits);
        }
        env.storage()
            .instance()
            .set(&DataKey::MinNoticeSecs, &min_notice_secs);
        env.storage()
            .instance()
            .set(&DataKey::MaxRateDeltaBps, &max_rate_delta_bps);
        Ok(())
    }

    /// Propose a payout amount for (`work_type`, `region_class`). Takes
    /// effect only after the configured minimum notice via
    /// `apply_payout_rate`. Requires admin auth. Emits `PayoutRateProposed`
    /// with the effective time.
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
        let notice = Self::min_notice_secs(&env);
        let eta = env
            .ledger()
            .timestamp()
            .checked_add(notice)
            .ok_or(Error::ArithmeticOverflow)?;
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

    /// Apply a pending payout-schedule change once its notice elapsed.
    /// Callable by anyone. Rejects changes whose absolute delta exceeds
    /// `max_rate_delta_bps` of the current rate. Bumps the schedule version
    /// and emits `PayoutRateApplied`.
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
        let current = Self::get_payout_rate(env.clone(), work_type, region_class);
        let max_delta_bps = Self::max_rate_delta_bps(&env);
        Self::check_rate_delta(
            current.as_ref().map(|r| r.amount),
            pending.amount,
            max_delta_bps,
        )?;
        let version = Self::get_schedule_version(env.clone()) + 1;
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
        work_items::payout_rate(&env, work_type, region_class)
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

    fn min_notice_secs(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MinNoticeSecs)
            .unwrap_or(DEFAULT_MIN_NOTICE_SECS.get())
    }

    fn max_rate_delta_bps(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MaxRateDeltaBps)
            .unwrap_or(DEFAULT_MAX_RATE_DELTA_BPS)
    }

    /// Reject a rate change whose absolute delta exceeds `max_delta_bps` of
    /// the current rate. When there is no current rate (first entry), any
    /// positive amount is allowed. Arithmetic is checked and fails closed.
    fn check_rate_delta(
        current: Option<i128>,
        proposed: i128,
        max_delta_bps: u32,
    ) -> Result<(), Error> {
        let Some(current) = current else {
            return Ok(());
        };
        let delta = proposed
            .checked_sub(current)
            .ok_or(Error::ArithmeticOverflow)?
            .checked_abs()
            .ok_or(Error::ArithmeticOverflow)?;
        let allowed = current
            .checked_mul(max_delta_bps as i128)
            .ok_or(Error::ArithmeticOverflow)?
            / BPS_DENOMINATOR;
        if delta > allowed {
            return Err(Error::RateDeltaExceeded);
        }
        Ok(())
    }

    fn approve_internal(
        env: &Env,
        work_item_id: BytesN<32>,
        attester: Address,
        payout_amount: i128,
        schedule_version: u32,
    ) -> Result<(), Error> {
        let env = env.clone();
        Self::require_not_paused(&env)?;

        if items.is_empty() || items.len() > MAX_BATCH_APPROVALS {
            return Err(Error::BatchSizeInvalid.into());
        }

        let mut ctx = ApprovalCtx::load(&env)?;
        let mut seen: Map<BytesN<32>, ()> = Map::new(&env);
        let mut ids = Vec::new(&env);
        // loop-bound: MAX_BATCH_APPROVALS -- <=16 items, length checked on entry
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
            seen.set(id, ());
            ids.push_back(Self::approve_one(&env, &mut ctx, item).map_err(fail)?);
        }
        ctx.commit(&env);
        Ok(ids)
    }

    fn approve_one(
        env: &Env,
        ctx: &mut ApprovalCtx,
        item: ApprovalInput,
    ) -> Result<BytesN<32>, Error> {
        let ApprovalInput {
            record_hash,
            attester,
            payout_amount,
        } = item;

        if payout_amount <= 0 {
            return Err(Error::NonPositiveAmount);
        }
        if payout_amount > ctx.max_per_claim {
            return Err(Error::PayoutCapExceeded);
        }

        let work_item_id =
            Self::derive_work_item_id(env.clone(), record_hash.clone(), attester.clone());

        // Reject duplicate approval (and therefore attestation reuse).
        if env
            .storage()
            .persistent()
            .has(&DataKey::WorkItem(work_item_id.clone()))
        {
            return Err(Error::WorkItemAlreadyApproved);
        }
        .publish(&env);
        Ok(())
    }

        // Verify attester is currently allowlisted (memoized per call).
        // A misbehaving registry (trap, wrong type, budget exhaustion) must
        // fail closed with a typed error, never trap and never fail open.
        let allowed = match ctx.allowlisted.get(attester.clone()) {
            Some(v) => v,
            None => {
                let v = match AttesterRegistryClient::new(env, &ctx.attester_registry)
                    .try_is_attester(&attester)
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
        env.storage()
            .instance()
            .set(&DataKey::ProposalTtl, &seconds);
        Ok(())
    }

        // Proof of work: an active attestation by this attester. A
        // misbehaving registry fails closed with a typed error.
        let status = match AttestationRegistryClient::new(env, &ctx.attestation_registry)
            .try_get_attester_attestation_status(&record_hash, &attester)
        {
            Ok(Ok(s)) => s,
            _ => return Err(Error::DependencyError),
        };
        if status != AttesterAttestationStatus::Active {
            return Err(Error::AttestationNotActive);
        }

        // Epoch budget (pure arithmetic; overflow fails closed).
        if let Some(epoch) = ctx.epoch.as_mut() {
            let next = accounting::epoch_check(epoch.approved, payout_amount, epoch.available)
                .map_err(|_| Error::EpochBudgetExceeded)?;
            epoch.approved = next;
        }
        .publish(&env);

        let work_item = WorkItem {
            attester: attester.clone(),
            payout_amount,
            programme,
            endorsements,
            expires_at,
        };
        env.storage()
            .persistent()
            .get(&DataKey::WorkItemCancelled(work_item_id))
    }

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

        WorkItemApproved {
            work_item_id: work_item_id.clone(),
            attester,
            payout_amount,
        }
        .publish(env);

        Ok(work_item_id)
    }

    // ── Admin: attestation registry ──

    /// Propose an epoch budget. Applies via `apply_epoch_config` after
    /// `EPOCH_CONFIG_DELAY`. Requires admin auth.
    pub fn propose_epoch_config(
        env: Env,
        epoch_length: u64,
        epoch_budget: i128,
        rollover: bool,
    ) -> Result<(), Error> {
        epochs::propose(&env, epoch_length, epoch_budget, rollover)
    }

    /// Apply the pending epoch budget after its delay. Callable by anyone.
    pub fn apply_epoch_config(env: Env) -> Result<(), Error> {
        epochs::apply(&env)
    }

    /// The active epoch configuration, if any.
    pub fn get_epoch_config(env: Env) -> Option<EpochConfig> {
        env.storage().instance().get(&DataKey::EpochConfig)
    }

    /// The pending epoch configuration, if any.
    pub fn get_pending_epoch_config(env: Env) -> Option<PendingEpochConfig> {
        env.storage().instance().get(&DataKey::PendingEpochConfig)
    }

    /// Amount approved in the epoch starting at `epoch_start` (the current
    /// epoch counter is returned for any historical start).
    pub fn get_epoch_approved(env: Env, epoch_start: u64) -> i128 {
        let _ = epoch_start;
        epochs::approved(&env)
    }

    /// Remaining approval budget in the current epoch under the config in
    /// force for that epoch, or `None` when no epoch budget is configured.
    pub fn get_epoch_remaining(env: Env) -> Option<i128> {
        epochs::remaining(&env)
    }

    // ── Attester: payout recipient (#850) ──

    /// Designate the address receiving this attester's payouts. Requires
    /// the attester identity key's auth (a delegated session key cannot
    /// satisfy it); the change takes effect only after
    /// `PAYOUT_ADDRESS_DELAY` and can be cancelled until then.
    pub fn set_payout_address(
        env: Env,
        attester: Address,
        recipient: Address,
    ) -> Result<(), Error> {
        work_items::set_payout_address(&env, &attester, &recipient)
    }

    /// Cancel this attester's pending payout-address change. Requires the
    /// attester identity key's auth.
    pub fn cancel_payout_address_change(env: Env, attester: Address) -> Result<(), Error> {
        work_items::cancel_payout_address_change(&env, &attester)
    }

    /// The address that would receive `attester`'s payout right now.
    pub fn get_payout_address(env: Env, attester: Address) -> Address {
        work_items::resolve_payout(&env, &attester, env.ledger().timestamp())
            .unwrap_or(attester)
    }

    /// The attester's payout binding, including any pending change.
    pub fn get_payout_binding(env: Env, attester: Address) -> Option<PayoutBinding> {
        env.storage()
            .persistent()
            .get(&DataKey::PayoutBinding(attester))
    }

    /// Whether `attester` can currently receive pool-token payouts.
    pub fn can_receive(env: Env, attester: Address) -> bool {
        treasury::can_receive(&env, &attester)
    }

    // ── Attester: claim ──

    /// Claim the payout of an approved, unexpired work item. Requires the
    /// approved attester's auth and pays the delayed payout binding,
    /// defaulting to the attester itself.
    pub fn claim(env: Env, work_item_id: BytesN<32>) -> Result<(), Error> {
        work_items::claim(&env, &work_item_id)
    }

    /// Return expired approvals to the available budget. Permissionless,
    /// bounded by `limit` and resumable via the returned next cursor (#851).
    pub fn sweep_expired(env: Env, cursor: u64, limit: u32) -> Result<Option<u64>, Error> {
        work_items::sweep_expired(&env, cursor, limit)
    }

    /// Permissionless TTL bump for instance storage, rate-limited by
    /// `TOUCH_MIN_INTERVAL`.
    pub fn touch(env: Env) -> Result<(), Error> {
        admin::touch(&env)
    }

    // ── Vesting grants ──

    /// Create a linearly vesting retention grant, reserving `total` in the
    /// pool. Requires admin auth.
    pub fn create_vesting_grant(
        env: Env,
        attester: Address,
        total: i128,
        start: u64,
        cliff: u64,
        duration: u64,
    ) -> Result<BytesN<32>, Error> {
        vesting::create(&env, &attester, total, start, cliff, duration)
    }

    /// The vesting grant with the given id, if it exists.
    pub fn get_vesting_grant(env: Env, grant_id: BytesN<32>) -> Option<VestingGrant> {
        vesting::get(&env, &grant_id)
    }

    /// The amount of a grant vested at the current ledger time.
    pub fn get_vested_amount(env: Env, grant_id: BytesN<32>) -> Result<i128, Error> {
        vesting::vested_now(&env, &grant_id)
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
        env.storage().persistent().set(
            &DataKey::WorkItemScheduleVersion(work_item_id.clone()),
            &schedule_version,
        );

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

    /// Forfeit the unvested remainder of a grant back to the pool. Requires
    /// admin auth; the vested remainder stays claimable.
    pub fn forfeit_vesting_grant(env: Env, grant_id: BytesN<32>) -> Result<(), Error> {
        vesting::forfeit(&env, &grant_id)
    }

    /// Total unclaimed vesting liability reserved in the pool.
    pub fn get_reserved_vesting(env: Env) -> i128 {
        vesting::reserved_total(&env)
    }
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod invariants_test;
#[cfg(test)]
mod time_test;
#[cfg(test)]
mod stateful_test;
#[cfg(test)]
mod fuzz_test;
#[cfg(all(test, feature = "nightly"))]
mod nightly_fuzz_test;

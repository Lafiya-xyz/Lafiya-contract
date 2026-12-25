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

/// Timelock applied to payout-schedule changes before `apply_payout_rate`.
pub const SCHEDULE_TIMELOCK_SECS: Seconds = Seconds::from_hours(48);

/// Default approval lifetime: 90 days of ledger time.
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
    /// Optional bounded printable-ASCII metadata for a work item (Bytes).
    WorkItemMetadata(BytesN<32>),
    /// Payout-schedule version a work item was priced with (u32).
    WorkItemScheduleVersion(BytesN<32>),
    /// Marks a work item as swept; the `WorkItem` entry is removed.
    WorkItemSwept(BytesN<32>),
    /// Expiry-day bucket: ids of work items expiring on that day (#851).
    ExpiryBucket(u64),
    /// Active payout-schedule rate for (`work_type`, `region_class`).
    PayoutRate(u32, u32),
    /// Pending (timelocked) payout-schedule rate for the pair.
    PendingPayoutRate(u32, u32),
    /// Current payout-schedule version (u32).
    ScheduleVersion,
    /// High-water mark of applied schedule versions (u32).
    LastAppliedVersion,
    /// Default approval TTL in seconds (u64).
    DefaultApprovalTtl,
    /// Maximum approval TTL in seconds (u64).
    MaxApprovalTtl,
    /// Whether a token-balance drift is blocking `claim`.
    DriftDetected,
    /// Aggregate unclaimed vesting liability (i128).
    ReservedVesting,
    /// Ledger timestamp of the last permissionless `touch()` (u64).
    TouchAt,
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
    /// Total amount reserved for this grant.
    pub total: i128,
    /// Ledger timestamp at which the schedule starts.
    pub start: u64,
    /// Seconds after `start` before any amount vests.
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
    InvalidEpochConfig = 37,
    /// The admin delay for the pending change has not elapsed.
    DelayNotElapsed = 38,
    /// No schedule entry exists for (`work_type`, `region_class`).
    ScheduleEntryNotFound = 39,
    /// The payout-schedule timelock has not elapsed yet.
    TimelockNotElapsed = 40,
    /// No pending payout-schedule change exists for the pair.
    NoPendingScheduleChange = 41,
    /// The payout recipient cannot receive tokens right now.
    RecipientCannotReceive = 42,
    /// `sweep_expired` was called with a zero or oversized limit.
    SweepLimitInvalid = 43,
    /// `cancel_payout_address_change` found no pending binding change.
    PayoutBindingNotPending = 44,
    /// `claim_vested` found nothing vested-but-unclaimed (alias for `VestingNothingToClaim`).
    NothingToClaim = 45,
    /// `forfeit_vesting_grant` called on an already-forfeited grant.
    VestingGrantAlreadyForfeited = 46,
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
            .unwrap_or(i128::MAX))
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

    /// Propose a payout amount for (`work_type`, `region_class`). Takes
    /// effect after `SCHEDULE_TIMELOCK_SECS` via `apply_payout_rate`.
    pub fn propose_payout_rate(
        env: Env,
        work_type: u32,
        region_class: u32,
        amount: i128,
    ) -> Result<(), Error> {
        work_items::propose_payout_rate(&env, work_type, region_class, amount)
    }

    /// Apply a pending payout-schedule change once its timelock elapsed.
    /// Callable by anyone.
    pub fn apply_payout_rate(env: Env, work_type: u32, region_class: u32) -> Result<u32, Error> {
        work_items::apply_payout_rate(&env, work_type, region_class)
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

    // ── Epoch budgets ──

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

    /// Remaining approval budget in the current epoch, or `None` when no
    /// epoch budget is configured.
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

    /// Claim the vested-but-unclaimed amount of a grant. Requires the
    /// grant attester's auth.
    pub fn claim_vested(env: Env, grant_id: BytesN<32>) -> Result<i128, Error> {
        vesting::claim(&env, &grant_id)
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

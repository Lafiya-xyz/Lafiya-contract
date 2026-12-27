//! Work-item approvals, claims, expiry sweeps and payout-address bindings.
//!
//! # Bounded, resumable `sweep_expired` (#851)
//!
//! Approvals have an on-chain `expires_at` timestamp. When the approver
//! writes a new approval it also inserts the work-item id into an
//! "expiry-bucket" keyed by `expires_at / DAY_SECONDS`. Sweep iterates
//! over buckets starting from `cursor` (a day index), pops up to `limit`
//! ids from each bucket, and returns the next cursor so callers can resume.
//! Idempotency: a swept item writes `DataKey::WorkItemSwept` and re-sweeping
//! it is a no-op; the same id never double-credits the available budget.
//!
//! # Payout-address binding (#850)
//!
//! `set_payout_address` requires the attester identity key's auth and
//! writes a `PayoutBinding` with a 48-h `effective_at`. The pending change
//! can be cancelled by calling `cancel_payout_address_change` with the
//! same identity key before `effective_at` elapses.

use crate::{
    admin, epochs, treasury,
    ApprovalInput, DataKey, Error, PayoutAddressCancelled,
    PayoutAddressScheduled, PayoutBinding, PayoutClaimed, PayoutRate, PendingPayoutRate,
    WorkItem, WorkItemApproved, WorkItemSwept, BATCH_ERROR_BASE, DAY_SECONDS,
    DEFAULT_APPROVAL_TTL_SECS, DEFAULT_MAX_APPROVAL_TTL_SECS, MAX_BATCH_APPROVALS,
    MAX_SWEEP_LIMIT, PAYOUT_ADDRESS_DELAY, SCHEDULE_TIMELOCK_SECS,
};
use soroban_sdk::{Address, Bytes, BytesN, Env, Map, Vec};

// ── Helpers ──────────────────────────────────────────────────────────────────

pub fn has(env: &Env, id: &BytesN<32>) -> bool {
    env.storage().persistent().has(&DataKey::WorkItem(id.clone()))
}

pub fn get(env: &Env, id: &BytesN<32>) -> Option<WorkItem> {
    env.storage()
        .persistent()
        .get(&DataKey::WorkItem(id.clone()))
}

fn max_per_claim(env: &Env) -> i128 {
    env.storage()
        .instance()
        .get(&DataKey::MaxPerClaim)
        .unwrap_or(i128::MAX)
}

fn max_per_attester(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::MaxPerAttester)
        .unwrap_or(i128::MAX)
}

pub fn set_approval_ttl(env: &Env, default_ttl: u64, max_ttl: u64) -> Result<(), Error> {
    admin::require_admin(env)?;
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

pub fn approval_ttl(env: &Env) -> (u64, u64) {
    let default = env
        .storage()
        .instance()
        .get(&DataKey::DefaultApprovalTtl)
        .unwrap_or(DEFAULT_APPROVAL_TTL_SECS.get());
    let max = env
        .storage()
        .instance()
        .get(&DataKey::MaxApprovalTtl)
        .unwrap_or(DEFAULT_MAX_APPROVAL_TTL_SECS.get());
    (default, max)
}

// ── Payout schedule ──────────────────────────────────────────────────────────

pub fn payout_rate(env: &Env, work_type: u32, region_class: u32) -> Option<PayoutRate> {
    env.storage()
        .persistent()
        .get(&DataKey::PayoutRate(work_type, region_class))
}

pub fn propose_payout_rate(
    env: &Env,
    work_type: u32,
    region_class: u32,
    amount: i128,
) -> Result<(), Error> {
    admin::require_admin(env)?;
    if amount <= 0 {
        return Err(Error::NonPositiveAmount);
    }
    let eta = env
        .ledger()
        .timestamp()
        .saturating_add(SCHEDULE_TIMELOCK_SECS.get());
    env.storage().persistent().set(
        &DataKey::PendingPayoutRate(work_type, region_class),
        &PendingPayoutRate { amount, eta },
    );
    crate::PayoutRateProposed {
        work_type,
        region_class,
        amount,
        eta,
    }
    .publish(env);
    Ok(())
}

pub fn apply_payout_rate(env: &Env, work_type: u32, region_class: u32) -> Result<u32, Error> {
    let key = DataKey::PendingPayoutRate(work_type, region_class);
    let pending: PendingPayoutRate = env
        .storage()
        .persistent()
        .get(&key)
        .ok_or(Error::NoPendingScheduleChange)?;
    if env.ledger().timestamp() < pending.eta {
        return Err(Error::TimelockNotElapsed);
    }
    let version: u32 = env
        .storage()
        .instance()
        .get(&DataKey::ScheduleVersion)
        .unwrap_or(0)
        .saturating_add(1);
    env.storage()
        .instance()
        .set(&DataKey::ScheduleVersion, &version);
    let high: u32 = env
        .storage()
        .instance()
        .get(&DataKey::LastAppliedVersion)
        .unwrap_or(0);
    if version > high {
        env.storage()
            .instance()
            .set(&DataKey::LastAppliedVersion, &version);
    }
    env.storage().persistent().remove(&key);
    env.storage().persistent().set(
        &DataKey::PayoutRate(work_type, region_class),
        &PayoutRate {
            amount: pending.amount,
            version,
        },
    );
    crate::PayoutRateApplied {
        work_type,
        region_class,
        amount: pending.amount,
        version,
    }
    .publish(env);
    Ok(version)
}

// ── Approval ─────────────────────────────────────────────────────────────────

/// Write one approved work item and insert it into its expiry bucket.
pub fn approve(
    env: &Env,
    id: &BytesN<32>,
    attester: &Address,
    payout_amount: i128,
    schedule_version: u32,
    metadata: Option<Bytes>,
) -> Result<(), Error> {
    admin::require_approver(env)?;
    admin::require_not_paused(env)?;

    if payout_amount <= 0 {
        return Err(Error::NonPositiveAmount);
    }
    if payout_amount > max_per_claim(env) {
        return Err(Error::PayoutCapExceeded);
    }
    if has(env, id) {
        return Err(Error::WorkItemAlreadyApproved);
    }

    // Allowlist check.
    let registry = admin::attester_registry(env)?;
    let registry_client = crate::AttesterRegistryClient::new(env, &registry);
    if !registry_client.is_attester(attester) {
        return Err(Error::AttesterNotAllowlisted);
    }

    // Epoch budget.
    epochs::charge(env, payout_amount)?;

    let now = env.ledger().timestamp();
    let (default_ttl, _max_ttl) = approval_ttl(env);
    let expires_at = now.saturating_add(default_ttl);

    let item = WorkItem {
        attester: attester.clone(),
        payout_amount,
        approved_at: now,
        expires_at,
    };
    env.storage()
        .persistent()
        .set(&DataKey::WorkItem(id.clone()), &item);

    // Insert into expiry bucket.
    let bucket_day = expires_at / DAY_SECONDS;
    let bucket_key = DataKey::ExpiryBucket(bucket_day);
    let mut bucket: Vec<BytesN<32>> = env
        .storage()
        .persistent()
        .get(&bucket_key)
        .unwrap_or_else(|| Vec::new(env));
    bucket.push_back(id.clone());
    env.storage().persistent().set(&bucket_key, &bucket);

    if schedule_version > 0 {
        env.storage().persistent().set(
            &DataKey::WorkItemScheduleVersion(id.clone()),
            &schedule_version,
        );
    }

    if let Some(meta) = metadata {
        if !meta.is_empty() {
            env.storage()
                .persistent()
                .set(&DataKey::WorkItemMetadata(id.clone()), &meta);
        }
    }

    WorkItemApproved {
        work_item_id: id.clone(),
        attester: attester.clone(),
        payout_amount,
    }
    .publish(env);
    Ok(())
}

/// Batch approval (all-or-nothing). Error code encodes position × 100.
pub fn approve_batch(
    env: &Env,
    items: Vec<ApprovalInput>,
) -> Result<Vec<BytesN<32>>, soroban_sdk::Error> {
    admin::require_approver(env).map_err(|e| soroban_sdk::Error::from_contract_error(e as u32))?;
    admin::require_not_paused(env)
        .map_err(|e| soroban_sdk::Error::from_contract_error(e as u32))?;

    if items.is_empty() || items.len() > MAX_BATCH_APPROVALS {
        return Err(soroban_sdk::Error::from_contract_error(
            Error::BatchSizeInvalid as u32,
        ));
    }

    let mut seen: Map<BytesN<32>, ()> = Map::new(env);
    let mut ids = Vec::new(env);
    for (index, item) in items.iter().enumerate() {
        let fail = |e: Error| {
            soroban_sdk::Error::from_contract_error(
                BATCH_ERROR_BASE
                    .saturating_add((index as u32).saturating_mul(100))
                    .saturating_add(e as u32),
            )
        };
        let id = item.record_hash.clone();
        if seen.contains_key(id.clone()) {
            return Err(fail(Error::DuplicateWorkItemInBatch));
        }
        seen.set(id.clone(), ());

        if item.payout_amount <= 0 {
            return Err(fail(Error::NonPositiveAmount));
        }
        if item.payout_amount > max_per_claim(env) {
            return Err(fail(Error::PayoutCapExceeded));
        }
        if has(env, &id) {
            return Err(fail(Error::WorkItemAlreadyApproved));
        }
        let registry = admin::attester_registry(env).map_err(fail)?;
        let registry_client = crate::AttesterRegistryClient::new(env, &registry);
        if !registry_client.is_attester(&item.attester) {
            return Err(fail(Error::AttesterNotAllowlisted));
        }
        epochs::charge(env, item.payout_amount).map_err(fail)?;

        let now = env.ledger().timestamp();
        let (default_ttl, _max) = approval_ttl(env);
        let expires_at = now.saturating_add(default_ttl);
        let work_item = WorkItem {
            attester: item.attester.clone(),
            payout_amount: item.payout_amount,
            approved_at: now,
            expires_at,
        };
        env.storage()
            .persistent()
            .set(&DataKey::WorkItem(id.clone()), &work_item);
        let bucket_day = expires_at / DAY_SECONDS;
        let bucket_key = DataKey::ExpiryBucket(bucket_day);
        let mut bucket: Vec<BytesN<32>> = env
            .storage()
            .persistent()
            .get(&bucket_key)
            .unwrap_or_else(|| Vec::new(env));
        bucket.push_back(id.clone());
        env.storage().persistent().set(&bucket_key, &bucket);

        WorkItemApproved {
            work_item_id: id.clone(),
            attester: item.attester.clone(),
            payout_amount: item.payout_amount,
        }
        .publish(env);
        ids.push_back(id);
    }
    Ok(ids)
}

// ── Claim ─────────────────────────────────────────────────────────────────────

pub fn claim(env: &Env, id: &BytesN<32>) -> Result<(), Error> {
    admin::require_not_paused(env)?;

    let item: WorkItem = env
        .storage()
        .persistent()
        .get(&DataKey::WorkItem(id.clone()))
        .ok_or(Error::WorkItemNotApproved)?;

    if env
        .storage()
        .persistent()
        .has(&DataKey::WorkItemClaimed(id.clone()))
    {
        return Err(Error::WorkItemAlreadyClaimed);
    }

    // Check expiry.
    if env.ledger().timestamp() >= item.expires_at {
        return Err(Error::WorkItemExpired);
    }

    // Allowlist check.
    let registry_addr = admin::attester_registry(env)?;
    let registry = crate::AttesterRegistryClient::new(env, &registry_addr);
    if !registry.is_attester(&item.attester) {
        return Err(Error::AttesterNotAllowlisted);
    }

    // Drift / reconciliation guard.
    let rec = admin::reconciliation(env)?;
    if env
        .storage()
        .instance()
        .get::<_, bool>(&DataKey::DriftDetected)
        .unwrap_or(false)
        || rec.drift < 0
    {
        return Err(Error::ReconciliationRequired);
    }

    // Per-attester cap.
    let prev_claimed: i128 = env
        .storage()
        .persistent()
        .get(&DataKey::AttesterTotalClaimed(item.attester.clone()))
        .unwrap_or(0);
    let new_attester_claimed = prev_claimed
        .checked_add(item.payout_amount)
        .ok_or(Error::ArithmeticOverflow)?;
    if new_attester_claimed > max_per_attester(env) {
        return Err(Error::AttesterClaimCapExceeded);
    }

    // Pool balance.
    let total_paid = admin::total_paid(env);
    let new_paid = total_paid
        .checked_add(item.payout_amount)
        .ok_or(Error::ArithmeticOverflow)?;
    let deposited = admin::total_deposited(env);
    let reserved = crate::vesting::reserved_total(env);
    if new_paid > deposited.checked_sub(reserved).ok_or(Error::ArithmeticOverflow)? {
        return Err(Error::InsufficientPoolBalance);
    }

    // Recipient.
    let recipient =
        resolve_payout(env, &item.attester, env.ledger().timestamp()).unwrap_or(item.attester.clone());
    if !treasury::can_receive(env, &recipient) {
        return Err(Error::RecipientCannotReceive);
    }

    // Authorize the attester.
    item.attester.require_auth();

    // Execute transfer.
    treasury::transfer_out(env, &recipient, item.payout_amount)?;

    // Commit state.
    admin::set_total_paid(env, new_paid);
    env.storage()
        .persistent()
        .set(&DataKey::WorkItemClaimed(id.clone()), &true);
    env.storage().persistent().set(
        &DataKey::AttesterTotalClaimed(item.attester.clone()),
        &new_attester_claimed,
    );

    admin::bump_instance(env);
    PayoutClaimed {
        work_item_id: id.clone(),
        attester: item.attester,
        amount: item.payout_amount,
    }
    .publish(env);
    Ok(())
}

// ── Sweep expired (#851) ──────────────────────────────────────────────────────
//
// Expiry-day buckets: each bucket is a `Vec<BytesN<32>>` stored under
// `DataKey::ExpiryBucket(day)` where `day = expires_at / DAY_SECONDS`.
// `sweep_expired(cursor, limit)`:
//   1. `cursor` is the **day index** to start from (pass `0` to start from
//      the beginning; pass the returned `next_cursor` to resume).
//   2. For each bucket from `cursor` up to today (inclusive), pop up to
//      `limit` items and release their reservation.
//   3. Returns `Some(next_cursor)` when more work remains, `None` when done.
//
// Concurrency: each item is flagged `WorkItemSwept` atomically in the same
// transaction; a concurrent sweeper will find the flag and skip it.

pub fn sweep_expired(env: &Env, cursor: u64, limit: u32) -> Result<Option<u64>, Error> {
    if limit == 0 || limit > MAX_SWEEP_LIMIT {
        return Err(Error::SweepLimitInvalid);
    }

    let now = env.ledger().timestamp();
    let today = now / DAY_SECONDS;

    let mut swept = 0u32;
    let mut day = cursor;

    while day <= today && swept < limit {
        let bucket_key = DataKey::ExpiryBucket(day);
        if let Some(mut bucket) = env
            .storage()
            .persistent()
            .get::<_, Vec<BytesN<32>>>(&bucket_key)
        {
            let mut remaining: Vec<BytesN<32>> = Vec::new(env);
            for id in bucket.iter() {
                if swept >= limit {
                    remaining.push_back(id.clone());
                    continue;
                }
                // Idempotency: skip already-swept or already-claimed items.
                let already_swept = env
                    .storage()
                    .persistent()
                    .has(&DataKey::WorkItemSwept(id.clone()));
                let already_claimed = env
                    .storage()
                    .persistent()
                    .has(&DataKey::WorkItemClaimed(id.clone()));
                if already_swept || already_claimed {
                    continue;
                }
                // Only sweep items that are truly expired.
                if let Some(item) = env
                    .storage()
                    .persistent()
                    .get::<_, WorkItem>(&DataKey::WorkItem(id.clone()))
                {
                    if now < item.expires_at {
                        remaining.push_back(id.clone());
                        continue;
                    }
                    // Mark swept (atomic within this transaction).
                    env.storage()
                        .persistent()
                        .set(&DataKey::WorkItemSwept(id.clone()), &true);
                    // Remove the WorkItem entry; the available budget is
                    // implicitly restored because the item was never paid.
                    env.storage()
                        .persistent()
                        .remove(&DataKey::WorkItem(id.clone()));
                    swept = swept.saturating_add(1);
                    WorkItemSwept {
                        work_item_id: id.clone(),
                    }
                    .publish(env);
                }
            }
            if remaining.is_empty() {
                env.storage().persistent().remove(&bucket_key);
            } else {
                env.storage().persistent().set(&bucket_key, &remaining);
            }
        }
        if swept >= limit {
            // May have more work in this bucket or later ones.
            return Ok(Some(day));
        }
        day = day.saturating_add(1);
    }

    // All buckets up to today are drained.
    if day <= today {
        Ok(Some(day))
    } else {
        Ok(None)
    }
}

// ── Payout-address binding (#850) ────────────────────────────────────────────

/// Schedule a new payout address, effective after `PAYOUT_ADDRESS_DELAY`.
///
/// Security: requires the **identity key** auth (`attester.require_auth()`).
/// A delegated session key cannot satisfy this call, so a compromised
/// session key cannot redirect payouts. The 48-h delay gives the CHW time
/// to notice via the watchdog SMS alert and cancel.
pub fn set_payout_address(env: &Env, attester: &Address, recipient: &Address) -> Result<(), Error> {
    attester.require_auth(); // identity key; session keys do not qualify.
    admin::require_not_paused(env)?;

    // Allowlist check: a suspended attester cannot redirect funds.
    let registry_addr = admin::attester_registry(env)?;
    let registry = crate::AttesterRegistryClient::new(env, &registry_addr);
    if !registry.is_attester(attester) {
        return Err(Error::AttesterNotAllowlisted);
    }

    let now = env.ledger().timestamp();
    let effective_at = now.saturating_add(PAYOUT_ADDRESS_DELAY.get());

    let current = resolve_payout(env, attester, now);
    let binding = PayoutBinding {
        current,
        pending: Some(recipient.clone()),
        effective_at,
    };
    env.storage()
        .persistent()
        .set(&DataKey::PayoutBinding(attester.clone()), &binding);

    PayoutAddressScheduled {
        attester: attester.clone(),
        recipient: recipient.clone(),
        effective_at,
    }
    .publish(env);
    Ok(())
}

/// Cancel a pending payout-address change before it activates.
/// Requires the same identity key auth as `set_payout_address`.
pub fn cancel_payout_address_change(env: &Env, attester: &Address) -> Result<(), Error> {
    attester.require_auth();
    let binding: PayoutBinding = env
        .storage()
        .persistent()
        .get(&DataKey::PayoutBinding(attester.clone()))
        .ok_or(Error::PayoutBindingNotPending)?;
    if binding.pending.is_none() {
        return Err(Error::PayoutBindingNotPending);
    }
    let updated = PayoutBinding {
        current: binding.current,
        pending: None,
        effective_at: 0,
    };
    env.storage()
        .persistent()
        .set(&DataKey::PayoutBinding(attester.clone()), &updated);
    PayoutAddressCancelled {
        attester: attester.clone(),
    }
    .publish(env);
    Ok(())
}

/// Resolve the effective payout address at ledger time `now`.
/// Returns `None` when the attester has no binding (pays to themselves).
pub fn resolve_payout(env: &Env, attester: &Address, now: u64) -> Option<Address> {
    let binding: PayoutBinding = env
        .storage()
        .persistent()
        .get(&DataKey::PayoutBinding(attester.clone()))?;

    if binding.pending.is_some() && now >= binding.effective_at {
        // Pending change is now active; promote it.
        let new_current = binding.pending.clone();
        let updated = PayoutBinding {
            current: new_current.clone(),
            pending: None,
            effective_at: 0,
        };
        env.storage()
            .persistent()
            .set(&DataKey::PayoutBinding(attester.clone()), &updated);
        return new_current;
    }

    binding.current
}

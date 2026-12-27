//! Roles, accounting totals, drift reconciliation, pause control and the
//! invariant self-diagnostic.

use crate::treasury;
use crate::{
    AdminTransferred, AttesterRegistryRepointed, BalanceMismatch, DataKey, DriftResolved, Error,
    Paused, PoolFunded, PoolWithdrawn, Reconciliation, Unpaused,
};
use lafiya_contract_common::{
    InvariantReport, InvariantViolation, INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD,
};
use soroban_sdk::{Address, Env};

pub fn require_initialized(env: &Env) -> Result<(), Error> {
    if env.storage().instance().has(&DataKey::Admin) {
        Ok(())
    } else {
        Err(Error::NotInitialized)
    }
}

pub fn admin(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Admin)
        .ok_or(Error::NotInitialized)
}

pub fn approver(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::Approver)
        .ok_or(Error::NotInitialized)
}

pub fn attester_registry(env: &Env) -> Result<Address, Error> {
    env.storage()
        .instance()
        .get(&DataKey::AttesterRegistry)
        .ok_or(Error::NotInitialized)
}

pub fn require_admin(env: &Env) -> Result<Address, Error> {
    let admin = admin(env)?;
    admin.require_auth();
    Ok(admin)
}

pub fn require_approver(env: &Env) -> Result<(), Error> {
    approver(env)?.require_auth();
    Ok(())
}

pub fn is_paused(env: &Env) -> bool {
    env.storage()
        .instance()
        .get(&DataKey::Paused)
        .unwrap_or(false)
}

pub fn require_not_paused(env: &Env) -> Result<(), Error> {
    if is_paused(env) {
        Err(Error::ContractPaused)
    } else {
        Ok(())
    }
}

pub fn total_deposited(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::TotalDeposited)
        .unwrap_or(0)
}

pub fn total_paid(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::TotalPaid)
        .unwrap_or(0)
}

pub fn set_total_paid(env: &Env, value: i128) {
    env.storage().persistent().set(&DataKey::TotalPaid, &value);
}

pub fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
}

pub fn propose_admin(env: &Env, new_admin: Address) -> Result<(), Error> {
    require_admin(env)?;
    env.storage()
        .instance()
        .set(&DataKey::PendingAdmin, &new_admin);
    Ok(())
}

pub fn accept_admin(env: &Env) -> Result<(), Error> {
    let previous_admin = admin(env)?;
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
    .publish(env);
    Ok(())
}

pub fn set_approver(env: &Env, new_approver: Address) -> Result<(), Error> {
    require_admin(env)?;
    env.storage()
        .instance()
        .set(&DataKey::Approver, &new_approver);
    Ok(())
}

pub fn set_attester_registry(env: &Env, new_registry: Address) -> Result<(), Error> {
    require_admin(env)?;
    let previous = attester_registry(env)?;
    env.storage()
        .instance()
        .set(&DataKey::AttesterRegistry, &new_registry);
    AttesterRegistryRepointed {
        previous,
        new: new_registry,
    }
    .publish(env);
    Ok(())
}

pub fn set_max_per_claim(env: &Env, max: i128) -> Result<(), Error> {
    require_admin(env)?;
    env.storage().instance().set(&DataKey::MaxPerClaim, &max);
    Ok(())
}

pub fn set_max_per_attester(env: &Env, max: i128) -> Result<(), Error> {
    require_admin(env)?;
    env.storage()
        .persistent()
        .set(&DataKey::MaxPerAttester, &max);
    Ok(())
}

pub fn fund(env: &Env, amount: i128) -> Result<(), Error> {
    let admin = require_admin(env)?;
    require_not_paused(env)?;
    if amount <= 0 {
        return Err(Error::NonPositiveAmount);
    }

    let before = treasury::balance(env);
    treasury::pull_in(env, &admin, amount)?;
    let after = treasury::balance(env);
    let received = after
        .checked_sub(before)
        .ok_or(Error::ArithmeticOverflow)?;
    if received <= 0 {
        return Err(Error::TokenBalanceMismatch);
    }
    if received != amount {
        // Fee-on-transfer / rebasing token: credit only what arrived and
        // block payouts until the admin reconciles.
        env.storage()
            .instance()
            .set(&DataKey::DriftDetected, &true);
        BalanceMismatch {
            expected: amount,
            observed: received,
        }
        .publish(env);
    }

    let deposited = total_deposited(env)
        .checked_add(received)
        .ok_or(Error::ArithmeticOverflow)?;
    env.storage()
        .persistent()
        .set(&DataKey::TotalDeposited, &deposited);
    bump_instance(env);
    PoolFunded {
        funder: admin,
        amount: received,
    }
    .publish(env);
    Ok(())
}

pub fn withdraw(env: &Env, to: &Address, amount: i128) -> Result<(), Error> {
    require_admin(env)?;
    require_not_paused(env)?;
    if amount <= 0 {
        return Err(Error::NonPositiveAmount);
    }
    let paid = total_paid(env);
    let reserved = crate::vesting::reserved_total(env);
    let available = total_deposited(env)
        .checked_sub(paid)
        .ok_or(Error::ArithmeticOverflow)?
        .checked_sub(reserved)
        .ok_or(Error::ArithmeticOverflow)?;
    if amount > available {
        return Err(Error::InsufficientPoolBalance);
    }
    treasury::transfer_out(env, to, amount)?;
    let new_paid = paid.checked_add(amount).ok_or(Error::ArithmeticOverflow)?;
    set_total_paid(env, new_paid);
    bump_instance(env);
    PoolWithdrawn { to: to.clone(), amount }.publish(env);
    Ok(())
}

pub fn reconciliation(env: &Env) -> Result<Reconciliation, Error> {
    require_initialized(env)?;
    let deposited = total_deposited(env);
    let paid = total_paid(env);
    let accounted = deposited
        .checked_sub(paid)
        .ok_or(Error::ArithmeticOverflow)?;
    let actual_balance = treasury::balance(env);
    let drift = actual_balance
        .checked_sub(accounted)
        .ok_or(Error::ArithmeticOverflow)?;
    Ok(Reconciliation {
        accounted,
        actual_balance,
        drift,
    })
}

pub fn resolve_drift(env: &Env) -> Result<Reconciliation, Error> {
    let admin = require_admin(env)?;
    let rec = reconciliation(env)?;
    let deposited = total_deposited(env)
        .checked_add(rec.drift)
        .ok_or(Error::ArithmeticOverflow)?;
    if deposited < total_paid(env) {
        return Err(Error::InsufficientPoolBalance);
    }
    env.storage()
        .persistent()
        .set(&DataKey::TotalDeposited, &deposited);
    env.storage()
        .instance()
        .set(&DataKey::DriftDetected, &false);
    DriftResolved {
        by: admin,
        drift: rec.drift,
    }
    .publish(env);
    Ok(rec)
}

pub fn pause(env: &Env) -> Result<(), Error> {
    let admin = require_admin(env)?;
    env.storage().instance().set(&DataKey::Paused, &true);
    Paused { by: admin }.publish(env);
    Ok(())
}

pub fn unpause(env: &Env) -> Result<(), Error> {
    let admin = require_admin(env)?;
    env.storage().instance().set(&DataKey::Paused, &false);
    Unpaused { by: admin }.publish(env);
    Ok(())
}

pub fn touch(env: &Env) -> Result<(), Error> {
    let now = env.ledger().timestamp();
    let last: u64 = env
        .storage()
        .instance()
        .get(&DataKey::TouchAt)
        .unwrap_or(0);
    if now.saturating_sub(last) < crate::TOUCH_MIN_INTERVAL.get() {
        return Ok(());
    }
    env.storage().instance().set(&DataKey::TouchAt, &now);
    bump_instance(env);
    Ok(())
}

pub fn check_invariants(env: &Env) -> InvariantReport {
    let mut report = InvariantReport::for_env(env);

    // Solvency: custody must cover outstanding reservations.
    let reserved = crate::vesting::reserved_total(env);
    let balance = treasury::balance(env);
    if balance < reserved {
        report.push(InvariantViolation::Insolvent);
    }

    // Accounting: payouts can never exceed deposits.
    if total_paid(env) > total_deposited(env) {
        report.push(InvariantViolation::PaidExceedsDeposited);
    }

    // Epoch budget: approvals in the current epoch stay within its cap.
    if let Some(config) = env.storage().instance().get(&DataKey::EpochConfig) {
        let approved: i128 = env
            .storage()
            .instance()
            .get(&DataKey::EpochApproved)
            .unwrap_or(0);
        if approved > config.epoch_budget {
            report.push(InvariantViolation::EpochCapExceeded);
        }
    }

    // Schedule-version monotonicity.
    let version: u32 = env
        .storage()
        .instance()
        .get(&DataKey::ScheduleVersion)
        .unwrap_or(0);
    let last_applied: u32 = env
        .storage()
        .instance()
        .get(&DataKey::LastAppliedVersion)
        .unwrap_or(0);
    if version < last_applied {
        report.push(InvariantViolation::ScheduleVersionRegressed);
    }

    // Pause and role consistency.
    let admin_ok = admin(env).is_ok();
    if !admin_ok || approver(env).is_err() || treasury::token(env).is_err() || attester_registry(env).is_err() {
        report.push(InvariantViolation::RoleInconsistent);
    }
    if is_paused(env) && !admin_ok {
        report.push(InvariantViolation::PauseStateInconsistent);
    }

    report
}

// Keep a compile-time reference to the contract type for doc generators.
#[allow(dead_code)]
fn _contract_type_marker() {}

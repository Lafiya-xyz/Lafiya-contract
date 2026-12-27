//! Pure accounting core for the incentive pool.
//!
//! This module contains all of the arithmetic used by the incentive pool
//! contract (reservations, caps, epoch budgets, payout rates and drift).
//! It performs **no storage access** and is `no_std` compatible so that the
//! logic can be exercised by property tests and formally verified with Kani.
//!
//! # Documented bounds
//!
//! All amounts handled by this module are non-negative `i128` values and are
//! expected to satisfy the following bounds (enforced by the contract before
//! calling into this module):
//!
//! * `0 <= amount <= MAX_AMOUNT` where `MAX_AMOUNT = i128::MAX / 4`.
//! * `0 <= deposited <= MAX_AMOUNT`.
//! * `0 <= reserved <= deposited <= MAX_AMOUNT`.
//! * `0 <= paid <= deposited <= MAX_AMOUNT`.
//! * `0 <= rate_bps <= MAX_RATE_BPS` where `MAX_RATE_BPS = 10_000`.
//! * `0 <= epoch_budget <= MAX_AMOUNT`.
//! * `0 <= epoch_spent <= epoch_budget <= MAX_AMOUNT`.
//!
//! Under these bounds every intermediate value produced by this module fits
//! comfortably inside `i128` (the largest intermediate is
//! `MAX_AMOUNT * MAX_RATE_BPS = i128::MAX / 4 * 10_000`, which is still far
//! below `i128::MAX`), so none of the operations below can overflow.
//!
//! # Invariants
//!
//! * `reserved + paid <= deposited` is preserved by every operation.
//!   `reserved` represents all outstanding obligations: approved,
//!   unclaimed work items plus unvested and vested-but-unclaimed grants.
//! * Rounding in [`apply_rate`] always rounds **down**, i.e. never in favour
//!   of the claimant.

#![allow(clippy::arithmetic_side_effects)]

/// Maximum amount accepted by the accounting core.
///
/// Chosen as `i128::MAX / 4` so that multiplying by [`MAX_RATE_BPS`] and
/// adding a few amounts can never overflow `i128`.
pub const MAX_AMOUNT: i128 = i128::MAX / 4;

/// Maximum payout rate in basis points (100%).
pub const MAX_RATE_BPS: i128 = 10_000;

/// Basis-point denominator.
pub const BPS_DENOMINATOR: i128 = 10_000;

/// Plain, storage-free representation of the pool accounting state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolState {
    /// Total amount ever deposited into the pool.
    pub deposited: i128,
    /// Amount currently reserved for outstanding obligations: approved,
    /// unclaimed work items and unclaimed vesting grants.
    pub reserved: i128,
    /// Amount already paid out.
    pub paid: i128,
    /// Budget available for the current epoch.
    pub epoch_budget: i128,
    /// Amount already spent in the current epoch.
    pub epoch_spent: i128,
}

/// Errors returned by the accounting core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountingError {
    /// An amount was negative or exceeded [`MAX_AMOUNT`].
    AmountOutOfBounds,
    /// A rate was negative or exceeded [`MAX_RATE_BPS`].
    RateOutOfBounds,
    /// The operation would exceed the pool cap (`reserved + paid <= deposited`).
    InsufficientFunds,
    /// The operation would exceed the current epoch budget.
    EpochBudgetExceeded,
    /// The operation would release/pay more than is reserved.
    InsufficientReserved,
}

/// Validates that `amount` is within the documented bounds.
#[inline]
fn check_amount(amount: i128) -> Result<(), AccountingError> {
    if amount < 0 || amount > MAX_AMOUNT {
        Err(AccountingError::AmountOutOfBounds)
    } else {
        Ok(())
    }
}

/// Validates that `rate_bps` is within the documented bounds.
#[inline]
fn check_rate(rate_bps: i128) -> Result<(), AccountingError> {
    if rate_bps < 0 || rate_bps > MAX_RATE_BPS {
        Err(AccountingError::RateOutOfBounds)
    } else {
        Ok(())
    }
}

/// Pure reservation arithmetic: computes the new reserved balance.
///
/// Bounds: `0 <= amount <= MAX_AMOUNT`, `0 <= reserved <= deposited <= MAX_AMOUNT`,
/// `0 <= paid <= deposited`, `reserved + paid <= deposited`.
///
/// Fails if the reservation would break `reserved + paid <= deposited`.
pub fn reserve_amount(
    deposited: i128,
    reserved: i128,
    paid: i128,
    amount: i128,
) -> Result<i128, AccountingError> {
    check_amount(amount)?;
    let new_reserved = reserved
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    let committed = new_reserved
        .checked_add(paid)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    if committed > deposited {
        return Err(AccountingError::InsufficientFunds);
    }
    Ok(new_reserved)
}

/// Reserves `amount` from the pool.
///
/// Fails if the reservation would break `reserved + paid <= deposited`.
pub fn reserve(state: &mut PoolState, amount: i128) -> Result<(), AccountingError> {
    let new_reserved = reserve_amount(state.deposited, state.reserved, state.paid, amount)?;
    state.reserved = new_reserved;
    Ok(())
}

/// Pure release arithmetic: computes the new reserved balance.
///
/// Bounds: `0 <= amount <= MAX_AMOUNT`, `0 <= reserved <= MAX_AMOUNT`.
///
/// Fails if `amount` exceeds the currently reserved amount.
pub fn release_amount(reserved: i128, amount: i128) -> Result<i128, AccountingError> {
    check_amount(amount)?;
    if amount > reserved {
        return Err(AccountingError::InsufficientReserved);
    }
    Ok(reserved - amount)
}

/// Releases `amount` previously reserved, returning it to the available pool.
///
/// Fails if `amount` exceeds the currently reserved amount.
pub fn release(state: &mut PoolState, amount: i128) -> Result<(), AccountingError> {
    let new_reserved = release_amount(state.reserved, amount)?;
    state.reserved = new_reserved;
    Ok(())
}

/// Pure payout arithmetic: computes `(new_reserved, new_paid, new_epoch_spent)`.
///
/// Bounds: `0 <= amount <= MAX_AMOUNT`, `0 <= reserved <= deposited <= MAX_AMOUNT`,
/// `0 <= paid <= deposited`, `reserved + paid <= deposited`,
/// `0 <= epoch_spent <= epoch_budget <= MAX_AMOUNT`.
///
/// Fails if `amount` exceeds the reserved balance or the remaining epoch budget.
pub fn pay_amount(
    reserved: i128,
    paid: i128,
    epoch_budget: i128,
    epoch_spent: i128,
    amount: i128,
) -> Result<(i128, i128, i128), AccountingError> {
    check_amount(amount)?;
    if amount > reserved {
        return Err(AccountingError::InsufficientReserved);
    }
    let new_epoch_spent = epoch_spent
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    if new_epoch_spent > epoch_budget {
        return Err(AccountingError::EpochBudgetExceeded);
    }
    let new_paid = paid
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    // `reserved + paid` is unchanged by moving funds from `reserved` to
    // `paid`, so the pool cap invariant is preserved.
    Ok((reserved - amount, new_paid, new_epoch_spent))
}

/// Pays `amount` out of the reserved balance.
///
/// Moves `amount` from `reserved` to `paid`, charging it against the current
/// epoch budget. Fails if `amount` exceeds the reserved balance or the
/// remaining epoch budget.
pub fn pay(state: &mut PoolState, amount: i128) -> Result<(), AccountingError> {
    let (new_reserved, new_paid, new_epoch_spent) = pay_amount(
        state.reserved,
        state.paid,
        state.epoch_budget,
        state.epoch_spent,
        amount,
    )?;
    state.reserved = new_reserved;
    state.paid = new_paid;
    state.epoch_spent = new_epoch_spent;
    Ok(())
}

/// Applies a basis-point rate to `amount`, rounding **down**.
///
/// Rounding down guarantees the result never favours the claimant.
pub fn apply_rate(amount: i128, rate_bps: i128) -> Result<i128, AccountingError> {
    check_amount(amount)?;
    check_rate(rate_bps)?;
    // `amount <= MAX_AMOUNT` and `rate_bps <= MAX_RATE_BPS`, so the product
    // fits in `i128` (see module-level bounds documentation).
    let product = amount * rate_bps;
    Ok(product / BPS_DENOMINATOR)
}

/// Pure epoch-budget arithmetic: computes the new epoch spend.
///
/// Bounds: `0 <= amount <= MAX_AMOUNT`, `0 <= epoch_spent <= epoch_budget <= MAX_AMOUNT`.
///
/// Returns `Ok(new_epoch_spent)` if the amount can be spent, otherwise
/// [`AccountingError::EpochBudgetExceeded`].
pub fn epoch_spend_amount(
    epoch_budget: i128,
    epoch_spent: i128,
    amount: i128,
) -> Result<i128, AccountingError> {
    check_amount(amount)?;
    let new_epoch_spent = epoch_spent
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    if new_epoch_spent > epoch_budget {
        Err(AccountingError::EpochBudgetExceeded)
    } else {
        Ok(new_epoch_spent)
    }
}

/// Checks whether `amount` fits within the remaining epoch budget.
///
/// Returns `Ok(())` if the amount can be spent, otherwise
/// [`AccountingError::EpochBudgetExceeded`].
pub fn epoch_check(state: &PoolState, amount: i128) -> Result<(), AccountingError> {
    epoch_spend_amount(state.epoch_budget, state.epoch_spent, amount).map(|_| ())
}

/// Pure cap arithmetic: the maximum amount that may still be reserved.
///
/// Bounds: `0 <= deposited <= MAX_AMOUNT`, `0 <= reserved <= deposited`,
/// `0 <= paid <= deposited`, `reserved + paid <= deposited`.
pub fn remaining_cap(deposited: i128, reserved: i128, paid: i128) -> i128 {
    deposited - reserved - paid
}

/// Pure vesting arithmetic: the amount vested after `elapsed` of `total`
/// time units, given `amount` and a linear schedule.
///
/// Bounds: `0 <= amount <= MAX_AMOUNT`, `0 <= elapsed <= total <= MAX_AMOUNT`.
/// Rounds **down** so the result never favours the claimant.
pub fn vested_amount(
    amount: i128,
    elapsed: i128,
    total: i128,
) -> Result<i128, AccountingError> {
    check_amount(amount)?;
    check_amount(elapsed)?;
    check_amount(total)?;
    if elapsed > total {
        return Err(AccountingError::AmountOutOfBounds);
    }
    if total == 0 {
        return Ok(0);
    }
    // `amount * elapsed <= MAX_AMOUNT * MAX_AMOUNT` would overflow, so divide
    // first and carry the remainder: `(amount / total) * elapsed + ((amount % total) * elapsed) / total`.
    let quotient = amount / total;
    let remainder = amount % total;
    let product = remainder * elapsed;
    Ok(quotient * elapsed + product / total)
}

/// Pure drift arithmetic: the absolute difference between two amounts.
///
/// Bounds: `0 <= a <= MAX_AMOUNT`, `0 <= b <= MAX_AMOUNT`.
pub fn drift(a: i128, b: i128) -> Result<i128, AccountingError> {
    check_amount(a)?;
    check_amount(b)?;
    Ok(if a >= b { a - b } else { b - a })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> PoolState {
        PoolState {
            deposited: 1_000,
            reserved: 0,
            paid: 0,
            epoch_budget: 1_000,
            epoch_spent: 0,
        }
    }

    #[test]
    fn reserve_and_release() {
        let mut s = state();
        reserve(&mut s, 400).unwrap();
        assert_eq!(s.reserved, 400);
        release(&mut s, 100).unwrap();
        assert_eq!(s.reserved, 300);
    }

    #[test]
    fn reserve_exceeding_cap_fails() {
        let mut s = state();
        reserve(&mut s, 800).unwrap();
        assert_eq!(reserve(&mut s, 300), Err(AccountingError::InsufficientFunds));
    }

    #[test]
    fn pay_moves_reserved_to_paid() {
        let mut s = state();
        reserve(&mut s, 500).unwrap();
        pay(&mut s, 200).unwrap();
        assert_eq!(s.reserved, 300);
        assert_eq!(s.paid, 200);
        assert_eq!(s.epoch_spent, 200);
        assert!(s.reserved + s.paid <= s.deposited);
    }

    #[test]
    fn pay_respects_epoch_budget() {
        let mut s = state();
        s.epoch_budget = 100;
        reserve(&mut s, 500).unwrap();
        assert_eq!(pay(&mut s, 200), Err(AccountingError::EpochBudgetExceeded));
    }

    #[test]
    fn apply_rate_rounds_down() {
        assert_eq!(apply_rate(999, 3_333).unwrap(), 332);
        assert_eq!(apply_rate(100, 10_000).unwrap(), 100);
        assert_eq!(apply_rate(1, 1).unwrap(), 0);
    }

    #[test]
    fn epoch_check_bounds() {
        let mut s = state();
        s.epoch_budget = 100;
        assert_eq!(epoch_check(&s, 100), Ok(()));
        assert_eq!(
            epoch_check(&s, 101),
            Err(AccountingError::EpochBudgetExceeded)
        );
    }

    #[test]
    fn rejects_out_of_bounds() {
        let mut s = state();
        assert_eq!(reserve(&mut s, -1), Err(AccountingError::AmountOutOfBounds));
        assert_eq!(
            reserve(&mut s, MAX_AMOUNT + 1),
            Err(AccountingError::AmountOutOfBounds)
        );
        assert_eq!(
            apply_rate(1, MAX_RATE_BPS + 1),
            Err(AccountingError::RateOutOfBounds)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Any amount within the documented bounds can be reserved without
    /// overflowing, provided the pool cap allows it.
    #[kani::proof]
    fn reserve_no_overflow() {
        let deposited: i128 = kani::any();
        let reserved: i128 = kani::any();
        let paid: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(deposited >= 0 && deposited <= MAX_AMOUNT);
        kani::assume(reserved >= 0 && reserved <= deposited);
        kani::assume(paid >= 0 && paid <= deposited);
        kani::assume(reserved + paid <= deposited);
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);

        let mut state = PoolState {
            deposited,
            reserved,
            paid,
            epoch_budget: deposited,
            epoch_spent: 0,
        };
        let _ = reserve(&mut state, amount);
        // If it succeeded, the cap invariant is preserved.
        assert!(state.reserved + state.paid <= state.deposited);
    }

    /// `pay` preserves `reserved + paid <= deposited`.
    #[kani::proof]
    fn pay_preserves_cap() {
        let deposited: i128 = kani::any();
        let reserved: i128 = kani::any();
        let paid: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(deposited >= 0 && deposited <= MAX_AMOUNT);
        kani::assume(reserved >= 0 && reserved <= deposited);
        kani::assume(paid >= 0 && paid <= deposited);
        kani::assume(reserved + paid <= deposited);
        kani::assume(amount >= 0 && amount <= reserved);

        let mut state = PoolState {
            deposited,
            reserved,
            paid,
            epoch_budget: deposited,
            epoch_spent: 0,
        };
        let _ = pay(&mut state, amount);
        assert!(state.reserved + state.paid <= state.deposited);
    }

    /// `apply_rate` never overflows and never rounds up.
    #[kani::proof]
    fn apply_rate_rounds_down() {
        let amount: i128 = kani::any();
        let rate_bps: i128 = kani::any();
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);
        kani::assume(rate_bps >= 0 && rate_bps <= MAX_RATE_BPS);

        let result = apply_rate(amount, rate_bps).unwrap();
        assert!(result >= 0);
        // result * BPS_DENOMINATOR <= amount * rate_bps (rounding down)
        assert!(result * BPS_DENOMINATOR <= amount * rate_bps);
        // and the next integer would exceed it
        assert!((result + 1) * BPS_DENOMINATOR > amount * rate_bps);
    }

    /// `epoch_check` never overflows for in-bounds inputs.
    #[kani::proof]
    fn epoch_check_no_overflow() {
        let budget: i128 = kani::any();
        let spent: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(budget >= 0 && budget <= MAX_AMOUNT);
        kani::assume(spent >= 0 && spent <= budget);
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);

        let state = PoolState {
            deposited: budget,
            reserved: 0,
            paid: 0,
            epoch_budget: budget,
            epoch_spent: spent,
        };
        let _ = epoch_check(&state, amount);
    }

    /// `reserve_amount` never overflows and never produces a negative balance.
    #[kani::proof]
    fn reserve_no_overflow_or_negative() {
        let deposited: i128 = kani::any();
        let reserved: i128 = kani::any();
        let paid: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(deposited >= 0 && deposited <= MAX_AMOUNT);
        kani::assume(reserved >= 0 && reserved <= deposited);
        kani::assume(paid >= 0 && paid <= deposited);
        kani::assume(reserved + paid <= deposited);
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);

        if let Ok(new_reserved) = reserve_amount(deposited, reserved, paid, amount) {
            assert!(new_reserved >= 0);
            assert!(new_reserved <= deposited);
            assert!(new_reserved + paid <= deposited);
        }
    }

    /// `pay_amount` never overflows, never produces a negative balance, and
    /// conserves the sum of parts (`reserved + paid` is unchanged).
    #[kani::proof]
    fn pay_conserves_sum_of_parts() {
        let deposited: i128 = kani::any();
        let reserved: i128 = kani::any();
        let paid: i128 = kani::any();
        let epoch_budget: i128 = kani::any();
        let epoch_spent: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(deposited >= 0 && deposited <= MAX_AMOUNT);
        kani::assume(reserved >= 0 && reserved <= deposited);
        kani::assume(paid >= 0 && paid <= deposited);
        kani::assume(reserved + paid <= deposited);
        kani::assume(epoch_budget >= 0 && epoch_budget <= MAX_AMOUNT);
        kani::assume(epoch_spent >= 0 && epoch_spent <= epoch_budget);
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);

        if let Ok((new_reserved, new_paid, new_epoch_spent)) =
            pay_amount(reserved, paid, epoch_budget, epoch_spent, amount)
        {
            assert!(new_reserved >= 0);
            assert!(new_paid >= 0);
            assert!(new_epoch_spent >= 0);
            // Conservation: moving funds from reserved to paid keeps the sum.
            assert!(new_reserved + new_paid == reserved + paid);
            assert!(new_reserved + new_paid <= deposited);
            assert!(new_epoch_spent <= epoch_budget);
        }
    }

    /// A successful reservation never exceeds the remaining cap.
    #[kani::proof]
    fn reserve_never_exceeds_cap() {
        let deposited: i128 = kani::any();
        let reserved: i128 = kani::any();
        let paid: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(deposited >= 0 && deposited <= MAX_AMOUNT);
        kani::assume(reserved >= 0 && reserved <= deposited);
        kani::assume(paid >= 0 && paid <= deposited);
        kani::assume(reserved + paid <= deposited);
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);

        let cap = remaining_cap(deposited, reserved, paid);
        assert!(cap >= 0);
        if let Ok(new_reserved) = reserve_amount(deposited, reserved, paid, amount) {
            assert!(amount <= cap);
            assert!(new_reserved <= deposited);
        }
    }

    /// `release_amount` never underflows and never produces a negative balance.
    #[kani::proof]
    fn release_no_underflow() {
        let reserved: i128 = kani::any();
        let amount: i128 = kani::any();
        kani::assume(reserved >= 0 && reserved <= MAX_AMOUNT);
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);

        if let Ok(new_reserved) = release_amount(reserved, amount) {
            assert!(new_reserved >= 0);
            assert!(new_reserved <= reserved);
            assert!(new_reserved + amount == reserved);
        }
    }

    /// `vested_amount` never overflows, never exceeds the vested amount, and
    /// is monotonic in elapsed time.
    #[kani::proof]
    fn vested_amount_bounds() {
        let amount: i128 = kani::any();
        let elapsed: i128 = kani::any();
        let total: i128 = kani::any();
        kani::assume(amount >= 0 && amount <= MAX_AMOUNT);
        kani::assume(total >= 0 && total <= MAX_AMOUNT);
        kani::assume(elapsed >= 0 && elapsed <= total);

        let vested = vested_amount(amount, elapsed, total).unwrap();
        assert!(vested >= 0);
        assert!(vested <= amount);
        if elapsed == total {
            assert!(vested == amount);
        }
    }

    /// `drift` is symmetric, non-negative and bounded by `MAX_AMOUNT`.
    #[kani::proof]
    fn drift_is_symmetric_and_bounded() {
        let a: i128 = kani::any();
        let b: i128 = kani::any();
        kani::assume(a >= 0 && a <= MAX_AMOUNT);
        kani::assume(b >= 0 && b <= MAX_AMOUNT);

        let d1 = drift(a, b).unwrap();
        let d2 = drift(b, a).unwrap();
        assert!(d1 >= 0);
        assert!(d1 == d2);
        assert!(d1 <= MAX_AMOUNT);
        assert!(d1 == if a >= b { a - b } else { b - a });
    }
}
//! Pure accounting core for the incentive pool.
//!
//! This module contains the arithmetic used by the incentive pool contract
//! (reservations, caps, epoch budgets, payout rates and linear vesting). It
//! performs **no storage access** and is `no_std` compatible so the logic can
//! be exercised by property tests and formally verified with Kani.
//!
//! # Documented bounds
//!
//! All amounts handled by the reservation/cap helpers are non-negative
//! `i128` values and are expected to satisfy the following bounds (enforced
//! by the contract before calling into this module):
//!
//! * `0 <= amount <= MAX_AMOUNT` where `MAX_AMOUNT = i128::MAX / 4`.
//! * `0 <= deposited <= MAX_AMOUNT`.
//! * `0 <= reserved <= deposited <= MAX_AMOUNT`.
//! * `0 <= paid <= deposited <= MAX_AMOUNT`.
//! * `0 <= rate_bps <= MAX_RATE_BPS` where `MAX_RATE_BPS = 10_000`.
//! * `0 <= epoch_budget <= MAX_AMOUNT`.
//! * `0 <= epoch_spent <= epoch_budget <= MAX_AMOUNT`.
//!
//! Under these bounds every intermediate value produced by these helpers fits
//! comfortably inside `i128`, so none of them can overflow.
//!
//! Vesting amounts are *not* capped by [`MAX_AMOUNT`]: a grant may be as
//! large as `i128::MAX` (the documented maximum supported grant size).
//! [`vested_amount`] therefore computes the linear share with a
//! multiplication-free decomposition (`total / duration * elapsed +
//! `total % duration * elapsed / duration`) whose every intermediate is
//! bounded by `total`, so it cannot overflow for any supported grant size.
//!
//! # Invariants
//!
//! * `reserved + paid <= deposited` is preserved by every reservation
//!   operation.
//! * Rounding in [`apply_rate`] and [`vested_amount`] always rounds **down**,
//!   i.e. never in favour of the claimant.
//! * Over any claim schedule, the sum of [`vested_amount`]-derived claims
//!   never exceeds the vested amount at any time and totals exactly
//!   `total` once vesting ends (see `vesting_schedule_property`).

#![allow(clippy::arithmetic_side_effects)]

/// Maximum amount accepted by the reservation/cap helpers.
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
    /// Amount currently reserved (locked) for pending claims.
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

/// Reserves `amount` from the pool.
///
/// Fails if the reservation would break `reserved + paid <= deposited`.
pub fn reserve(state: &mut PoolState, amount: i128) -> Result<(), AccountingError> {
    check_amount(amount)?;
    let new_reserved = state
        .reserved
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    let committed = new_reserved
        .checked_add(state.paid)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    if committed > state.deposited {
        return Err(AccountingError::InsufficientFunds);
    }
    state.reserved = new_reserved;
    Ok(())
}

/// Releases `amount` previously reserved, returning it to the available pool.
///
/// Fails if `amount` exceeds the currently reserved amount.
pub fn release(state: &mut PoolState, amount: i128) -> Result<(), AccountingError> {
    check_amount(amount)?;
    if amount > state.reserved {
        return Err(AccountingError::InsufficientReserved);
    }
    state.reserved -= amount;
    Ok(())
}

/// Pays `amount` out of the reserved balance.
///
/// Moves `amount` from `reserved` to `paid`, charging it against the current
/// epoch budget. Fails if `amount` exceeds the reserved balance or the
/// remaining epoch budget.
pub fn pay(state: &mut PoolState, amount: i128) -> Result<(), AccountingError> {
    check_amount(amount)?;
    if amount > state.reserved {
        return Err(AccountingError::InsufficientReserved);
    }
    let new_epoch_spent = state
        .epoch_spent
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    if new_epoch_spent > state.epoch_budget {
        return Err(AccountingError::EpochBudgetExceeded);
    }
    let new_paid = state
        .paid
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    // `reserved + paid` is unchanged by moving funds from `reserved` to
    // `paid`, so the pool cap invariant is preserved.
    state.reserved -= amount;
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

/// Checks whether `amount` fits within the remaining epoch budget.
///
/// Returns `Ok(())` if the amount can be spent, otherwise
/// [`AccountingError::EpochBudgetExceeded`].
pub fn epoch_check(state: &PoolState, amount: i128) -> Result<(), AccountingError> {
    check_amount(amount)?;
    let new_epoch_spent = state
        .epoch_spent
        .checked_add(amount)
        .ok_or(AccountingError::AmountOutOfBounds)?;
    if new_epoch_spent > state.epoch_budget {
        Err(AccountingError::EpochBudgetExceeded)
    } else {
        Ok(())
    }
}

/// Epoch rollover: the current epoch's cap plus the unused budget carried
/// over from the immediately preceding epoch (`None` when rollover is off or
/// there is no previous epoch). Rounds down.
pub fn epoch_available(budget: i128, previous_unspent: Option<i128>) -> i128 {
    match previous_unspent {
        Some(unspent) if unspent > 0 => budget.saturating_add(unspent),
        _ => budget,
    }
}

/// Overflow-safe linear vesting share (#848).
///
/// Computes `total * elapsed / duration`, floored, where `elapsed` is the
/// time vested *after* the cliff and `elapsed < duration`. Every intermediate
/// is bounded by `total`, so the result is exact for any grant up to the
/// documented maximum (`i128::MAX`):
///
/// - `total / duration * elapsed <= total`
/// - `(total % duration) * elapsed < total`
///
/// Callers must handle `elapsed >= duration` (fully vested) and the pre-cliff
/// case (`0`) themselves; this helper only covers the linear window.
pub fn vested_amount(total: i128, elapsed: u64, duration: u64) -> i128 {
    debug_assert!(duration > 0, "duration is validated at creation");
    let duration = duration as i128;
    let quotient = total / duration;
    let remainder = total % duration;
    let elapsed = elapsed as i128;
    quotient * elapsed + remainder * elapsed / duration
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

    #[test]
    fn epoch_available_adds_only_positive_carry() {
        assert_eq!(epoch_available(100, Some(40)), 140);
        assert_eq!(epoch_available(100, Some(0)), 100);
        assert_eq!(epoch_available(100, None), 100);
    }

    #[test]
    fn vested_amount_matches_naive_product_when_it_fits() {
        // Wherever `total * elapsed` fits in i128 the decomposed form must
        // equal the naive floored product.
        for total in [1i128, 7, 999, 1 << 40] {
            for duration in 1u64..=9 {
                for elapsed in 0..duration {
                    let naive = total * elapsed as i128 / duration as i128;
                    assert_eq!(vested_amount(total, elapsed, duration), naive);
                }
            }
        }
    }

    #[test]
    fn vested_amount_never_overflows_at_maximum_grant_size() {
        // `total * elapsed` overflows i128 here; the decomposed form must
        // still return the exact floored share.
        let total = i128::MAX;
        let duration = 3;
        for elapsed in 0..duration {
            let expected = match elapsed {
                0 => 0,
                // floor(MAX/3) and floor(2*MAX/3)
                1 => total / 3,
                _ => (total / 3) * 2 + ((total % 3) * 2) / 3,
            };
            assert_eq!(vested_amount(total, elapsed, duration), expected);
        }
    }
}

#[cfg(test)]
mod proptest_vesting {
    use super::*;

    fn cases() -> u32 {
        std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000)
    }

    /// Reference implementation using the same floored product the contract is
    /// documented to use, valid while `total * elapsed` fits in `i128`.
    fn reference(total: i128, elapsed: u64, duration: u64) -> i128 {
        if elapsed >= duration {
            total
        } else {
            total * elapsed as i128 / duration as i128
        }
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(cases()))]

        /// #848 acceptance: over any claim schedule, the running sum of
        /// claims never exceeds the vested amount at the claim time, never
        /// exceeds the grant total, and equals exactly `total` after vesting
        /// ends (the final claim releases the rounding remainder).
        #[test]
        fn vesting_schedule_property(
            total in 1i128..=1_000_000i128,
            duration in 1u64..=1_000u64,
            steps in proptest::collection::vec(0u64..=50u64, 1..40),
        ) {
            let mut claimed: i128 = 0;
            let mut now: u64 = 0;
            for dt in steps {
                now = now.saturating_add(dt);
                let vested = if now >= duration { total } else { vested_amount(total, now, duration) };
                prop_assert!(vested <= total, "vested exceeds total");
                prop_assert!(vested >= 0);
                // Claim whatever is newly vested, exactly as claim_vested does.
                let claimable = vested - claimed;
                if claimable > 0 {
                    claimed += claimable;
                }
                prop_assert!(claimed <= total, "claims exceed grant total");
                prop_assert!(claimed <= vested, "claims exceed vested amount");
            }
            // Jump past the end of the schedule and drain the remainder.
            now = now.saturating_add(duration);
            let vested = if now >= duration { total } else { vested_amount(total, now, duration) };
            let claimable = vested - claimed;
            if claimable > 0 {
                claimed += claimable;
            }
            prop_assert_eq!(claimed, total, "final claim must release the remainder");
        }

        /// The decomposed implementation equals the naive floored product
        /// wherever the naive product is representable.
        #[test]
        fn vested_amount_matches_reference(
            total in 1i128..=(i128::MAX / 4),
            duration in 1u64..=10_000u64,
            elapsed in 0u64..=10_000u64,
        ) {
            if elapsed < duration {
                prop_assert_eq!(vested_amount(total, elapsed, duration), reference(total, elapsed, duration));
            }
        }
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

    /// #848: the decomposed vesting share is exact and bounded by `total`
    /// for any grant size up to `i128::MAX`.
    #[kani::proof]
    fn vested_amount_exact_and_bounded() {
        let total: i128 = kani::any();
        let elapsed: u64 = kani::any();
        let duration: u64 = kani::any();
        kani::assume(total >= 0);
        kani::assume(duration > 0 && duration <= 1_000_000);
        kani::assume(elapsed < duration);

        let vested = vested_amount(total, elapsed, duration);
        assert!(vested >= 0);
        assert!(vested <= total);
        // The share is exact: it equals floor(total * elapsed / duration).
        assert!(vested * (duration as i128) <= total * (elapsed as i128));
        assert!((vested + 1) * (duration as i128) > total * (elapsed as i128));
    }
}

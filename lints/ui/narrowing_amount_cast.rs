//! UI fixture for the `narrowing_amount_cast` lint.
//!
//! Narrowing `as` casts on amount-like integers silently truncate. Use
//! `i64::try_from` / `checked_*` arithmetic instead, or widen the target type.

#![allow(unused_variables, dead_code, clippy::all)]

fn bad_i128_to_i64(amount: i128) -> i64 {
    amount as i64 //~ narrowing_amount_cast
}

fn bad_i128_to_i32(amount: i128) -> i32 {
    amount as i32 //~ narrowing_amount_cast
}

fn bad_u128_to_u64(amount: u128) -> u64 {
    amount as u64 //~ narrowing_amount_cast
}

fn bad_i64_to_i32(amount: i64) -> i32 {
    amount as i32 //~ narrowing_amount_cast
}

// Good: widening casts are lossless.
fn good_i64_to_i128(amount: i64) -> i128 {
    amount as i128
}

fn good_i32_to_i64(amount: i32) -> i64 {
    amount as i64
}

// Good: checked conversions instead of narrowing casts.
fn good_checked_i128_to_i64(amount: i128) -> Option<i64> {
    i64::try_from(amount).ok()
}

fn good_checked_i128_to_i64_alt(amount: i128) -> Option<i64> {
    if amount > i64::MAX as i128 || amount < i64::MIN as i128 {
        return None;
    }
    Some(amount as i64)
}

// Good: same-width casts are not narrowing.
fn good_i128_to_u128(amount: i128) -> u128 {
    amount as u128
}

fn main() {}
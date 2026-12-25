//! Sanity tests for the shared time/TTL helpers used by this contract
//! (`lafiya_contract_common::time`).

use lafiya_contract_common::{CloseTime, Ledgers, Seconds, TimeBound};

#[test]
fn seconds_constructors_and_accessors() {
    assert_eq!(Seconds::new(90).get(), 90);
    assert_eq!(Seconds::from_hours(2).get(), 7_200);
    assert_eq!(Seconds::from_days(2).get(), 172_800);
    assert_eq!(Seconds::from_days(365).as_u32(), 31_536_000);
}

#[test]
fn ledgers_covering_rounds_up() {
    assert_eq!(Ledgers::covering(Seconds::new(5)).get(), 1);
    assert_eq!(Ledgers::covering(Seconds::new(6)).get(), 2);
    assert_eq!(Ledgers::covering(Seconds::from_days(90)).as_u64(), 1_555_200);
    assert_eq!(Ledgers::new(7).value(), 7);
}

#[test]
fn close_time_conversions_cover_validity() {
    let close = CloseTime::new(2_500);
    // One 2.5s ledger covers at least one ledger.
    assert!(Seconds::new(2_500).to_ledgers(close).get() >= 1);
    // Rounding up: 2.6s needs two ledgers at a 2.5s close time.
    assert_eq!(Seconds::new(2_600).to_ledgers(close).get(), 2);
    // Safety factors only ever increase the ledger count.
    let base = Seconds::from_days(30).to_ledgers(close);
    let safe = Seconds::from_days(30).to_ledgers_with_safety(close, 2);
    assert!(safe.get() >= base.get());
}

#[test]
fn time_bounds_are_inspectable() {
    let unbounded = TimeBound::Unbounded;
    let before = TimeBound::Before(100);
    let after = TimeBound::After(200);
    assert_ne!(unbounded, before);
    assert_ne!(before, after);
}

//! Ledger-time conversions shared by every Lafiya contract.
//!
//! Contracts express validity windows in [`Seconds`] of ledger close time and
//! convert them to [`Ledgers`] for Soroban TTL APIs. The conversion always
//! assumes a declared [`CloseTime`] plus a safety factor, so a window maps to
//! *at least* the requested validity even when ledgers close faster than the
//! declared assumption.

use core::ops::{Add, Sub};

/// A duration in seconds of ledger close time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Seconds(u64);

impl Seconds {
    /// A duration of exactly `secs` seconds.
    pub const fn new(secs: u64) -> Self {
        Seconds(secs)
    }

    /// One hour.
    pub const fn from_hours(hours: u64) -> Self {
        Seconds(hours.saturating_mul(3_600))
    }

    /// One day.
    pub const fn from_days(days: u64) -> Self {
        Seconds(days.saturating_mul(86_400))
    }

    /// The duration in seconds.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The duration in seconds, truncated to `u32` for storage APIs.
    pub const fn as_u32(self) -> u32 {
        self.0 as u32
    }

    /// Convert to a ledger count assuming each ledger closes in
    /// `close_time` seconds, multiplied by `safety_factor` so the result
    /// always covers the validity window with margin.
    pub const fn to_ledgers_with_safety(self, close_time: CloseTime, safety_factor: u32) -> Ledgers {
        let per_ledger = close_time.get().max(1);
        // ceil(secs / per_ledger) * safety_factor, saturating.
        let ledgers = (self.0 + per_ledger - 1) / per_ledger;
        Ledgers::from_ledgers((ledgers.saturating_mul(safety_factor as u64)) as u32)
    }
}

impl Add for Seconds {
    type Output = Seconds;
    fn add(self, rhs: Seconds) -> Seconds {
        Seconds(self.0.saturating_add(rhs.0))
    }
}

impl Sub for Seconds {
    type Output = Seconds;
    fn sub(self, rhs: Seconds) -> Seconds {
        Seconds(self.0.saturating_sub(rhs.0))
    }
}

/// The declared ledger close-time assumption used by TTL conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CloseTime(u64);

impl CloseTime {
    /// A close-time assumption of exactly `secs` seconds per ledger.
    pub const fn new(secs: u64) -> Self {
        CloseTime(secs)
    }

    /// The assumed seconds per ledger.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A number of ledgers, as consumed by Soroban TTL APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ledgers(u32);

impl Ledgers {
    /// Exactly `n` ledgers.
    pub const fn from_ledgers(n: u32) -> Self {
        Ledgers(n)
    }

    /// Ledgers covering `validity`, assuming each ledger closes within
    /// `close_time` seconds. The result is rounded up so the entry always
    /// outlives the validity window.
    pub const fn covering(validity: Seconds, close_time: CloseTime) -> Self {
        validity.to_ledgers_with_safety(close_time, 1)
    }

    /// The ledger count.
    pub const fn value(self) -> u32 {
        self.0
    }

    /// The ledger count.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A validity window anchored at a point in ledger time.
///
/// Contracts use it to express "valid from `start` for `duration`" policies
/// without hand-rolling the comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeBound {
    /// Ledger timestamp at which the window opens.
    pub start: u64,
    /// Window length in seconds.
    pub duration: Seconds,
}

impl TimeBound {
    /// A window opening at `start` and lasting `duration`.
    pub const fn new(start: u64, duration: Seconds) -> Self {
        TimeBound { start, duration }
    }

    /// The ledger timestamp at which the window closes (saturating).
    pub const fn end(&self) -> u64 {
        self.start.saturating_add(self.duration.get())
    }

    /// Whether `now` lies within the window (inclusive of both ends).
    pub const fn contains(&self, now: u64) -> bool {
        now >= self.start && now <= self.end()
    }
}

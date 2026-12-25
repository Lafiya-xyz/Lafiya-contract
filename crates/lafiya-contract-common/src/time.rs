//! Time and TTL arithmetic shared by the Lafiya contracts.
//!
//! Amounts are expressed in seconds of ledger time; TTL thresholds are
//! expressed in ledgers. Conversions round *up* (a validity window must never
//! be under-covered) and apply a safety factor when asked to.

use soroban_sdk::Env;

/// A duration expressed in seconds of ledger time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Seconds(u64);

impl Seconds {
    /// A duration of exactly `secs` seconds.
    pub const fn new(secs: u64) -> Self {
        Self(secs)
    }

    /// A duration of exactly `days` days.
    pub const fn from_days(days: u64) -> Self {
        Self(days.saturating_mul(86_400))
    }

    /// A duration of exactly `hours` hours.
    pub const fn from_hours(hours: u64) -> Self {
        Self(hours.saturating_mul(3_600))
    }

    /// The duration in whole seconds.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The duration in seconds, truncated to `u32`.
    pub const fn as_u32(self) -> u32 {
        self.0 as u32
    }

    /// Converts this validity window into a ledger count, assuming `close`
    /// as the worst-case ledger close time.
    pub fn to_ledgers(self, close: CloseTime) -> Ledgers {
        let millis = close.millis().max(1);
        let ledger_millis = self.0.saturating_mul(1_000);
        let ledgers = ledger_millis / millis + u64::from(ledger_millis % millis != 0);
        Ledgers::new(ledgers.min(u64::from(u32::MAX)) as u32)
    }

    /// Like [`Seconds::to_ledgers`], but multiplies the resulting ledger
    /// count by `safety_factor` so faster network closes still cover the
    /// declared validity.
    pub fn to_ledgers_with_safety(self, close: CloseTime, safety_factor: u32) -> Ledgers {
        let ledgers = self.to_ledgers(close);
        let scaled = u64::from(ledgers.get()).saturating_mul(u64::from(safety_factor.max(1)));
        Ledgers::new(scaled.min(u64::from(u32::MAX)) as u32)
    }
}

/// An assumed ledger close time, expressed in milliseconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CloseTime(u64);

impl CloseTime {
    /// An assumed close time of exactly `millis` milliseconds per ledger.
    pub const fn new(millis: u64) -> Self {
        Self(millis)
    }

    /// The assumed close time in milliseconds.
    pub const fn millis(self) -> u64 {
        self.0
    }
}

/// A TTL threshold or bump amount expressed in ledgers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ledgers(u32);

impl Ledgers {
    /// A ledger count of exactly `ledgers`.
    pub const fn new(ledgers: u32) -> Self {
        Self(ledgers)
    }

    /// Enough ledgers to cover `validity` at the nominal 5-second close time,
    /// rounded up.
    pub fn covering(validity: Seconds) -> Self {
        let secs = validity.get().max(1);
        let ledgers = secs / 5 + u64::from(secs % 5 != 0);
        Self(ledgers.min(u64::from(u32::MAX)) as u32)
    }

    /// The ledger count.
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Alias of [`Ledgers::get`], kept for call sites that read thresholds.
    pub const fn value(self) -> u32 {
        self.0
    }

    /// The ledger count as a `u64`.
    pub const fn as_u64(self) -> u64 {
        u64::from(self.0)
    }
}

/// An optional point-in-time bound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeBound {
    /// No bound.
    Unbounded,
    /// The bound is inclusive before this ledger timestamp.
    Before(u64),
    /// The bound is inclusive from this ledger timestamp.
    After(u64),
}

/// The ledger timestamp right now.
pub fn now(env: &Env) -> u64 {
    env.ledger().timestamp()
}

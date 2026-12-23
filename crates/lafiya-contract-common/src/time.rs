//! Unit-safe durations: wall-clock [`Seconds`] and ledger-count [`Ledgers`].
//!
//! Keeping the two apart stops a validity window in seconds from being passed
//! to a storage API that counts ledgers.

const SECONDS_PER_HOUR: u64 = 3_600;
const SECONDS_PER_DAY: u64 = 86_400;

const fn saturating_u32(value: u64) -> u32 {
    if value > u32::MAX as u64 {
        u32::MAX
    } else {
        value as u32
    }
}

/// A duration in seconds.
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Seconds(u64);

impl Seconds {
    pub const fn new(seconds: u64) -> Self {
        Self(seconds)
    }

    pub const fn from_hours(hours: u64) -> Self {
        Self(hours.saturating_mul(SECONDS_PER_HOUR))
    }

    pub const fn from_days(days: u64) -> Self {
        Self(days.saturating_mul(SECONDS_PER_DAY))
    }

    pub const fn value(self) -> u64 {
        self.0
    }

    /// The value as `u32`, saturating at `u32::MAX`.
    pub const fn as_u32(self) -> u32 {
        saturating_u32(self.0)
    }

    /// Ledgers needed to span this duration at `close_time`, rounded up.
    pub const fn to_ledgers(self, close_time: Seconds) -> Ledgers {
        self.to_ledgers_with_safety(close_time, 1)
    }

    /// Like [`Seconds::to_ledgers`], multiplied by `safety_factor` to allow
    /// for ledgers closing faster than `close_time`.
    pub const fn to_ledgers_with_safety(self, close_time: Seconds, safety_factor: u32) -> Ledgers {
        let close = if close_time.0 == 0 { 1 } else { close_time.0 };
        Ledgers(saturating_u32(
            self.0.div_ceil(close).saturating_mul(safety_factor as u64),
        ))
    }
}

/// A duration in ledgers.
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Ledgers(u32);

impl Ledgers {
    pub const fn from_ledgers(ledgers: u32) -> Self {
        Self(ledgers)
    }

    pub const fn value(self) -> u32 {
        self.0
    }

    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }
}

//! Typed time units, so seconds-based validity windows and ledger-based TTLs
//! are never mixed implicitly.

/// Nominal ledger close time used for every seconds/ledgers conversion.
pub const ASSUMED_CLOSE_TIME: Seconds = Seconds::new(5);

/// Conversions that must outlive a validity window assume ledgers may close
/// this many times faster than [`ASSUMED_CLOSE_TIME`].
pub const CLOSE_TIME_SAFETY_FACTOR: u32 = 2;

const SECONDS_PER_HOUR: u64 = 60 * 60;
const SECONDS_PER_DAY: u64 = 24 * SECONDS_PER_HOUR;

const fn saturate(value: u64) -> u32 {
    if value > u32::MAX as u64 {
        u32::MAX
    } else {
        value as u32
    }
}

/// A duration in seconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Seconds(u64);

impl Seconds {
    pub const fn new(seconds: u64) -> Self {
        Self(seconds)
    }

    pub const fn from_hours(hours: u64) -> Self {
        Self(hours * SECONDS_PER_HOUR)
    }

    pub const fn from_days(days: u64) -> Self {
        Self(days * SECONDS_PER_DAY)
    }

    pub const fn seconds(self) -> u64 {
        self.0
    }

    /// The raw value, saturating at `u32::MAX`.
    pub const fn as_u32(self) -> u32 {
        saturate(self.0)
    }

    /// Ledgers closed in this duration at `close_time`, rounded up.
    pub const fn to_ledgers(self, close_time: Seconds) -> Ledgers {
        Ledgers(saturate(self.0.div_ceil(close_time.0)))
    }

    /// Like [`Self::to_ledgers`], scaled up by `factor`.
    pub const fn to_ledgers_with_safety(self, close_time: Seconds, factor: u32) -> Ledgers {
        Ledgers(self.to_ledgers(close_time).0.saturating_mul(factor))
    }

    /// Ledgers that outlive this duration under the declared close-time
    /// assumption and safety factor.
    pub const fn to_ledgers_assuming_close_time(self) -> Ledgers {
        self.to_ledgers_with_safety(ASSUMED_CLOSE_TIME, CLOSE_TIME_SAFETY_FACTOR)
    }
}

/// A duration in ledgers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Ledgers(u32);

impl Ledgers {
    pub const fn from_ledgers(ledgers: u32) -> Self {
        Self(ledgers)
    }

    /// Nominal ledgers in `days` days (17,280 per day).
    pub const fn from_days(days: u64) -> Self {
        Seconds::from_days(days).to_ledgers(ASSUMED_CLOSE_TIME)
    }

    pub const fn ledgers(self) -> u32 {
        self.0
    }
}

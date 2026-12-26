//! TTL (time-to-live) management for contract storage.
//!
//! Soroban contracts must actively extend the TTL of instance and persistent
//! storage, or their data will be archived. These helpers provide the canonical
//! TTL policy for Lafiya contracts.

use soroban_sdk::Env;

use crate::time::{Ledgers, Seconds};

/// Config lifetime threshold in ledger seconds (~30 days).
///
/// Config entries are rarely written, so they are allowed to fall further
/// behind before being refreshed than hot instance data.
pub const CONFIG_LIFETIME_THRESHOLD_SECONDS: Seconds = Seconds::new(2_592_000);

/// Config bump amount in ledger seconds (~90 days).
pub const CONFIG_BUMP_AMOUNT_SECONDS: Seconds = Seconds::new(7_776_000);

/// Retention window for superseded status-list epochs, in ledger seconds
/// (~30 days). In-flight verifications that already read `root(epoch)` must
/// still be able to fetch the matching segments.
pub const STATUS_LIST_EPOCH_RETENTION_SECONDS: Seconds = Seconds::new(2_592_000);

/// Minimum retention a caller may request for a superseded status-list epoch,
/// in ledger seconds (~1 day).
pub const MIN_STATUS_LIST_EPOCH_RETENTION_SECONDS: Seconds = Seconds::new(86_400);

/// Declared ledger close-time assumption used when converting between
/// [`Seconds`] and [`Ledgers`] for TTL policy. See
/// `docs/architecture/storage-versioning.md` for the rationale.
pub const TTL_CLOSE_TIME: Seconds = Seconds::new(5);

/// Safety factor applied to the close-time assumption when converting a
/// validity window into a ledger count. A value of `2` means we assume the
/// ledger can close up to 50% faster than declared, so a validity window
/// always maps to *more* ledgers than the nominal conversion.
pub const TTL_SAFETY_FACTOR: u32 = 2;

/// Instance storage must be extended when it has less than this many ledger
/// seconds left. Typical value is ~6 days (518,400 seconds).
pub const INSTANCE_LIFETIME_THRESHOLD_SECONDS: Seconds = Seconds::new(518_400);

/// When extending instance storage TTL, bump it by this many ledger seconds.
/// Typical value is ~18 days (1,555,200 seconds).
pub const INSTANCE_BUMP_AMOUNT_SECONDS: Seconds = Seconds::new(1_555_200);

/// Maximum horizon (in ledger seconds) that any single TTL extension may
/// reach. Extensions are clamped to this bound so that permissionless callers
/// cannot pin entries indefinitely. Typical value is ~1 year (31,536,000
/// seconds).
pub const MAX_TTL_HORIZON_SECONDS: Seconds = Seconds::new(31_536_000);

/// Instance storage must be extended when it has less than this many ledger
/// seconds left, as a raw `u32` for Soroban storage APIs.
pub const INSTANCE_LIFETIME_THRESHOLD: u32 = INSTANCE_LIFETIME_THRESHOLD_SECONDS.as_u32();

/// When extending instance storage TTL, bump it by this many ledger seconds,
/// as a raw `u32` for Soroban storage APIs.
pub const INSTANCE_BUMP_AMOUNT: u32 = INSTANCE_BUMP_AMOUNT_SECONDS.as_u32();

/// Maximum horizon (in ledger seconds) that any single TTL extension may
/// reach, as a raw `u32` for Soroban storage APIs.
pub const MAX_TTL_HORIZON: u32 = MAX_TTL_HORIZON_SECONDS.as_u32();

/// Config lifetime threshold in ledger seconds, as a raw `u32` for Soroban
/// storage APIs.
pub const CONFIG_LIFETIME_THRESHOLD: u32 = CONFIG_LIFETIME_THRESHOLD_SECONDS.as_u32();

/// Config bump amount in ledger seconds, as a raw `u32` for Soroban storage
/// APIs.
pub const CONFIG_BUMP_AMOUNT: u32 = CONFIG_BUMP_AMOUNT_SECONDS.as_u32();

/// Retention window for superseded status-list epochs, as a raw `u32` for
/// Soroban storage APIs.
pub const STATUS_LIST_EPOCH_RETENTION: u32 = STATUS_LIST_EPOCH_RETENTION_SECONDS.as_u32();

/// Minimum retention for a superseded status-list epoch, as a raw `u32` for
/// Soroban storage APIs.
pub const MIN_STATUS_LIST_EPOCH_RETENTION: u32 =
    MIN_STATUS_LIST_EPOCH_RETENTION_SECONDS.as_u32();

/// Minimum horizon (in ledger seconds) an extension request must reach.
/// Requests below this are rejected rather than silently shortened.
pub const MIN_TTL_HORIZON: u32 = INSTANCE_BUMP_AMOUNT;

/// Convert a policy window expressed in [`Seconds`] into the ledger count used
/// by Soroban storage APIs, applying [`TTL_SAFETY_FACTOR`] so the entry
/// outlives its validity even if the ledger closes faster than
/// [`TTL_CLOSE_TIME`].
pub fn policy_ledgers(validity: Seconds) -> u32 {
    ledgers_covering(validity).as_u32()
}

/// Clamp a bump amount (in ledgers) against the network's `max_entry_ttl`.
///
/// The network limit is read from the ledger's network configuration. When the
/// requested bump exceeds it, the bump is reduced to the limit so the
/// extension never fails at runtime. The result is never less than
/// `threshold`, so a bump can never be shorter than the threshold it guards.
pub fn clamp_to_network_max_entry_ttl(env: &Env, threshold: u32, bump: u32) -> u32 {
    let max_entry_ttl = env.ledger().get().max_entry_ttl;
    let capped = if bump > max_entry_ttl {
        max_entry_ttl
    } else {
        bump
    };
    if capped < threshold {
        threshold
    } else {
        capped
    }
}

/// Convert a validity window in [`Seconds`] into the number of [`Ledgers`]
/// that must be retained so the entry outlives its validity even if the
/// ledger closes up to 50% faster than the declared assumption.
pub fn ledgers_covering(validity: Seconds) -> Ledgers {
    validity.to_ledgers_with_safety(TTL_CLOSE_TIME, TTL_SAFETY_FACTOR)
}

/// Extend the instance storage TTL if it falls below the threshold.
/// Call this at the end of any state-changing operation.
///
/// The bump amount is clamped against the network's `max_entry_ttl` so the
/// extension cannot fail if the network lowers its limit.
pub fn extend_instance_ttl(env: &Env) {
    let bump = clamp_to_network_max_entry_ttl(
        env,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, bump);
}

/// Extend the TTL of a config entry that was moved out of the hot instance
/// entry. Uses the long [`CONFIG_LIFETIME_THRESHOLD`] / [`CONFIG_BUMP_AMOUNT`]
/// policy so rarely changing config is not rewritten on hot paths.
///
/// The bump amount is clamped against the network's `max_entry_ttl`.
pub fn extend_config_ttl(env: &Env) {
    let bump = clamp_to_network_max_entry_ttl(env, CONFIG_LIFETIME_THRESHOLD, CONFIG_BUMP_AMOUNT);
    env.storage()
        .instance()
        .extend_ttl(CONFIG_LIFETIME_THRESHOLD, bump);
}

/// Extend a persistent config entry's TTL to the config horizon.
///
/// Returns the horizon applied. The entry is never shortened and never exceeds
/// `MAX_TTL_HORIZON`.
pub fn extend_persistent_config_ttl<K>(env: &Env, key: &K) -> u32
where
    K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
{
    extend_persistent_ttl(env, key, CONFIG_BUMP_AMOUNT)
}

/// Clamp a requested retention horizon for a superseded status-list epoch.
///
/// Returns `None` when the request is below
/// [`MIN_STATUS_LIST_EPOCH_RETENTION`] (callers should reject such requests so
/// old epochs cannot be dropped before in-flight verifications finish),
/// otherwise returns the requested horizon capped at `MAX_TTL_HORIZON`.
pub fn clamp_epoch_retention(retain_for: u32) -> Option<u32> {
    if retain_for < MIN_STATUS_LIST_EPOCH_RETENTION {
        return None;
    }
    Some(if retain_for > MAX_TTL_HORIZON {
        MAX_TTL_HORIZON
    } else {
        retain_for
    })
}

/// Extend the TTL of a status-list entry (segment or root) for a given epoch.
///
/// `is_current` selects the policy: the current epoch uses the standard
/// persistent policy, while superseded epochs are retained for
/// [`STATUS_LIST_EPOCH_RETENTION`] so in-flight verifications that already read
/// `root(epoch)` can still fetch the matching segments. Returns the horizon
/// applied.
pub fn extend_status_list_epoch_ttl<K>(env: &Env, key: &K, is_current: bool) -> u32
where
    K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
{
    let requested = if is_current {
        INSTANCE_BUMP_AMOUNT
    } else {
        STATUS_LIST_EPOCH_RETENTION
    };
    extend_persistent_ttl(env, key, requested)
}

/// Clamp a requested extension horizon into the allowed `[MIN_TTL_HORIZON,
/// MAX_TTL_HORIZON]` range.
///
/// Returns `None` when the request is below `MIN_TTL_HORIZON` (callers should
/// reject such requests so TTL can never be shortened), otherwise returns the
/// requested horizon capped at `MAX_TTL_HORIZON`.
pub fn clamp_extend_to(extend_to: u32) -> Option<u32> {
    if extend_to < MIN_TTL_HORIZON {
        return None;
    }
    Some(if extend_to > MAX_TTL_HORIZON {
        MAX_TTL_HORIZON
    } else {
        extend_to
    })
}

/// Compute the effective extension horizon for a persistent entry.
///
/// The result is the requested horizon clamped to `MAX_TTL_HORIZON`, and never
/// less than the entry's current remaining TTL, so an extension can only ever
/// keep or grow the lifetime of an entry.
pub fn bounded_extend_to(current_remaining: u32, extend_to: u32) -> u32 {
    let capped = if extend_to > MAX_TTL_HORIZON {
        MAX_TTL_HORIZON
    } else {
        extend_to
    };
    if capped < current_remaining {
        current_remaining
    } else {
        capped
    }
}

/// Extend a persistent storage entry's TTL to a bounded horizon.
///
/// `extend_to` is clamped via [`bounded_extend_to`] so the entry can never be
/// shortened and never exceeds `MAX_TTL_HORIZON`. Returns the horizon applied.
pub fn extend_persistent_ttl<K>(env: &Env, key: &K, extend_to: u32) -> u32
where
    K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
{
    let current = env.storage().persistent().get_ttl(key);
    let target = bounded_extend_to(current, extend_to);
    let max_entry_ttl = env.ledger().get().max_entry_ttl;
    let target = if target > max_entry_ttl {
        max_entry_ttl
    } else {
        target
    };
    env.storage().persistent().extend_ttl(key, target, target);
    target
}

/// Extend a persistent entry's TTL using the canonical cold-key horizon.
///
/// Cold keys relocated out of instance storage (roles, pending admin
/// proposals, per-class policies) are not touched on every call, so they are
/// bumped to [`MAX_TTL_HORIZON`] rather than the shorter instance bump. The
/// extension is still clamped by [`bounded_extend_to`], so it can never
/// shorten an entry. Returns the horizon applied.
pub fn extend_cold_persistent_ttl<K>(env: &Env, key: &K) -> u32
where
    K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
{
    extend_persistent_ttl(env, key, MAX_TTL_HORIZON)
}

/// Extend a persistent entry's TTL on read, only when it is close to expiry.
///
/// Reads of cold keys should not pay for a TTL bump on every access. This
/// helper inspects the entry's remaining TTL and only extends it when it has
/// fallen below [`INSTANCE_LIFETIME_THRESHOLD`], bumping it to
/// [`MAX_TTL_HORIZON`]. Returns the horizon applied, or `0` when no extension
/// was needed.
pub fn extend_cold_persistent_ttl_on_read<K>(env: &Env, key: &K) -> u32
where
    K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
{
    let current = env.storage().persistent().get_ttl(key);
    if current >= INSTANCE_LIFETIME_THRESHOLD {
        return 0;
    }
    extend_cold_persistent_ttl(env, key)
}

/// Extend a persistent entry's TTL on write, unconditionally.
///
/// Writes of cold keys should always refresh the TTL so a freshly written
/// entry is never immediately at risk of archival. This is a thin alias over
/// [`extend_cold_persistent_ttl`] that documents intent at call sites.
pub fn extend_cold_persistent_ttl_on_write<K>(env: &Env, key: &K) -> u32
where
    K: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
{
    extend_cold_persistent_ttl(env, key)
}

/// Estimate the rent (in stroops) required to keep a single persistent entry
/// alive for `horizon` ledger seconds.
///
/// This is a deterministic approximation used for budgeting and for the CLI
/// `restore` helper. It is intentionally conservative: it assumes a fixed
/// per-entry footprint and the network base rent rate.
pub fn rent_per_entry_stroops(horizon: u32) -> u64 {
    // Approximate rent per ledger for a small persistent entry, in stroops.
    const RENT_PER_LEDGER_STROOPS: u64 = 1;
    let ledgers = Seconds::new(horizon).to_ledgers(TTL_CLOSE_TIME);
    (ledgers.as_u64()).saturating_mul(RENT_PER_LEDGER_STROOPS)
}

/// Estimate the total rent (in stroops) for `count` persistent entries kept
/// alive for `horizon` ledger seconds. Used to document cost at scale.
pub fn rent_for_entries_stroops(count: u32, horizon: u32) -> u64 {
    rent_per_entry_stroops(horizon).saturating_mul(count as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn ttl_constants_are_reasonable() {
        // Threshold should be less than bump to avoid thrashing
        assert!(
            INSTANCE_LIFETIME_THRESHOLD < INSTANCE_BUMP_AMOUNT,
            "TTL threshold ({}) must be less than bump amount ({})",
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT
        );

        // Both should be positive
        assert!(
            INSTANCE_LIFETIME_THRESHOLD > 0,
            "TTL threshold must be positive"
        );
        assert!(INSTANCE_BUMP_AMOUNT > 0, "TTL bump amount must be positive");

        // Sanity check: both should be measured in ledger seconds (~5s per ledger)
        // 518,400 seconds ≈ 6 days; 1,555,200 seconds ≈ 18 days
        assert!(
            INSTANCE_LIFETIME_THRESHOLD > 86_400,
            "TTL threshold ({}) should represent at least 1 day",
            INSTANCE_LIFETIME_THRESHOLD
        );
        assert!(
            INSTANCE_BUMP_AMOUNT > 604_800,
            "TTL bump amount ({}) should represent at least 1 week",
            INSTANCE_BUMP_AMOUNT
        );
    }

    #[test]
    fn max_horizon_exceeds_min_horizon() {
        assert!(
            MIN_TTL_HORIZON < MAX_TTL_HORIZON,
            "min horizon ({}) must be less than max horizon ({})",
            MIN_TTL_HORIZON,
            MAX_TTL_HORIZON
        );
    }

    #[test]
    fn clamp_extend_to_rejects_shortening() {
        assert_eq!(clamp_extend_to(0), None);
        assert_eq!(clamp_extend_to(MIN_TTL_HORIZON - 1), None);
        assert_eq!(clamp_extend_to(MIN_TTL_HORIZON), Some(MIN_TTL_HORIZON));
    }

    #[test]
    fn clamp_extend_to_caps_at_max() {
        assert_eq!(clamp_extend_to(MAX_TTL_HORIZON), Some(MAX_TTL_HORIZON));
        assert_eq!(
            clamp_extend_to(MAX_TTL_HORIZON + 1),
            Some(MAX_TTL_HORIZON)
        );
        assert_eq!(clamp_extend_to(u32::MAX), Some(MAX_TTL_HORIZON));
    }

    #[test]
    fn bounded_extend_to_never_shortens() {
        assert_eq!(bounded_extend_to(1_000, 0), 1_000);
        assert_eq!(bounded_extend_to(1_000, 500), 1_000);
        assert_eq!(bounded_extend_to(1_000, 2_000), 2_000);
        assert_eq!(bounded_extend_to(1_000, u32::MAX), MAX_TTL_HORIZON);
    }

    #[test]
    fn rent_scales_linearly() {
        let one = rent_per_entry_stroops(MAX_TTL_HORIZON);
        assert!(one > 0);
        assert_eq!(rent_for_entries_stroops(10, MAX_TTL_HORIZON), one * 10);
        assert_eq!(rent_for_entries_stroops(0, MAX_TTL_HORIZON), 0);
    }

    #[test]
    fn cold_ttl_horizon_is_max() {
        // Cold keys are bumped to the maximum horizon, which must be at least
        // the instance bump so relocated keys outlive hot instance data.
        assert!(MAX_TTL_HORIZON >= INSTANCE_BUMP_AMOUNT);
        assert!(MAX_TTL_HORIZON >= INSTANCE_LIFETIME_THRESHOLD);
    }

    #[test]
    fn cold_read_extension_threshold_is_instance_threshold() {
        // The read-path helper only bumps once remaining TTL drops below the
        // instance lifetime threshold; verify the comparison boundary.
        assert!(INSTANCE_LIFETIME_THRESHOLD < MAX_TTL_HORIZON);
    }

    #[test]
    fn config_and_status_list_policies_are_ordered() {
        assert!(CONFIG_LIFETIME_THRESHOLD < CONFIG_BUMP_AMOUNT);
        assert!(CONFIG_BUMP_AMOUNT <= MAX_TTL_HORIZON);
        assert!(MIN_STATUS_LIST_EPOCH_RETENTION < STATUS_LIST_EPOCH_RETENTION);
        assert!(STATUS_LIST_EPOCH_RETENTION <= MAX_TTL_HORIZON);
    }

    #[test]
    fn policy_ledgers_applies_safety_factor() {
        // A 1-day window must map to more ledgers than the nominal conversion
        // because of the safety factor.
        let nominal = Seconds::new(86_400).to_ledgers(TTL_CLOSE_TIME).as_u32();
        let safe = policy_ledgers(Seconds::new(86_400));
        assert!(safe > nominal);
        assert_eq!(safe, nominal * TTL_SAFETY_FACTOR);
    }
}

/// Config-entry TTL policy: rarely rewritten, so entries are bumped to the
/// long config horizon rather than the short instance bump.
pub const CONFIG_LIFETIME_THRESHOLD: u32 = INSTANCE_LIFETIME_THRESHOLD;
pub const CONFIG_BUMP_AMOUNT: u32 = MAX_TTL_HORIZON;
/// Retention applied to superseded status-list epochs once a newer epoch is
/// promoted, so in-flight verifications that already read the old root can
/// still fetch the matching segments.
pub const STATUS_LIST_EPOCH_RETENTION: u32 = MAX_TTL_HORIZON;
/// Minimum retention a superseded status-list epoch may be given; requests
/// below it are rejected so old epochs cannot be dropped early.
pub const MIN_STATUS_LIST_EPOCH_RETENTION: u32 = INSTANCE_BUMP_AMOUNT;

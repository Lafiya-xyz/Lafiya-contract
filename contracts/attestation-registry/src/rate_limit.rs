//! Per-attester rate limits and probation caps.

use crate::{
    admin, storage, AttesterRegistryClient, DataKey, Error, RateLimit, RateLimitHit, RateLimitSet,
    RateWindow, INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD, MAX_RATE_WINDOW_LEDGERS,
};
use soroban_sdk::{Address, Env};

/// See [`crate::AttestationRegistry::set_attestation_rate_limit`].
pub(crate) fn set_attestation_rate_limit(
    env: Env,
    max_per_window: u32,
    window_ledgers: u32,
) -> Result<(), Error> {
    let admin = admin::admin(&env)?;
    admin.require_auth();
    if max_per_window == 0 {
        storage::remove(&env, &DataKey::RateLimit);
    } else {
        if window_ledgers == 0 || window_ledgers > MAX_RATE_WINDOW_LEDGERS {
            return Err(Error::InvalidRateLimit);
        }
        storage::set(
            &env,
            &DataKey::RateLimit,
            &RateLimit {
                max_per_window,
                window_ledgers,
            },
        );
    }
    RateLimitSet {
        max_per_window,
        window_ledgers,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::get_attestation_rate_limit`].
pub(crate) fn get_attestation_rate_limit(env: Env) -> Option<RateLimit> {
    storage::get(&env, &DataKey::RateLimit)
}

/// See [`crate::AttestationRegistry::set_attester_rate_limit`].
pub(crate) fn set_attester_rate_limit(
    env: Env,
    attester: Address,
    max_per_window: u32,
) -> Result<(), Error> {
    let admin = admin::admin(&env)?;
    admin.require_auth();
    let key = DataKey::RateLimitOverride(attester);
    storage::set(&env, &key, &max_per_window);
    storage::extend_ttl(
        &env,
        &key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    Ok(())
}

/// See [`crate::AttestationRegistry::remove_attester_rate_limit`].
pub(crate) fn remove_attester_rate_limit(env: Env, attester: Address) -> Result<(), Error> {
    let admin = admin::admin(&env)?;
    admin.require_auth();
    storage::remove(&env, &DataKey::RateLimitOverride(attester));
    Ok(())
}

/// See [`crate::AttestationRegistry::get_rate_limit_retry_after`].
pub(crate) fn get_rate_limit_retry_after(env: Env, attester: Address) -> Option<u32> {
    let limit: RateLimit = storage::get(&env, &DataKey::RateLimit)?;
    let max = max_per_window(&env, &attester, &limit);
    let window = current_window(&env, &attester, &limit)?;
    if window.count >= max {
        Some(
            window
                .window_start_ledger
                .saturating_add(limit.window_ledgers),
        )
    } else {
        None
    }
}

pub(crate) fn max_per_window(env: &Env, attester: &Address, limit: &RateLimit) -> u32 {
    storage::get(env, &DataKey::RateLimitOverride(attester.clone())).unwrap_or(limit.max_per_window)
}

/// The attester's still-open window, or `None` if it has rolled over or
/// its temporary entry has expired.
pub(crate) fn current_window(
    env: &Env,
    attester: &Address,
    limit: &RateLimit,
) -> Option<RateWindow> {
    let window: RateWindow = storage::get(env, &DataKey::RateWindow(attester.clone()))?;
    let now = env.ledger().sequence();
    if now
        >= window
            .window_start_ledger
            .saturating_add(limit.window_ledgers)
    {
        None
    } else {
        Some(window)
    }
}

/// Count one attestation against `attester`'s window, or fail with
/// `RateLimited` if the window is full. The window lives in temporary
/// storage; if the entry is archived early the attester simply starts a
/// fresh window (fails open), which is acceptable for rate limiting.
pub(crate) fn consume_rate_limit(env: &Env, attester: &Address) -> Result<(), Error> {
    consume_rate_limit_units(env, attester, 1)
}

/// Like `consume_rate_limit`, charging `units` attestations at once.
pub(crate) fn consume_rate_limit_units(
    env: &Env,
    attester: &Address,
    units: u32,
) -> Result<(), Error> {
    let limit: RateLimit = match storage::get(env, &DataKey::RateLimit) {
        Some(limit) => limit,
        None => return Ok(()),
    };
    let max = max_per_window(env, attester, &limit);
    let now = env.ledger().sequence();
    let mut window = current_window(env, attester, &limit).unwrap_or(RateWindow {
        window_start_ledger: now,
        count: 0,
    });
    if window.count.saturating_add(units) > max {
        return Err(Error::RateLimited);
    }
    window.count += units;

    let window_end = window
        .window_start_ledger
        .saturating_add(limit.window_ledgers);
    let key = DataKey::RateWindow(attester.clone());
    storage::set(env, &key, &window);
    let remaining = window_end - now;
    storage::extend_ttl(env, &key, remaining, remaining);

    if window.count == max {
        RateLimitHit {
            attester: attester.clone(),
            retry_after_ledger: window_end,
            seq: storage::next_event_seq(env),
        }
        .publish(env);
    }
    Ok(())
}

/// Enforce the rate cap an attester is under while on probation. A
/// registry that predates probation (or fails the call) imposes no cap.
pub(crate) fn consume_probation_cap(env: &Env, attester: &Address) -> Result<(), Error> {
    consume_probation_units(env, attester, 1)
}

/// Like `consume_probation_cap`, charging `units` attestations at once.
pub(crate) fn consume_probation_units(
    env: &Env,
    attester: &Address,
    units: u32,
) -> Result<(), Error> {
    let Ok(registry_id) = admin::attester_registry(env) else {
        return Ok(());
    };
    let Ok(Ok(Some(limits))) =
        AttesterRegistryClient::new(env, &registry_id).try_get_probation_limits(attester)
    else {
        return Ok(());
    };
    if limits.rate_cap == 0 {
        return Ok(());
    }
    let now = env.ledger().sequence();
    let key = DataKey::ProbationWindow(attester.clone());
    let mut window = env
        .storage()
        .temporary()
        .get::<_, RateWindow>(&key)
        .filter(|window| {
            now < window
                .window_start_ledger
                .saturating_add(limits.rate_window_ledgers)
        })
        .unwrap_or(RateWindow {
            window_start_ledger: now,
            count: 0,
        });
    if window.count.saturating_add(units) > limits.rate_cap {
        return Err(Error::ProbationRateLimited);
    }
    window.count += units;
    let remaining = window
        .window_start_ledger
        .saturating_add(limits.rate_window_ledgers)
        - now;
    env.storage().temporary().set(&key, &window);
    env.storage()
        .temporary()
        .extend_ttl(&key, remaining, remaining);
    Ok(())
}

//! Epoch budgets bounding total approvals per period.

use crate::admin;
use crate::{DataKey, EpochConfig, EpochConfigApplied, EpochConfigProposed, Error, PendingEpochConfig, EPOCH_CONFIG_DELAY};
use soroban_sdk::Env;

pub fn config(env: &Env) -> Option<EpochConfig> {
    env.storage().instance().get(&DataKey::EpochConfig)
}

pub fn approved(env: &Env) -> i128 {
    env.storage()
        .instance()
        .get(&DataKey::EpochApproved)
        .unwrap_or(0)
}

/// Charge `amount` against the current epoch budget, failing closed with
/// [`Error::EpochBudgetExceeded`] when the cap would be breached.
pub fn charge(env: &Env, amount: i128) -> Result<(), Error> {
    if let Some(config) = config(env) {
        let approved_now = approved(env);
        let next = approved_now
            .checked_add(amount)
            .ok_or(Error::ArithmeticOverflow)?;
        if next > config.epoch_budget {
            return Err(Error::EpochBudgetExceeded);
        }
        env.storage()
            .instance()
            .set(&DataKey::EpochApproved, &next);
    }
    Ok(())
}

pub fn remaining(env: &Env) -> Option<i128> {
    config(env).map(|c| c.epoch_budget.saturating_sub(approved(env)))
}

pub fn propose(
    env: &Env,
    epoch_length: u64,
    epoch_budget: i128,
    rollover: bool,
) -> Result<(), Error> {
    admin::require_admin(env)?;
    if epoch_length == 0 || epoch_budget < 0 {
        return Err(Error::InvalidEpochConfig);
    }
    let effective_at = env.ledger().timestamp().saturating_add(EPOCH_CONFIG_DELAY.get());
    let pending = PendingEpochConfig {
        config: EpochConfig {
            epoch_length,
            epoch_budget,
            rollover,
        },
        effective_at,
    };
    env.storage()
        .instance()
        .set(&DataKey::PendingEpochConfig, &pending);
    EpochConfigProposed {
        epoch_length,
        epoch_budget,
        rollover,
        effective_at,
    }
    .publish(env);
    Ok(())
}

pub fn apply(env: &Env) -> Result<(), Error> {
    let pending: PendingEpochConfig = env
        .storage()
        .instance()
        .get(&DataKey::PendingEpochConfig)
        .ok_or(Error::NoPendingEpochConfig)?;
    if env.ledger().timestamp() < pending.effective_at {
        return Err(Error::DelayNotElapsed);
    }
    let config = pending.config;
    env.storage().instance().set(&DataKey::EpochConfig, &config);
    env.storage().instance().remove(&DataKey::PendingEpochConfig);
    env.storage().instance().set(&DataKey::EpochApproved, &0_i128);
    EpochConfigApplied {
        epoch_length: config.epoch_length,
        epoch_budget: config.epoch_budget,
        rollover: config.rollover,
    }
    .publish(env);
    Ok(())
}

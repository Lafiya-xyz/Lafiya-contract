//! Linear-vesting grants reserved against pool custody.

use crate::{
    admin, treasury, DataKey, Error, VestingClaimed, VestingForfeited, VestingGrant,
    VestingGrantCreated, VESTING_GRANT_DOMAIN,
};
use soroban_sdk::{xdr::ToXdr, Address, Bytes, BytesN, Env};

pub fn get(env: &Env, id: &BytesN<32>) -> Option<VestingGrant> {
    env.storage()
        .persistent()
        .get(&DataKey::VestingGrant(id.clone()))
}

fn save(env: &Env, id: &BytesN<32>, grant: &VestingGrant) {
    env.storage()
        .persistent()
        .set(&DataKey::VestingGrant(id.clone()), grant);
}

pub fn reserved_total(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::ReservedVesting)
        .unwrap_or(0)
}

fn set_reserved(env: &Env, v: i128) {
    env.storage()
        .persistent()
        .set(&DataKey::ReservedVesting, &v);
}

fn next_grant_id(env: &Env, attester: &Address) -> BytesN<32> {
    let count: u64 = env
        .storage()
        .persistent()
        .get(&DataKey::VestingGrantCount)
        .unwrap_or(0)
        .saturating_add(1);
    env.storage()
        .persistent()
        .set(&DataKey::VestingGrantCount, &count);
    let mut preimage = Bytes::from_slice(env, VESTING_GRANT_DOMAIN);
    preimage.append(&attester.to_xdr(env));
    for b in count.to_be_bytes().iter() {
        preimage.push_back(*b);
    }
    env.crypto().sha256(&preimage).into()
}

#[allow(clippy::arithmetic_side_effects)]
fn vested_at(grant: &VestingGrant, now: u64) -> i128 {
    let cliff_end = grant.start.saturating_add(grant.cliff);
    if now < cliff_end {
        return 0;
    }
    let elapsed = now.saturating_sub(grant.start);
    let full = grant.cliff.saturating_add(grant.duration);
    if elapsed >= full {
        return grant.total;
    }
    let after_cliff = elapsed.saturating_sub(grant.cliff);
    if grant.duration == 0 {
        return grant.total;
    }
    let d = grant.duration as i128;
    let a = after_cliff as i128;
    ((grant.total / d) * a + (grant.total % d) * a / d).min(grant.total)
}

pub fn vested_now(env: &Env, id: &BytesN<32>) -> Result<i128, Error> {
    let grant = get(env, id).ok_or(Error::VestingGrantNotFound)?;
    Ok(vested_at(&grant, env.ledger().timestamp()))
}

pub fn create(
    env: &Env,
    attester: &Address,
    total: i128,
    start: u64,
    cliff: u64,
    duration: u64,
) -> Result<BytesN<32>, Error> {
    admin::require_admin(env)?;
    admin::require_not_paused(env)?;

    if total <= 0 {
        return Err(Error::NonPositiveAmount);
    }
    if duration == 0 || cliff > duration {
        return Err(Error::InvalidVestingSchedule);
    }

    let registry_addr = admin::attester_registry(env)?;
    if !crate::AttesterRegistryClient::new(env, &registry_addr).is_attester(attester) {
        return Err(Error::AttesterNotAllowlisted);
    }

    let available = admin::total_deposited(env)
        .checked_sub(admin::total_paid(env))
        .ok_or(Error::ArithmeticOverflow)?
        .checked_sub(reserved_total(env))
        .ok_or(Error::ArithmeticOverflow)?;
    if total > available {
        return Err(Error::InsufficientPoolBalance);
    }

    let now = env.ledger().timestamp();
    let effective_start = if start == 0 { now } else { start };

    let grant = VestingGrant {
        attester: attester.clone(),
        total,
        start: effective_start,
        cliff,
        duration,
        claimed: 0,
        forfeited_at: None,
    };
    let id = next_grant_id(env, attester);
    save(env, &id, &grant);

    let new_reserved = reserved_total(env)
        .checked_add(total)
        .ok_or(Error::ArithmeticOverflow)?;
    set_reserved(env, new_reserved);

    admin::bump_instance(env);
    VestingGrantCreated {
        grant_id: id.clone(),
        attester: attester.clone(),
        total,
        start: effective_start,
        cliff,
        duration,
    }
    .publish(env);
    Ok(id)
}

pub fn claim(env: &Env, id: &BytesN<32>) -> Result<i128, Error> {
    admin::require_not_paused(env)?;

    let mut grant = get(env, id).ok_or(Error::VestingGrantNotFound)?;

    if grant.forfeited_at.is_some() {
        return Err(Error::VestingGrantForfeited);
    }

    let registry_addr = admin::attester_registry(env)?;
    if !crate::AttesterRegistryClient::new(env, &registry_addr).is_attester(&grant.attester) {
        return Err(Error::AttesterNotAllowlisted);
    }

    grant.attester.require_auth();

    let now = env.ledger().timestamp();
    let vested = vested_at(&grant, now);
    let claimable = vested
        .checked_sub(grant.claimed)
        .ok_or(Error::ArithmeticOverflow)?;
    if claimable <= 0 {
        return Err(Error::NothingToClaim);
    }

    let recipient = crate::work_items::resolve_payout(env, &grant.attester, now)
        .unwrap_or(grant.attester.clone());

    treasury::transfer_out(env, &recipient, claimable)?;

    grant.claimed = grant
        .claimed
        .checked_add(claimable)
        .ok_or(Error::ArithmeticOverflow)?;
    save(env, id, &grant);

    let new_paid = admin::total_paid(env)
        .checked_add(claimable)
        .ok_or(Error::ArithmeticOverflow)?;
    admin::set_total_paid(env, new_paid);

    let new_reserved = reserved_total(env)
        .checked_sub(claimable)
        .ok_or(Error::ArithmeticOverflow)?;
    set_reserved(env, new_reserved);

    admin::bump_instance(env);
    VestingClaimed {
        grant_id: id.clone(),
        attester: grant.attester.clone(),
        amount: claimable,
    }
    .publish(env);
    Ok(claimable)
}

pub fn forfeit(env: &Env, id: &BytesN<32>) -> Result<(), Error> {
    admin::require_admin(env)?;
    admin::require_not_paused(env)?;

    let mut grant = get(env, id).ok_or(Error::VestingGrantNotFound)?;

    if grant.forfeited_at.is_some() {
        return Err(Error::VestingGrantAlreadyForfeited);
    }

    let now = env.ledger().timestamp();
    let vested = vested_at(&grant, now);
    let unvested = grant
        .total
        .checked_sub(vested)
        .ok_or(Error::ArithmeticOverflow)?;

    let new_reserved = reserved_total(env)
        .checked_sub(unvested)
        .ok_or(Error::ArithmeticOverflow)?;
    set_reserved(env, new_reserved);

    grant.forfeited_at = Some(now);
    save(env, id, &grant);

    let by = admin::admin(env)?;
    admin::bump_instance(env);
    VestingForfeited {
        grant_id: id.clone(),
        attester: grant.attester.clone(),
        returned: unvested,
        by,
    }
    .publish(env);
    Ok(())
}

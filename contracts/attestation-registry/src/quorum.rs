//! Record classes, co-attestation and quorum policy.

use crate::{
    admin, storage, DataKey, Error, QuorumPolicy, QuorumPolicySet, QuorumSnapshot, QuorumStatus,
    RecordQuorumReevaluated, INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD, MAX_CO_ATTESTERS,
};
use soroban_sdk::{Address, BytesN, Env, Symbol, Vec};

/// See [`crate::AttestationRegistry::set_quorum_policy`].
pub(crate) fn set_quorum_policy(
    env: Env,
    record_class: Symbol,
    required: u32,
) -> Result<(), Error> {
    admin::admin(&env)?.require_auth();
    let key = DataKey::QuorumPolicy(record_class.clone());
    let version: u32 = env
        .storage()
        .instance()
        .get(&DataKey::QuorumPolicyVersion)
        .unwrap_or(0);
    env.storage()
        .instance()
        .set(&DataKey::QuorumPolicyVersion, &version.saturating_add(1));
    if required == 0 {
        env.storage().instance().remove(&key);
    } else {
        env.storage()
            .instance()
            .set(&key, &QuorumPolicy { required });
    }
    QuorumPolicySet {
        record_class,
        required,
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::set_record_class`].
pub(crate) fn set_record_class(
    env: Env,
    record_hash: BytesN<32>,
    record_class: Symbol,
) -> Result<(), Error> {
    admin::admin(&env)?.require_auth();
    if has_any_attestation(&env, &record_hash) {
        return Err(Error::RecordClassLocked);
    }
    env.storage()
        .persistent()
        .set(&DataKey::RecordClass(record_hash), &record_class);
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(())
}

/// See [`crate::AttestationRegistry::co_attest`].
pub(crate) fn co_attest(
    env: Env,
    attester: Address,
    record_hash: BytesN<32>,
) -> Result<u32, Error> {
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;

    let key = DataKey::CoAttesters(record_hash.clone());
    let mut set: Vec<Address> = env
        .storage()
        .persistent()
        .get(&key)
        .unwrap_or_else(|| Vec::new(&env));
    if set.contains(&attester) {
        return Ok(set.len());
    }
    if set.len() >= MAX_CO_ATTESTERS {
        return Ok(set.len());
    }
    snapshot_quorum_if_absent(&env, &record_hash);
    set.push_back(attester);
    env.storage().persistent().set(&key, &set);
    env.storage()
        .persistent()
        .extend_ttl(&key, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(set.len())
}

/// See [`crate::AttestationRegistry::get_quorum_status`].
pub(crate) fn get_quorum_status(env: Env, record_hash: BytesN<32>) -> QuorumStatus {
    let set: Vec<Address> = env
        .storage()
        .persistent()
        .get(&DataKey::CoAttesters(record_hash.clone()))
        .unwrap_or_else(|| Vec::new(&env));
    let snapshot = env
        .storage()
        .persistent()
        .get::<_, QuorumSnapshot>(&DataKey::RecordQuorumSnapshot(record_hash.clone()))
        .unwrap_or_else(|| current_quorum(&env, &record_hash));
    let count = set.len();
    QuorumStatus {
        count,
        required: snapshot.required,
        satisfied: snapshot.required == 0 || count >= snapshot.required,
        policy_version: snapshot.policy_version,
    }
}

/// See [`crate::AttestationRegistry::reevaluate_record`].
pub(crate) fn reevaluate_record(
    env: Env,
    record_hash: BytesN<32>,
) -> Result<QuorumSnapshot, Error> {
    admin::admin(&env)?.require_auth();
    let key = DataKey::RecordQuorumSnapshot(record_hash.clone());
    let old_policy_version = env
        .storage()
        .persistent()
        .get::<_, QuorumSnapshot>(&key)
        .map(|snapshot| snapshot.policy_version)
        .unwrap_or(0);
    let snapshot = current_quorum(&env, &record_hash);
    storage::set(&env, &key, &snapshot);
    RecordQuorumReevaluated {
        record_hash,
        old_policy_version,
        new_policy_version: snapshot.policy_version,
        required: snapshot.required,
    }
    .publish(&env);
    Ok(snapshot)
}

/// Whether `record_hash` has any attestation or co-attestation.
pub(crate) fn has_any_attestation(env: &Env, record_hash: &BytesN<32>) -> bool {
    storage::has(env, &DataKey::AttestationSequence(record_hash.clone()))
        || env
            .storage()
            .persistent()
            .get::<_, Vec<Address>>(&DataKey::CoAttesters(record_hash.clone()))
            .is_some_and(|set| !set.is_empty())
}

/// The quorum requirement the current policy assigns to `record_hash`.
pub(crate) fn current_quorum(env: &Env, record_hash: &BytesN<32>) -> QuorumSnapshot {
    let required = env
        .storage()
        .persistent()
        .get::<_, Symbol>(&DataKey::RecordClass(record_hash.clone()))
        .and_then(|class| {
            env.storage()
                .instance()
                .get::<_, QuorumPolicy>(&DataKey::QuorumPolicy(class))
        })
        .map(|policy| policy.required)
        .unwrap_or(0);
    QuorumSnapshot {
        policy_version: env
            .storage()
            .instance()
            .get(&DataKey::QuorumPolicyVersion)
            .unwrap_or(0),
        required,
    }
}

/// Snapshot the current quorum policy for `record_hash` unless one exists.
pub(crate) fn snapshot_quorum_if_absent(env: &Env, record_hash: &BytesN<32>) {
    let key = DataKey::RecordQuorumSnapshot(record_hash.clone());
    if !storage::has(env, &key) {
        storage::set(env, &key, &current_quorum(env, record_hash));
    }
}

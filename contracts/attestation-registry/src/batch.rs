//! Batched submissions and anchored Merkle batches.

use crate::{
    admin, attest, rate_limit, storage, Attestation, AttestationBatch, AttestationBatchAnchored,
    AttestationBatchLeafRevoked, AttestationBatchRevoked, AttestationRequest, DataKey, Error, Role,
    BATCH_LIMIT, INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD, LEAF_SEGMENT_BITS,
    MAX_BATCH_LEAVES,
};
use soroban_sdk::{Address, BytesN, Env, Vec};

/// See [`crate::AttestationRegistry::batch_attest`].
pub(crate) fn batch_attest(
    env: Env,
    requests: Vec<AttestationRequest>,
) -> Result<Vec<Attestation>, Error> {
    if requests.len() > BATCH_LIMIT {
        return Err(Error::BatchTooLarge);
    }
    admin::require_not_paused(&env)?;

    let mut checked_attesters: Vec<Address> = Vec::new(&env);
    let mut results = Vec::new(&env);

    // loop-bound: BATCH_LIMIT -- <=50 requests, one persistent read/write each
    for request in requests.iter() {
        if !checked_attesters.contains(&request.attester) {
            request.attester.require_auth();
            admin::require_allowlisted_attester(&env, &request.attester)?;
            checked_attesters.push_back(request.attester.clone());
        }

        let attestation = attest::record_attestation(
            &env,
            request.attester,
            request.patient,
            request.record_hash,
            0,
            request.previous_record_hash,
            None,
        )?;
        results.push_back(attestation);
    }

    Ok(results)
}

/// See [`crate::AttestationRegistry::anchor_batch`].
pub(crate) fn anchor_batch(
    env: Env,
    attester: Address,
    root: BytesN<32>,
    leaf_count: u32,
) -> Result<AttestationBatch, Error> {
    attester.require_auth();
    admin::require_not_paused(&env)?;

    if leaf_count == 0 {
        return Err(Error::EmptyBatch);
    }
    if leaf_count > MAX_BATCH_LEAVES {
        return Err(Error::BatchTooLarge);
    }

    admin::require_allowlisted_attester(&env, &attester)?;

    let key = DataKey::AttesterBatch(attester.clone(), root.clone());
    if find_batch(&env, &attester, &root).is_some() {
        return Err(Error::BatchAlreadyAnchored);
    }
    // Batches are charged one rate-limit and probation unit per leaf.
    rate_limit::consume_rate_limit_units(&env, &attester, leaf_count)?;
    rate_limit::consume_probation_units(&env, &attester, leaf_count)?;

    let batch = AttestationBatch {
        attester: attester.clone(),
        timestamp: env.ledger().timestamp(),
        leaf_count,
    };
    storage::set(&env, &key, &batch);
    storage::extend_ttl(
        &env,
        &key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

    AttestationBatchAnchored {
        root,
        attester,
        timestamp: batch.timestamp,
        leaf_count,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);

    Ok(batch)
}

/// See [`crate::AttestationRegistry::get_attestation_batch`].
pub(crate) fn get_attestation_batch(
    env: Env,
    attester: Address,
    root: BytesN<32>,
) -> Option<AttestationBatch> {
    find_batch(&env, &attester, &root)
}

/// See [`crate::AttestationRegistry::revoke_batch`].
pub(crate) fn revoke_batch(
    env: Env,
    caller: Address,
    attester: Address,
    root: BytesN<32>,
) -> Result<(), Error> {
    require_batch_revoker(&env, &caller, &attester)?;
    find_batch(&env, &attester, &root).ok_or(Error::BatchNotFound)?;
    let key = DataKey::BatchRevoked(attester.clone(), root.clone());
    storage::set(&env, &key, &true);
    storage::extend_ttl(
        &env,
        &key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    AttestationBatchRevoked {
        root,
        attester,
        by: caller,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::revoke_batch_leaf`].
pub(crate) fn revoke_batch_leaf(
    env: Env,
    caller: Address,
    attester: Address,
    root: BytesN<32>,
    leaf_index: u32,
) -> Result<(), Error> {
    require_batch_revoker(&env, &caller, &attester)?;
    let batch = find_batch(&env, &attester, &root).ok_or(Error::BatchNotFound)?;
    if leaf_index >= batch.leaf_count {
        return Err(Error::LeafIndexOutOfRange);
    }
    let key = DataKey::BatchLeafRevoked(
        attester.clone(),
        root.clone(),
        leaf_index / LEAF_SEGMENT_BITS,
    );
    let bits: u128 = storage::get(&env, &key).unwrap_or(0);
    storage::set(
        &env,
        &key,
        &(bits | (1u128 << (leaf_index % LEAF_SEGMENT_BITS))),
    );
    storage::extend_ttl(
        &env,
        &key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    AttestationBatchLeafRevoked {
        root,
        attester,
        leaf_index,
        by: caller,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::is_batch_leaf_revoked`].
pub(crate) fn is_batch_leaf_revoked(
    env: Env,
    attester: Address,
    root: BytesN<32>,
    leaf_index: u32,
) -> bool {
    if storage::has(&env, &DataKey::BatchRevoked(attester.clone(), root.clone())) {
        return true;
    }
    let key = DataKey::BatchLeafRevoked(attester, root, leaf_index / LEAF_SEGMENT_BITS);
    let bits: u128 = storage::get(&env, &key).unwrap_or(0);
    bits & (1u128 << (leaf_index % LEAF_SEGMENT_BITS)) != 0
}

/// Resolve a batch by attester, falling back to the legacy root-only key
/// for batches anchored before namespacing (only if the attester matches).
pub(crate) fn find_batch(
    env: &Env,
    attester: &Address,
    root: &BytesN<32>,
) -> Option<AttestationBatch> {
    storage::get(env, &DataKey::AttesterBatch(attester.clone(), root.clone())).or_else(|| {
        storage::get::<_, AttestationBatch>(env, &DataKey::AttestationBatch(root.clone()))
            .filter(|batch| &batch.attester == attester)
    })
}

/// Batch revocation is allowed for the anchoring attester or a Revoker.
pub(crate) fn require_batch_revoker(
    env: &Env,
    caller: &Address,
    attester: &Address,
) -> Result<(), Error> {
    if caller == attester {
        caller.require_auth();
        Ok(())
    } else {
        admin::require_role(env, Role::Revoker, caller)
    }
}

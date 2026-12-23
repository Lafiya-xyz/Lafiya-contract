//! Recording, withdrawing and revoking attestations.

use crate::{
    admin, consent, history, rate_limit, storage, Attestation, AttestationCoverageRecorded,
    AttestationRecorded, AttestationRevoked, AttestationScope, AttestationWithdrawn,
    AttesterRegistryClient, ConsentSource, DataKey, Error, FacilityRegistryClient, FieldCoverage,
    HistoryLayout, RecordVersionLinked, Role, COVERAGE_BITS_V1, COVERAGE_VERSION,
    EVENT_SCHEMA_VERSION, INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD, MAX_HISTORY,
};
use soroban_sdk::{Address, BytesN, Env, Symbol, Vec};

/// See [`crate::AttestationRegistry::attest`].
pub(crate) fn attest(
    env: Env,
    attester: Address,
    patient: Address,
    record_hash: BytesN<32>,
) -> Result<Attestation, Error> {
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;
    record_attestation(&env, attester, patient, record_hash, 0, None, None)
}

/// See [`crate::AttestationRegistry::attest_with_session`].
pub(crate) fn attest_with_session(
    env: Env,
    session_pk: Address,
    patient: Address,
    record_hash: BytesN<32>,
) -> Result<Attestation, Error> {
    session_pk.require_auth();
    admin::require_not_paused(&env)?;

    let attester = admin::resolve_session(&env, &session_pk)?;
    admin::require_allowlisted_attester(&env, &attester)?;
    record_attestation(&env, attester, patient, record_hash, 0, None, None)
}

/// See [`crate::AttestationRegistry::attest_versioned`].
pub(crate) fn attest_versioned(
    env: Env,
    attester: Address,
    patient: Address,
    record_hash: BytesN<32>,
    commitment_version: u32,
) -> Result<Attestation, Error> {
    if commitment_version > u8::MAX as u32 {
        return Err(Error::InvalidCommitmentVersion);
    }
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;
    record_attestation(
        &env,
        attester,
        patient,
        record_hash,
        commitment_version,
        None,
        None,
    )
}

/// See [`crate::AttestationRegistry::attest_with_coverage`].
pub(crate) fn attest_with_coverage(
    env: Env,
    attester: Address,
    patient: Address,
    record_hash: BytesN<32>,
    coverage_version: u32,
    coverage_bitmap: u32,
) -> Result<Attestation, Error> {
    if coverage_version != COVERAGE_VERSION
        || coverage_bitmap == 0
        || coverage_bitmap & !COVERAGE_BITS_V1 != 0
    {
        return Err(Error::InvalidCoverage);
    }
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;
    let attestation = record_attestation(
        &env,
        attester.clone(),
        patient,
        record_hash.clone(),
        0,
        None,
        None,
    )?;
    let key = DataKey::AttestationCoverage(record_hash.clone(), attester.clone());
    env.storage().persistent().set(
        &key,
        &FieldCoverage {
            version: coverage_version,
            bitmap: coverage_bitmap,
        },
    );
    AttestationCoverageRecorded {
        record_hash,
        attester,
        coverage_version,
        coverage_bitmap,
    }
    .publish(&env);
    Ok(attestation)
}

/// See [`crate::AttestationRegistry::attest_version`].
pub(crate) fn attest_version(
    env: Env,
    attester: Address,
    patient: Address,
    record_hash: BytesN<32>,
    previous_record_hash: BytesN<32>,
) -> Result<Attestation, Error> {
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;
    record_attestation(
        &env,
        attester,
        patient,
        record_hash,
        0,
        Some(previous_record_hash),
        None,
    )
}

/// See [`crate::AttestationRegistry::attest_with_scope`].
pub(crate) fn attest_with_scope(
    env: Env,
    attester: Address,
    patient: Address,
    record_hash: BytesN<32>,
    class: Option<Symbol>,
    facility_id: Option<u64>,
) -> Result<Attestation, Error> {
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;
    if let Some(class) = class.clone() {
        let registry_id = admin::attester_registry(&env)?;
        match AttesterRegistryClient::new(&env, &registry_id)
            .try_is_class_allowed(&attester, &class)
        {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err(Error::AttesterTierInsufficient),
            _ => return Err(Error::AttesterRegistryUnavailable),
        }
    }
    if let Some(facility_id) = facility_id {
        let facility_registry: Address = env
            .storage()
            .instance()
            .get(&DataKey::FacilityRegistry)
            .ok_or(Error::FacilityRegistryNotSet)?;
        // Prefer the effective-affiliation view, which reports whether the
        // attester is still active. Fall back to the plain affiliation
        // check for facility registries that predate the effective view.
        let facility = FacilityRegistryClient::new(&env, &facility_registry);
        match facility.try_get_effective_affiliation(&facility_id, &attester) {
            Ok(Ok(effective)) => {
                if !effective.affiliated || !effective.attester_active || !effective.facility_active
                {
                    return Err(Error::FacilityNotAffiliated);
                }
            }
            Ok(Err(_)) => return Err(Error::FacilityNotAffiliated),
            Err(_) => match facility.try_is_affiliated(&facility_id, &attester) {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => return Err(Error::FacilityNotAffiliated),
                _ => return Err(Error::FacilityNotAffiliated),
            },
        }
    }
    record_attestation(
        &env,
        attester,
        patient,
        record_hash,
        0,
        None,
        Some(AttestationScope { class, facility_id }),
    )
}

/// See [`crate::AttestationRegistry::revoke_attestation`].
pub(crate) fn revoke_attestation(
    env: Env,
    revoker: Address,
    record_hash: BytesN<32>,
    reason: Symbol,
) -> Result<(), Error> {
    admin::require_role(&env, Role::Revoker, &revoker)?;

    let sequence: u64 = storage::get(&env, &DataKey::AttestationSequence(record_hash.clone()))
        .ok_or(Error::AttestationNotFound)?;

    let mut removed_count = 0u64;
    let mut revoked_attesters: Vec<Address> = Vec::new(&env);
    // loop-bound: MAX_HISTORY -- <=10 persistent reads
    for seq in history::history_start(sequence)..=sequence {
        if history::slot_is_active(&env, &record_hash, seq) {
            removed_count += 1;
            if let Some(attestation) = storage::get::<_, Attestation>(
                &env,
                &DataKey::Attestation(record_hash.clone(), seq),
            ) {
                if !revoked_attesters.contains(&attestation.attester) {
                    revoked_attesters.push_back(attestation.attester);
                }
            }
        }
    }

    storage::set(&env, &DataKey::RecordRevoked(record_hash.clone()), &true);
    storage::set(
        &env,
        &DataKey::RevokedThroughSequence(record_hash.clone()),
        &sequence,
    );
    storage::extend_ttl(
        &env,
        &DataKey::RecordRevoked(record_hash.clone()),
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    storage::extend_ttl(
        &env,
        &DataKey::RevokedThroughSequence(record_hash.clone()),
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );

    AttestationRevoked {
        record_hash,
        by: revoker,
        removed_count,
        reason,
        contract_kind: Symbol::new(&env, "attestation_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);

    // One-way receipt: let the registry count revocations per attester
    // for objective probation-exit criteria. A registry that predates
    // receipts (or fails the call) is ignored.
    for attester in revoked_attesters.iter() {
        emit_revocation_receipt(&env, &attester);
    }

    Ok(())
}

/// See [`crate::AttestationRegistry::withdraw_attestation`].
pub(crate) fn withdraw_attestation(
    env: Env,
    attester: Address,
    record_hash: BytesN<32>,
) -> Result<(), Error> {
    attester.require_auth();

    let sequence: u64 = storage::get(&env, &DataKey::AttestationSequence(record_hash.clone()))
        .ok_or(Error::AttestationNotOwned)?;

    let mut found = false;
    // loop-bound: MAX_HISTORY -- <=10 persistent reads
    for seq in history::history_start(sequence)..=sequence {
        if !history::slot_is_active(&env, &record_hash, seq) {
            continue;
        }
        let owned =
            storage::get::<_, Attestation>(&env, &DataKey::Attestation(record_hash.clone(), seq))
                .is_some_and(|attestation| attestation.attester == attester);
        if owned {
            let key = DataKey::AttestationWithdrawn(record_hash.clone(), seq);
            storage::set(&env, &key, &true);
            storage::extend_ttl(
                &env,
                &key,
                INSTANCE_LIFETIME_THRESHOLD,
                INSTANCE_BUMP_AMOUNT,
            );
            found = true;
        }
    }

    if !found {
        return Err(Error::AttestationNotOwned);
    }

    AttestationWithdrawn {
        record_hash,
        attester,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// Emit a one-way attestation receipt to the registry. Best-effort: a
/// registry that predates receipts (or fails the call) is ignored so the
/// attestation itself is never blocked by counter bookkeeping.
pub(crate) fn emit_attestation_receipt(env: &Env, attester: &Address) {
    let Ok(registry_id) = admin::attester_registry(env) else {
        return;
    };
    let _ = AttesterRegistryClient::new(env, &registry_id).try_record_attestation_receipt(attester);
}

/// Emit a one-way revocation receipt to the registry. Best-effort.
pub(crate) fn emit_revocation_receipt(env: &Env, attester: &Address) {
    let Ok(registry_id) = admin::attester_registry(env) else {
        return;
    };
    let _ = AttesterRegistryClient::new(env, &registry_id).try_record_revocation_receipt(attester);
}

/// Validate and store the optional previous-version link. Returns the
/// previous hash when a new link must be written.
pub(crate) fn check_version_link(
    env: &Env,
    record_hash: &BytesN<32>,
    previous_record_hash: Option<BytesN<32>>,
) -> Result<Option<BytesN<32>>, Error> {
    let Some(previous_hash) = previous_record_hash else {
        return Ok(None);
    };
    if &previous_hash == record_hash
        || history::latest_active(env, &previous_hash).is_none()
        || storage::get::<_, bool>(env, &DataKey::RecordRevoked(previous_hash.clone()))
            .unwrap_or(false)
    {
        return Err(Error::InvalidRecordVersion);
    }

    let existing_previous: Option<BytesN<32>> =
        storage::get(env, &DataKey::PreviousRecordHash(record_hash.clone()));
    let existing_next: Option<BytesN<32>> =
        storage::get(env, &DataKey::NextRecordHash(previous_hash.clone()));
    let current_next: Option<BytesN<32>> =
        storage::get(env, &DataKey::NextRecordHash(record_hash.clone()));
    if existing_previous
        .as_ref()
        .is_some_and(|existing| existing != &previous_hash)
        || existing_next
            .as_ref()
            .is_some_and(|existing| existing != record_hash)
        || (existing_previous.is_none() && current_next.is_some())
    {
        return Err(Error::InvalidRecordVersion);
    }
    Ok(existing_previous.is_none().then_some(previous_hash))
}

/// Shared write path for `attest`, `attest_versioned`, `attest_version`
/// and `batch_attest`. Callers have already checked the attester's
/// authorization, the pause flag and allowlist membership.
pub(crate) fn record_attestation(
    env: &Env,
    attester: Address,
    patient: Address,
    record_hash: BytesN<32>,
    commitment_version: u32,
    previous_record_hash: Option<BytesN<32>>,
    scope: Option<AttestationScope>,
) -> Result<Attestation, Error> {
    record_attestation_with(
        env,
        attester,
        ConsentSource::Grant(patient),
        record_hash,
        commitment_version,
        previous_record_hash,
        scope,
    )
}

pub(crate) fn record_attestation_with(
    env: &Env,
    attester: Address,
    consent: ConsentSource,
    record_hash: BytesN<32>,
    commitment_version: u32,
    previous_record_hash: Option<BytesN<32>>,
    scope: Option<AttestationScope>,
) -> Result<Attestation, Error> {
    let new_previous_link = check_version_link(env, &record_hash, previous_record_hash)?;
    rate_limit::consume_rate_limit(env, &attester)?;
    rate_limit::consume_probation_cap(env, &attester)?;
    let attestation_expires_at = match consent {
        ConsentSource::Grant(patient) => {
            consent::consume_consent(env, &attester, patient, &record_hash)?
        }
        ConsentSource::Token(expires_at) => expires_at.min(
            env.ledger()
                .timestamp()
                .saturating_add(admin::max_attestation_age(env)),
        ),
    };
    env.storage()
        .persistent()
        .remove(&DataKey::AttestationCoverage(
            record_hash.clone(),
            attester.clone(),
        ));

    let attestation = Attestation {
        attester: attester.clone(),
        timestamp: env.ledger().timestamp(),
        commitment_version,
    };

    let sequence: u64 =
        storage::get(env, &DataKey::AttestationSequence(record_hash.clone())).unwrap_or(0);
    let revoked_through = history::revoked_through(env, &record_hash);

    // Refresh this attester's existing live slot, if it has one.
    let existing_sequence = if sequence == 0 {
        None
    } else {
        (history::history_start(sequence)..=sequence).find(|seq| {
            *seq > revoked_through
                && storage::get::<_, Attestation>(
                    env,
                    &DataKey::Attestation(record_hash.clone(), *seq),
                )
                .is_some_and(|existing| existing.attester == attester)
        })
    };

    let mut evicted_sequence = None;
    let stored_sequence = match existing_sequence {
        Some(existing_sequence) => {
            storage::remove(
                env,
                &DataKey::AttestationWithdrawn(record_hash.clone(), existing_sequence),
            );
            existing_sequence
        }
        None => {
            let new_sequence = sequence + 1;
            storage::set(
                env,
                &DataKey::AttestationSequence(record_hash.clone()),
                &new_sequence,
            );
            if new_sequence > MAX_HISTORY {
                let oldest_sequence = new_sequence - MAX_HISTORY;
                env.storage()
                    .persistent()
                    .remove(&DataKey::Attestation(record_hash.clone(), oldest_sequence));
                env.storage()
                    .persistent()
                    .remove(&DataKey::AttestationExpiry(
                        record_hash.clone(),
                        oldest_sequence,
                    ));
                env.storage()
                    .persistent()
                    .remove(&DataKey::AttestationWithdrawn(
                        record_hash.clone(),
                        oldest_sequence,
                    ));
                env.storage()
                    .persistent()
                    .remove(&DataKey::AttestationScope(
                        record_hash.clone(),
                        oldest_sequence,
                    ));
                evicted_sequence = Some(oldest_sequence);
            }
            new_sequence
        }
    };

    storage::set(
        env,
        &DataKey::Attestation(record_hash.clone(), stored_sequence),
        &attestation,
    );
    storage::set(
        env,
        &DataKey::AttestationExpiry(record_hash.clone(), stored_sequence),
        &attestation_expires_at,
    );
    let scope_key = DataKey::AttestationScope(record_hash.clone(), stored_sequence);
    match scope {
        Some(scope) => {
            env.storage().persistent().set(&scope_key, &scope);
            env.storage().persistent().extend_ttl(
                &scope_key,
                INSTANCE_LIFETIME_THRESHOLD,
                INSTANCE_BUMP_AMOUNT,
            );
        }
        None => env.storage().persistent().remove(&scope_key),
    }
    env.storage()
        .persistent()
        .remove(&DataKey::RecordRevoked(record_hash.clone()));

    // Maintain the fixed-size ring buffer for this record. A refresh of
    // an existing slot replaces that slot in place; a new slot appends
    // (or overwrites the oldest entry when full). Either way the write is
    // O(1) rather than rewriting the whole history vector.
    let mut ring =
        history::load_history(env, &record_hash).unwrap_or_else(|| history::empty_ring(env));
    if let Some(existing_sequence) = existing_sequence {
        let cap = MAX_HISTORY as u32;
        let mut replaced = false;
        for i in 0..ring.len {
            let idx = (ring.head + i) % cap;
            if let Some(entry) = ring.entries.get(idx) {
                if entry.attester == attestation.attester {
                    ring.entries.set(idx, attestation.clone());
                    replaced = true;
                    break;
                }
            }
        }
        if !replaced {
            history::ring_push(&mut ring, attestation.clone());
        }
        let _ = existing_sequence;
    } else {
        history::ring_push(&mut ring, attestation.clone());
    }
    let history_key = DataKey::AttestationHistory(record_hash.clone());
    env.storage()
        .persistent()
        .set(&history_key, &HistoryLayout::V2(ring));
    env.storage().persistent().extend_ttl(
        &history_key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );

    // Keep the written entries alive independently of instance storage.
    storage::extend_ttl(
        env,
        &DataKey::Attestation(record_hash.clone(), stored_sequence),
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    storage::extend_ttl(
        env,
        &DataKey::AttestationExpiry(record_hash.clone(), stored_sequence),
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    storage::extend_ttl(
        env,
        &DataKey::AttestationSequence(record_hash.clone()),
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );
    storage::extend_instance_ttl(env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

    if let Some(previous_hash) = new_previous_link {
        storage::set(
            env,
            &DataKey::PreviousRecordHash(record_hash.clone()),
            &previous_hash,
        );
        storage::set(
            env,
            &DataKey::NextRecordHash(previous_hash.clone()),
            &record_hash,
        );
        storage::extend_ttl(
            env,
            &DataKey::PreviousRecordHash(record_hash.clone()),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        storage::extend_ttl(
            env,
            &DataKey::NextRecordHash(previous_hash.clone()),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        RecordVersionLinked {
            previous_record_hash: previous_hash,
            record_hash: record_hash.clone(),
            seq: storage::next_event_seq(env),
        }
        .publish(env);
    }

    AttestationRecorded {
        record_hash,
        attester: attester.clone(),
        timestamp: attestation.timestamp,
        expires_at: attestation_expires_at,
        commitment_version,
        sequence: stored_sequence,
        evicted_sequence,
        contract_kind: Symbol::new(env, "attestation_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
        seq: storage::next_event_seq(env),
    }
    .publish(env);

    // One-way receipt: let the registry count attestations per attester
    // for objective probation-exit criteria.
    emit_attestation_receipt(env, &attester);

    Ok(attestation)
}

//! Verification reads, retained history and TTL extension.

use crate::{
    admin, storage, Attestation, AttestationScope, AttestationStatus, AttestationTtlExtended,
    AttesterAttestationStatus, AttesterRegistryClient, DataKey, Error, FieldCoverage,
    HistoryLayout, HistoryRing, RecordStatus, VerificationState, COVERAGE_VERSION,
    INSTANCE_BUMP_AMOUNT, MAX_HISTORY, MAX_LINEAGE_DEPTH, MAX_TTL_HORIZON,
};
use soroban_sdk::{Address, BytesN, Env, Vec};

/// See [`crate::AttestationRegistry::get_attestation_coverage`].
pub(crate) fn get_attestation_coverage(
    env: Env,
    record_hash: BytesN<32>,
    attester: Address,
) -> Option<FieldCoverage> {
    env.storage()
        .persistent()
        .get(&DataKey::AttestationCoverage(record_hash, attester))
}

/// See [`crate::AttestationRegistry::get_record_coverage`].
pub(crate) fn get_record_coverage(env: Env, record_hash: BytesN<32>) -> Option<FieldCoverage> {
    let mut bitmap = 0u32;
    for attestation in get_attestation_history(env.clone(), record_hash.clone()).iter() {
        if get_attester_attestation_status(
            env.clone(),
            record_hash.clone(),
            attestation.attester.clone(),
        ) != AttesterAttestationStatus::Active
        {
            continue;
        }
        if let Some(c) =
            get_attestation_coverage(env.clone(), record_hash.clone(), attestation.attester)
        {
            bitmap |= c.bitmap;
        }
    }
    (bitmap != 0).then_some(FieldCoverage {
        version: COVERAGE_VERSION,
        bitmap,
    })
}

/// See [`crate::AttestationRegistry::get_attestation_scope`].
pub(crate) fn get_attestation_scope(env: Env, record_hash: BytesN<32>) -> Option<AttestationScope> {
    let (sequence, _) = latest_active(&env, &record_hash)?;
    env.storage()
        .persistent()
        .get(&DataKey::AttestationScope(record_hash, sequence))
}

/// See [`crate::AttestationRegistry::is_verified`].
pub(crate) fn is_verified(env: Env, record_hash: BytesN<32>) -> Result<bool, Error> {
    let Some((sequence, attestation)) = latest_active(&env, &record_hash) else {
        return Ok(false);
    };
    let now = env.ledger().timestamp();
    if attestation.timestamp > now {
        return Ok(false);
    }
    let expiry: Option<u64> =
        storage::get(&env, &DataKey::AttestationExpiry(record_hash, sequence));
    let expired = match expiry {
        Some(expires_at) => now >= expires_at,
        None => now - attestation.timestamp > admin::max_attestation_age(&env),
    };
    if expired {
        return Ok(false);
    }

    let registry_id = admin::attester_registry(&env)?;
    let registry = AttesterRegistryClient::new(&env, &registry_id);
    match registry.try_is_attester(&attestation.attester) {
        Ok(Ok(is_attester)) => Ok(is_attester),
        _ => Err(Error::AttesterRegistryUnavailable),
    }
}

/// See [`crate::AttestationRegistry::is_attestation_trusted`].
pub(crate) fn is_attestation_trusted(env: Env, record_hash: BytesN<32>) -> bool {
    let Some((_, attestation)) = latest_active(&env, &record_hash) else {
        return false;
    };
    let Ok(registry_id) = admin::attester_registry(&env) else {
        return false;
    };
    let registry = AttesterRegistryClient::new(&env, &registry_id);
    match registry.try_get_attester_trust_revoked_after(&attestation.attester) {
        Ok(Ok(Some(cutoff))) => attestation.timestamp < cutoff,
        Ok(Ok(None)) => true,
        _ => false,
    }
}

/// See [`crate::AttestationRegistry::get_attestation`].
pub(crate) fn get_attestation(env: Env, record_hash: BytesN<32>) -> Option<Attestation> {
    latest_active(&env, &record_hash).map(|(_, attestation)| attestation)
}

/// See [`crate::AttestationRegistry::get_attestations`].
pub(crate) fn get_attestations(
    env: Env,
    record_hashes: Vec<BytesN<32>>,
) -> Vec<Option<Attestation>> {
    let mut attestations = Vec::new(&env);
    // loop-bound: ACCEPTED(caller) -- read-only view; caller-supplied length, caller pays, no shared state affected
    for record_hash in record_hashes {
        attestations
            .push_back(latest_active(&env, &record_hash).map(|(_, attestation)| attestation));
    }
    attestations
}

/// See [`crate::AttestationRegistry::get_attestation_status`].
pub(crate) fn get_attestation_status(
    env: Env,
    record_hash: BytesN<32>,
) -> Option<AttestationStatus> {
    let (sequence, attestation) = latest_active(&env, &record_hash)?;
    Some(attestation_status(
        &env,
        &record_hash,
        sequence,
        attestation,
    ))
}

/// See [`crate::AttestationRegistry::get_record_status`].
pub(crate) fn get_record_status(env: Env, record_hash: BytesN<32>) -> RecordStatus {
    if storage::get::<_, bool>(&env, &DataKey::RecordRevoked(record_hash.clone())).unwrap_or(false)
    {
        return RecordStatus::Revoked;
    }
    if latest_active(&env, &record_hash).is_some() {
        return RecordStatus::Verified;
    }
    if storage::has(&env, &DataKey::AttestationSequence(record_hash)) {
        return RecordStatus::Withdrawn;
    }
    RecordStatus::NeverAttested
}

/// See [`crate::AttestationRegistry::get_attester_attestation_status`].
pub(crate) fn get_attester_attestation_status(
    env: Env,
    record_hash: BytesN<32>,
    attester: Address,
) -> AttesterAttestationStatus {
    let Some(sequence) =
        storage::get::<_, u64>(&env, &DataKey::AttestationSequence(record_hash.clone()))
    else {
        return AttesterAttestationStatus::NeverAttested;
    };
    let revoked_through = revoked_through(&env, &record_hash);
    let mut revoked = false;
    let mut withdrawn = false;

    // loop-bound: MAX_HISTORY -- <=10 persistent reads
    for seq in (history_start(sequence)..=sequence).rev() {
        let Some(attestation) =
            storage::get::<_, Attestation>(&env, &DataKey::Attestation(record_hash.clone(), seq))
        else {
            continue;
        };
        if attestation.attester != attester {
            continue;
        }
        if seq <= revoked_through {
            revoked = true;
        } else if storage::has(
            &env,
            &DataKey::AttestationWithdrawn(record_hash.clone(), seq),
        ) {
            withdrawn = true;
        } else {
            return AttesterAttestationStatus::Active;
        }
    }

    if withdrawn {
        AttesterAttestationStatus::Withdrawn
    } else if revoked {
        AttesterAttestationStatus::Revoked
    } else {
        AttesterAttestationStatus::NeverAttested
    }
}

/// See [`crate::AttestationRegistry::get_previous_record_hash`].
pub(crate) fn get_previous_record_hash(env: Env, record_hash: BytesN<32>) -> Option<BytesN<32>> {
    storage::get(&env, &DataKey::PreviousRecordHash(record_hash))
}

/// See [`crate::AttestationRegistry::get_next_record_hash`].
pub(crate) fn get_next_record_hash(env: Env, record_hash: BytesN<32>) -> Option<BytesN<32>> {
    storage::get(&env, &DataKey::NextRecordHash(record_hash))
}

/// See [`crate::AttestationRegistry::extend_attestation_ttl`].
pub(crate) fn extend_attestation_ttl(
    env: Env,
    record_hash: BytesN<32>,
    extend_to: u64,
) -> Result<u64, Error> {
    let (sequence, _) = latest_active(&env, &record_hash).ok_or(Error::AttestationNotFound)?;
    let now = env.ledger().timestamp();
    let horizon = now
        .checked_add(MAX_TTL_HORIZON)
        .ok_or(Error::TimestampOverflow)?;
    let target = extend_to.min(horizon);
    if target <= now {
        return Err(Error::TtlNotExtended);
    }

    let current: u64 = env
        .storage()
        .persistent()
        .get(&DataKey::AttestationExpiry(record_hash.clone(), sequence))
        .unwrap_or(0);
    if target <= current {
        return Err(Error::TtlNotExtended);
    }

    let expiry_key = DataKey::AttestationExpiry(record_hash.clone(), sequence);
    env.storage().persistent().set(&expiry_key, &target);
    let bump = ttl_bump_ledgers(&env, target);
    env.storage()
        .persistent()
        .extend_ttl(&expiry_key, bump, bump);
    env.storage().persistent().extend_ttl(
        &DataKey::Attestation(record_hash.clone(), sequence),
        bump,
        bump,
    );
    env.storage().persistent().extend_ttl(
        &DataKey::AttestationSequence(record_hash.clone()),
        bump,
        bump,
    );

    AttestationTtlExtended {
        record_hash,
        by: env.current_contract_address(),
        extend_to: target,
    }
    .publish(&env);

    Ok(target)
}

/// See [`crate::AttestationRegistry::get_record_lineage`].
pub(crate) fn get_record_lineage(env: Env, record_hash: BytesN<32>, max: u32) -> Vec<BytesN<32>> {
    let limit = max.min(MAX_LINEAGE_DEPTH);
    let mut lineage = Vec::new(&env);
    let mut current = Some(record_hash);
    while let Some(hash) = current {
        if lineage.len() >= limit || lineage.contains(&hash) {
            break;
        }
        current = storage::get(&env, &DataKey::NextRecordHash(hash.clone()));
        lineage.push_back(hash);
    }
    lineage
}

/// See [`crate::AttestationRegistry::get_verification_state`].
pub(crate) fn get_verification_state(env: Env, record_hash: BytesN<32>) -> VerificationState {
    if env
        .storage()
        .persistent()
        .get::<_, bool>(&DataKey::RecordRevoked(record_hash.clone()))
        .unwrap_or(false)
    {
        return VerificationState::Revoked;
    }
    if latest_active(&env, &record_hash).is_none() {
        return if env
            .storage()
            .persistent()
            .has(&DataKey::AttestationSequence(record_hash))
        {
            VerificationState::Withdrawn
        } else {
            VerificationState::NeverAttested
        };
    }
    if env
        .storage()
        .persistent()
        .get::<_, u32>(&DataKey::DisputeCount(record_hash.clone()))
        .unwrap_or(0)
        > 0
    {
        return VerificationState::Disputed;
    }
    VerificationState::Verified
}

/// See [`crate::AttestationRegistry::get_attestation_history`].
pub(crate) fn get_attestation_history(env: Env, record_hash: BytesN<32>) -> Vec<Attestation> {
    match load_history(&env, &record_hash) {
        Some(ring) => ring_to_vec(&env, &ring),
        None => Vec::new(&env),
    }
}

/// See [`crate::AttestationRegistry::get_attestation_history_status`].
pub(crate) fn get_attestation_history_status(
    env: Env,
    record_hash: BytesN<32>,
) -> Vec<AttestationStatus> {
    let mut history = Vec::new(&env);
    let Some(ring) = load_history(&env, &record_hash) else {
        return history;
    };
    let sequence: u64 = env
        .storage()
        .persistent()
        .get(&DataKey::AttestationSequence(record_hash.clone()))
        .unwrap_or(0);
    let cap = MAX_HISTORY as u32;
    for i in 0..ring.len {
        let idx = (ring.head + i) % cap;
        if let Some(attestation) = ring.entries.get(idx) {
            // The slot's sequence is the newest sequence minus the
            // distance from the newest logical entry.
            let seq = sequence.saturating_sub((ring.len - 1 - i) as u64);
            history.push_back(attestation_status(&env, &record_hash, seq, attestation));
        }
    }
    history
}

/// Convert a target timestamp into a ledger-count bump, clamped to the
/// instance TTL policy so the entry stays within network limits.
///
/// Uses the declared close-time assumption (with safety factor) from
/// `lafiya_contract_common::time` rather than a hard-coded ledger rate.
pub(crate) fn ttl_bump_ledgers(env: &Env, target: u64) -> u32 {
    let now = env.ledger().timestamp();
    let seconds = lafiya_contract_common::time::Seconds::new(target.saturating_sub(now));
    let ledgers = seconds.to_ledgers_assuming_close_time();
    ledgers.ledgers().min(INSTANCE_BUMP_AMOUNT)
}

/// Load the versioned history layout for `record_hash`, converting a
/// legacy `V1` vector into a `V2` ring buffer in memory. The converted
/// layout is only persisted by the next write.
pub(crate) fn load_history(env: &Env, record_hash: &BytesN<32>) -> Option<HistoryRing> {
    let layout: HistoryLayout = env
        .storage()
        .persistent()
        .get(&DataKey::AttestationHistory(record_hash.clone()))?;
    Some(match layout {
        HistoryLayout::V2(ring) => ring,
        HistoryLayout::V1(entries) => ring_from_vec(env, entries),
    })
}

/// Build a ring buffer from a legacy oldest-to-newest vector, retaining
/// at most the newest `MAX_HISTORY` entries.
pub(crate) fn ring_from_vec(env: &Env, entries: Vec<Attestation>) -> HistoryRing {
    let mut ring = empty_ring(env);
    let len = entries.len();
    let start = len.saturating_sub(MAX_HISTORY as u32);
    for i in start..len {
        if let Some(attestation) = entries.get(i) {
            ring_push(&mut ring, attestation);
        }
    }
    ring
}

pub(crate) fn empty_ring(env: &Env) -> HistoryRing {
    let mut entries = Vec::new(env);
    for _ in 0..MAX_HISTORY {
        entries.push_back(Attestation {
            attester: env.current_contract_address(),
            timestamp: 0,
            commitment_version: 0,
        });
    }
    HistoryRing {
        entries,
        head: 0,
        len: 0,
    }
}

/// Append `attestation` to the ring, overwriting the oldest slot when
/// full. O(1).
pub(crate) fn ring_push(ring: &mut HistoryRing, attestation: Attestation) {
    let cap = MAX_HISTORY as u32;
    if ring.len < cap {
        let idx = (ring.head + ring.len) % cap;
        ring.entries.set(idx, attestation);
        ring.len += 1;
    } else {
        ring.entries.set(ring.head, attestation);
        ring.head = (ring.head + 1) % cap;
    }
}

/// Return the ring's entries in logical oldest-to-newest order.
pub(crate) fn ring_to_vec(env: &Env, ring: &HistoryRing) -> Vec<Attestation> {
    let mut out = Vec::new(env);
    let cap = MAX_HISTORY as u32;
    for i in 0..ring.len {
        let idx = (ring.head + i) % cap;
        if let Some(attestation) = ring.entries.get(idx) {
            out.push_back(attestation);
        }
    }
    out
}

/// First retained slot sequence for a record whose newest slot is `sequence`.
pub(crate) fn history_start(sequence: u64) -> u64 {
    sequence.saturating_sub(MAX_HISTORY - 1).max(1)
}

pub(crate) fn revoked_through(env: &Env, record_hash: &BytesN<32>) -> u64 {
    storage::get(env, &DataKey::RevokedThroughSequence(record_hash.clone())).unwrap_or(0)
}

/// Whether the slot exists and is neither revoked nor withdrawn.
pub(crate) fn slot_is_active(env: &Env, record_hash: &BytesN<32>, seq: u64) -> bool {
    seq > revoked_through(env, record_hash)
        && storage::has(env, &DataKey::Attestation(record_hash.clone(), seq))
        && !storage::has(
            env,
            &DataKey::AttestationWithdrawn(record_hash.clone(), seq),
        )
}

/// The active slot with the newest timestamp (highest sequence wins ties).
pub(crate) fn latest_active(env: &Env, record_hash: &BytesN<32>) -> Option<(u64, Attestation)> {
    let sequence: u64 = storage::get(env, &DataKey::AttestationSequence(record_hash.clone()))?;
    let revoked_through = revoked_through(env, record_hash);

    let mut best: Option<(u64, Attestation)> = None;
    // loop-bound: MAX_HISTORY -- <=10 persistent reads
    for seq in (history_start(sequence)..=sequence).rev() {
        if seq <= revoked_through
            || storage::has(
                env,
                &DataKey::AttestationWithdrawn(record_hash.clone(), seq),
            )
        {
            continue;
        }
        let Some(attestation) =
            storage::get::<_, Attestation>(env, &DataKey::Attestation(record_hash.clone(), seq))
        else {
            continue;
        };
        let newer = best
            .as_ref()
            .is_none_or(|(_, current)| attestation.timestamp > current.timestamp);
        if newer {
            best = Some((seq, attestation));
        }
    }
    best
}

pub(crate) fn attestation_status(
    env: &Env,
    record_hash: &BytesN<32>,
    sequence: u64,
    attestation: Attestation,
) -> AttestationStatus {
    let expires_at: Option<u64> = storage::get(
        env,
        &DataKey::AttestationExpiry(record_hash.clone(), sequence),
    );
    let is_expired = expires_at
        .map(|expiry| env.ledger().timestamp() >= expiry)
        .unwrap_or(true);
    AttestationStatus {
        attestation,
        expires_at,
        is_expired,
    }
}

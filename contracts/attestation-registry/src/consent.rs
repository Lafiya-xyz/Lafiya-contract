//! Patient consent grants and off-chain consent tokens.

use crate::{
    admin, attest, storage, Attestation, ConsentRevoked, ConsentSource, DataKey, Error,
    CONSENT_TOKEN_DOMAIN, CONSENT_TTL_BUMP, CONSENT_TTL_THRESHOLD, CONSENT_VALIDITY_SECONDS,
    INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD,
};
use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{Address, Bytes, BytesN, Env};

/// See [`crate::AttestationRegistry::consent_attestation`].
pub(crate) fn consent_attestation(
    env: Env,
    patient: Address,
    attester: Address,
    record_hash: BytesN<32>,
    attestation_expires_at: u64,
) -> Result<(), Error> {
    patient.require_auth();
    admin::require_not_paused(&env)?;

    let now = env.ledger().timestamp();
    if attestation_expires_at <= now
        || attestation_expires_at > now.saturating_add(admin::max_attestation_age(&env))
    {
        return Err(Error::InvalidAttestationExpiry);
    }

    admin::require_allowlisted_attester(&env, &attester)?;

    let expires_at = env
        .ledger()
        .timestamp()
        .checked_add(CONSENT_VALIDITY_SECONDS)
        .ok_or(Error::TimestampOverflow)?;
    let key = DataKey::PatientConsent(record_hash.clone(), patient.clone(), attester.clone());
    storage::set(&env, &key, &expires_at);
    let validity_key = DataKey::PatientConsentValidity(record_hash, patient, attester);
    storage::set(&env, &validity_key, &attestation_expires_at);
    storage::extend_ttl(&env, &key, CONSENT_TTL_THRESHOLD, CONSENT_TTL_BUMP);
    storage::extend_ttl(&env, &validity_key, CONSENT_TTL_THRESHOLD, CONSENT_TTL_BUMP);
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

    Ok(())
}

/// See [`crate::AttestationRegistry::revoke_consent`].
pub(crate) fn revoke_consent(
    env: Env,
    patient: Address,
    attester: Address,
    record_hash: BytesN<32>,
) -> Result<(), Error> {
    patient.require_auth();
    let key = DataKey::PatientConsent(record_hash.clone(), patient.clone(), attester.clone());
    if !storage::has(&env, &key) {
        return Err(Error::PatientConsentRequired);
    }
    storage::remove(&env, &key);
    storage::remove(
        &env,
        &DataKey::PatientConsentValidity(record_hash.clone(), patient.clone(), attester.clone()),
    );
    ConsentRevoked {
        record_hash,
        patient,
        attester,
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::attest_with_consent_token`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn attest_with_consent_token(
    env: Env,
    attester: Address,
    record_hash: BytesN<32>,
    patient_key: BytesN<32>,
    nonce: BytesN<32>,
    expires_at: u64,
    attestation_expires_at: u64,
    signature: BytesN<64>,
) -> Result<Attestation, Error> {
    attester.require_auth();
    admin::require_not_paused(&env)?;
    admin::require_allowlisted_attester(&env, &attester)?;

    let now = env.ledger().timestamp();
    if now >= expires_at {
        return Err(Error::PatientConsentExpired);
    }
    if expires_at - now > CONSENT_VALIDITY_SECONDS {
        return Err(Error::InvalidConsentToken);
    }
    if attestation_expires_at <= now {
        return Err(Error::InvalidAttestationExpiry);
    }

    let digest = consent_token_digest(
        env.clone(),
        record_hash.clone(),
        attester.clone(),
        nonce,
        expires_at,
        attestation_expires_at,
    );
    let marker = DataKey::ConsentTokenUsed(digest.clone());
    if env.storage().temporary().has(&marker) {
        return Err(Error::ConsentTokenReplayed);
    }
    env.crypto()
        .ed25519_verify(&patient_key, &digest.clone().into(), &signature);

    env.storage().temporary().set(&marker, &true);
    env.storage()
        .temporary()
        .extend_ttl(&marker, CONSENT_TTL_BUMP, CONSENT_TTL_BUMP);

    attest::record_attestation_with(
        &env,
        attester,
        ConsentSource::Token(attestation_expires_at),
        record_hash,
        0,
        None,
        None,
    )
}

/// See [`crate::AttestationRegistry::consent_token_digest`].
pub(crate) fn consent_token_digest(
    env: Env,
    record_hash: BytesN<32>,
    attester: Address,
    nonce: BytesN<32>,
    expires_at: u64,
    attestation_expires_at: u64,
) -> BytesN<32> {
    let mut msg = Bytes::from_slice(&env, CONSENT_TOKEN_DOMAIN);
    msg.append(&env.ledger().network_id().into());
    msg.append(&env.current_contract_address().to_xdr(&env));
    msg.append(&record_hash.into());
    msg.append(&attester.to_xdr(&env));
    msg.append(&nonce.into());
    msg.extend_from_array(&expires_at.to_be_bytes());
    msg.extend_from_array(&attestation_expires_at.to_be_bytes());
    env.crypto().sha256(&msg).into()
}

/// Consume the patient's consent grant for this attester and record,
/// returning the effective attestation expiry
/// `min(patient_expiry, now + max_age)`, snapshotted with the maximum age
/// in force at attest time.
pub(crate) fn consume_consent(
    env: &Env,
    attester: &Address,
    patient: Address,
    record_hash: &BytesN<32>,
) -> Result<u64, Error> {
    let consent_key =
        DataKey::PatientConsent(record_hash.clone(), patient.clone(), attester.clone());
    let consent_expires_at: u64 =
        storage::get(env, &consent_key).ok_or(Error::PatientConsentRequired)?;
    if env.ledger().timestamp() >= consent_expires_at {
        return Err(Error::PatientConsentExpired);
    }
    let validity_key =
        DataKey::PatientConsentValidity(record_hash.clone(), patient, attester.clone());
    let attestation_expires_at: u64 =
        storage::get(env, &validity_key).ok_or(Error::PatientConsentRequired)?;
    let now = env.ledger().timestamp();
    if now >= attestation_expires_at {
        return Err(Error::InvalidAttestationExpiry);
    }
    storage::remove(env, &consent_key);
    storage::remove(env, &validity_key);
    Ok(attestation_expires_at.min(now.saturating_add(admin::max_attestation_age(env))))
}

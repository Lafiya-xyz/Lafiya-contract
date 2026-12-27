//! Patient-raised disputes.

use crate::{
    admin, history, AttestationDisputed, AttesterRegistryClient, DataKey, DisputeCleared, Error,
    DISPUTE_DOMAIN, INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD, MAX_DISPUTES_PER_RECORD,
};
use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{Address, Bytes, BytesN, Env};

/// See [`crate::AttestationRegistry::dispute_attestation`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispute_attestation(
    env: Env,
    signer: Address,
    signer_key: BytesN<32>,
    record_hash: BytesN<32>,
    nonce: u64,
    expires_at: u64,
    signature: BytesN<64>,
) -> Result<(), Error> {
    admin::require_not_paused(&env)?;
    if env.ledger().timestamp() > expires_at {
        return Err(Error::DisputeExpired);
    }
    let nonce_key = DataKey::DisputeNonce(signer_key.clone(), nonce);
    if env.storage().persistent().has(&nonce_key) {
        return Err(Error::DisputeNonceUsed);
    }
    let key = DataKey::Disputed(record_hash.clone(), signer.clone());
    if env.storage().persistent().has(&key) {
        return Err(Error::InvalidDisputeSignature);
    }
    let count: u32 = env
        .storage()
        .persistent()
        .get(&DataKey::DisputeCount(record_hash.clone()))
        .unwrap_or(0);
    if count >= MAX_DISPUTES_PER_RECORD {
        return Err(Error::DisputeLimitReached);
    }

    let message = dispute_message_v2(
        &env,
        &env.ledger().network_id(),
        &env.current_contract_address(),
        &record_hash,
        &signer,
        &signer_key,
        nonce,
        expires_at,
    );
    env.crypto()
        .ed25519_verify(&signer_key, &Bytes::from(message), &signature);

    env.storage().persistent().set(&nonce_key, &true);
    env.storage().persistent().extend_ttl(
        &nonce_key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );

    env.storage().persistent().set(&key, &true);
    env.storage()
        .persistent()
        .extend_ttl(&key, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    let count_key = DataKey::DisputeCount(record_hash.clone());
    env.storage().persistent().set(&count_key, &(count + 1));
    env.storage().persistent().extend_ttl(
        &count_key,
        INSTANCE_LIFETIME_THRESHOLD,
        INSTANCE_BUMP_AMOUNT,
    );

    AttestationDisputed {
        record_hash,
        signer,
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::clear_dispute`].
pub(crate) fn clear_dispute(
    env: Env,
    caller: Address,
    record_hash: BytesN<32>,
    signer: Address,
) -> Result<(), Error> {
    caller.require_auth();
    let is_admin = admin::admin(&env)
        .map(|admin| admin == caller)
        .unwrap_or(false);
    if !is_admin {
        admin::require_allowlisted_attester(&env, &caller)?;
    }
    let key = DataKey::Disputed(record_hash.clone(), signer.clone());
    if !env.storage().persistent().has(&key) {
        return Err(Error::DisputeClearUnauthorized);
    }
    env.storage().persistent().remove(&key);

    // A dispute cleared by the admin is treated as upheld against the
    // attesters of the disputed record: emit one-way receipts so the
    // registry can count upheld disputes per attester.
    if is_admin {
        if let Some((_, attestation)) = history::latest_active(&env, &record_hash) {
            emit_dispute_upheld_receipt(&env, &attestation.attester);
        }
    }

    DisputeCleared {
        record_hash,
        signer,
        by: caller,
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::is_disputed`].
pub(crate) fn is_disputed(env: Env, record_hash: BytesN<32>, signer: Address) -> bool {
    env.storage()
        .persistent()
        .has(&DataKey::Disputed(record_hash, signer))
}

/// Emit a one-way upheld-dispute receipt to the registry. Best-effort.
pub(crate) fn emit_dispute_upheld_receipt(env: &Env, attester: &Address) {
    let Ok(registry_id) = admin::attester_registry(env) else {
        return;
    };
    let _ =
        AttesterRegistryClient::new(env, &registry_id).try_record_dispute_upheld_receipt(attester);
}

/// The v2 dispute message (docs/specs/dispute-signature-v2.md):
/// `sha256(DISPUTE_DOMAIN || network_id || xdr(contract) || record_hash ||
/// xdr(signer) || signer_key || be64(nonce) || be64(expires_at))`, where
/// `xdr(..)` is the `ScVal::Address` XDR encoding.
#[allow(clippy::too_many_arguments)]
pub fn dispute_message_v2(
    env: &Env,
    network_id: &BytesN<32>,
    contract: &Address,
    record_hash: &BytesN<32>,
    signer: &Address,
    signer_key: &BytesN<32>,
    nonce: u64,
    expires_at: u64,
) -> BytesN<32> {
    let mut preimage = Bytes::from_slice(env, DISPUTE_DOMAIN.as_bytes());
    preimage.append(&Bytes::from(network_id.clone()));
    preimage.append(&contract.clone().to_xdr(env));
    preimage.append(&Bytes::from(record_hash.clone()));
    preimage.append(&signer.clone().to_xdr(env));
    preimage.append(&Bytes::from(signer_key.clone()));
    preimage.extend_from_array(&nonce.to_be_bytes());
    preimage.extend_from_array(&expires_at.to_be_bytes());
    env.crypto().sha256(&preimage).to_bytes()
}

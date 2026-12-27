//! Dispute signature v2 (docs/specs/dispute-signature-v2.md): shared vectors
//! and replay regression tests for threat T-152.

use crate::{dispute_message_v2, AttestationRegistry, AttestationRegistryClient, Error};
use ed25519_dalek::{Signer, SigningKey};
use soroban_sdk::{testutils::Address as _, testutils::Ledger, Address, BytesN, Env};

const VECTORS: &str = include_str!("../../../docs/specs/vectors/dispute-v2-vectors.json");

fn hex32(env: &Env, s: &str) -> BytesN<32> {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
    }
    BytesN::from_array(env, &out)
}

struct Fixture {
    env: Env,
    client: AttestationRegistryClient<'static>,
    key: SigningKey,
    signer: Address,
}

/// Register an attestation-registry wired to its own attester-registry.
fn register(env: &Env) -> Address {
    let admin = Address::generate(env);
    let registry = env.register(attester_registry::AttesterRegistry, (admin.clone(),));
    env.register(AttestationRegistry, (admin, registry))
}

fn fixture() -> Fixture {
    let env = lafiya_test_utils::new_env();
    env.ledger().with_mut(|l| l.timestamp = 1_000);
    let id = register(&env);
    let client = AttestationRegistryClient::new(&env, &id);
    let signer = Address::generate(&env);
    Fixture {
        env,
        client,
        key: SigningKey::from_bytes(&[7u8; 32]),
        signer,
    }
}

impl Fixture {
    fn signer_key(&self) -> BytesN<32> {
        BytesN::from_array(&self.env, &self.key.verifying_key().to_bytes())
    }

    /// Sign the v2 message as seen by `contract` on the current network.
    fn sign(&self, contract: &Address, record: &BytesN<32>, nonce: u64, exp: u64) -> BytesN<64> {
        let msg = dispute_message_v2(
            &self.env,
            &self.env.ledger().network_id(),
            contract,
            record,
            &self.signer,
            &self.signer_key(),
            nonce,
            exp,
        );
        BytesN::from_array(&self.env, &self.key.sign(&msg.to_array()).to_bytes())
    }
}

#[test]
fn dispute_v2_matches_shared_vectors() {
    let env = Env::default();
    let doc: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(doc["domain"], crate::DISPUTE_DOMAIN);
    for v in doc["vectors"].as_array().unwrap() {
        let s = |k: &str| v[k].as_str().unwrap();
        let got = dispute_message_v2(
            &env,
            &hex32(&env, s("network_id_hex")),
            &Address::from_str(&env, s("contract")),
            &hex32(&env, s("record_hash_hex")),
            &Address::from_str(&env, s("signer")),
            &hex32(&env, s("signer_key_hex")),
            s("nonce").parse().unwrap(),
            s("expires_at").parse().unwrap(),
        );
        assert_eq!(got, hex32(&env, s("message_hex")), "vector {}", s("name"));
    }
}

#[test]
fn sec_t152_dispute_valid_signature_accepted() {
    let f = fixture();
    let record = BytesN::from_array(&f.env, &[1u8; 32]);
    let sig = f.sign(&f.client.address, &record, 1, 2_000);
    f.client
        .dispute_attestation(&f.signer, &f.signer_key(), &record, &1, &2_000, &sig);
    assert!(f.client.is_disputed(&record, &f.signer));
}

#[test]
fn sec_t152_dispute_rejects_other_contract_instance() {
    let f = fixture();
    let other = register(&f.env);
    let record = BytesN::from_array(&f.env, &[2u8; 32]);
    let sig = f.sign(&other, &record, 1, 2_000);
    assert!(f
        .client
        .try_dispute_attestation(&f.signer, &f.signer_key(), &record, &1, &2_000, &sig)
        .is_err());
}

#[test]
fn sec_t152_dispute_rejects_other_network() {
    let f = fixture();
    let record = BytesN::from_array(&f.env, &[3u8; 32]);
    let sig = f.sign(&f.client.address, &record, 1, 2_000);
    f.env.ledger().with_mut(|l| l.network_id = [0x42; 32]);
    assert!(f
        .client
        .try_dispute_attestation(&f.signer, &f.signer_key(), &record, &1, &2_000, &sig)
        .is_err());
}

#[test]
fn sec_t152_dispute_rejects_different_signer_key() {
    let f = fixture();
    let record = BytesN::from_array(&f.env, &[4u8; 32]);
    let sig = f.sign(&f.client.address, &record, 1, 2_000);
    let wrong = BytesN::from_array(
        &f.env,
        &SigningKey::from_bytes(&[8u8; 32])
            .verifying_key()
            .to_bytes(),
    );
    assert!(f
        .client
        .try_dispute_attestation(&f.signer, &wrong, &record, &1, &2_000, &sig)
        .is_err());
}

#[test]
fn sec_t152_dispute_rejects_expired_message() {
    let f = fixture();
    let record = BytesN::from_array(&f.env, &[5u8; 32]);
    let sig = f.sign(&f.client.address, &record, 1, 999);
    assert_eq!(
        f.client
            .try_dispute_attestation(&f.signer, &f.signer_key(), &record, &1, &999, &sig),
        Err(Ok(Error::DisputeExpired))
    );
}

#[test]
fn sec_t152_dispute_rejects_reused_nonce() {
    let f = fixture();
    let first = BytesN::from_array(&f.env, &[6u8; 32]);
    let second = BytesN::from_array(&f.env, &[7u8; 32]);
    let sig = f.sign(&f.client.address, &first, 9, 2_000);
    f.client
        .dispute_attestation(&f.signer, &f.signer_key(), &first, &9, &2_000, &sig);
    let sig2 = f.sign(&f.client.address, &second, 9, 2_000);
    assert_eq!(
        f.client
            .try_dispute_attestation(&f.signer, &f.signer_key(), &second, &9, &2_000, &sig2),
        Err(Ok(Error::DisputeNonceUsed))
    );
}

// ───────────────────────── #820: slot exhaustion (T-153) ─────────────────────────

/// Raise a dispute on `record` as a fresh `signer` address using `key`.
fn try_raise(f: &mut Fixture, key: u8, record: &BytesN<32>, nonce: u64) -> (Address, bool, bool) {
    f.key = SigningKey::from_bytes(&[key; 32]);
    f.signer = Address::generate(&f.env);
    let sig = f.sign(&f.client.address, record, nonce, 2_000);
    let result =
        f.client
            .try_dispute_attestation(&f.signer, &f.signer_key(), record, &nonce, &2_000, &sig);
    let limited = result == Err(Ok(Error::DisputeLimitReached));
    (f.signer.clone(), result.is_ok(), limited)
}

#[test]
fn sec_t153_one_key_cannot_fill_the_dispute_slots() {
    let mut f = fixture();
    let record = BytesN::from_array(&f.env, &[8u8; 32]);
    assert!(try_raise(&mut f, 1, &record, 0).1);
    // Rotating the signer address and nonce does not buy another slot.
    for nonce in 1..=u64::from(crate::MAX_DISPUTES_PER_RECORD) {
        assert!(try_raise(&mut f, 1, &record, nonce).2);
    }
    // Other disputers still get through, and the key can dispute elsewhere.
    assert!(try_raise(&mut f, 2, &record, 0).1);
    let other = BytesN::from_array(&f.env, &[9u8; 32]);
    assert!(try_raise(&mut f, 1, &other, 99).1);
}

#[test]
fn sec_t153_clearing_a_dispute_frees_its_slot() {
    let mut f = fixture();
    let admin = f.env.as_contract(&f.client.address, || {
        crate::storage::get(&f.env, &crate::DataKey::Admin).unwrap()
    });
    let record = BytesN::from_array(&f.env, &[10u8; 32]);
    let max = crate::MAX_DISPUTES_PER_RECORD as u8;
    let (first, ok, _) = try_raise(&mut f, 1, &record, 0);
    assert!(ok);
    for key in 2..=max {
        assert!(try_raise(&mut f, key, &record, 0).1);
    }
    assert!(try_raise(&mut f, max + 1, &record, 0).2);

    f.client.clear_dispute(&admin, &record, &first);
    assert!(!f.client.is_disputed(&record, &first));
    // The slot and the key's per-record marker are both released.
    assert!(try_raise(&mut f, 1, &record, 1).1);
    assert!(try_raise(&mut f, max + 1, &record, 1).2);
}

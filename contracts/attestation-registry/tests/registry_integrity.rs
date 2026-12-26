//! Status-list integrity (#822), storage lifetime (#823) and consent-token
//! replay (#825). Uses a stub attester registry so it depends on this crate
//! only.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use attestation_registry::{
    AttestationRegistry, AttestationRegistryClient, Error, VerificationState,
    MAX_STATUS_LIST_SEGMENTS,
};
use ed25519_dalek::{Signer, SigningKey};
use soroban_sdk::{
    contract, contractimpl,
    testutils::{storage::Persistent as _, Address as _, Ledger as _},
    Address, BytesN, Env, IntoVal, String, Symbol, Val, Vec,
};

const CONSENT_VECTORS: &str =
    include_str!("../../../docs/specs/vectors/consent-token-v1-vectors.json");
const STATUS_LIST_VECTORS: &str =
    include_str!("../../../docs/specs/vectors/status-list-vectors.json");
const DAY: u64 = 86_400;
const NOW: u64 = 1_699_900_000;
/// TTL written with every attestation: 90 days of 5 s ledgers.
const BUMP: u32 = attestation_registry::time::INSTANCE_BUMP_AMOUNT.ledgers();

#[contract]
struct StubRegistry;

#[contractimpl]
impl StubRegistry {
    pub fn is_attester(_env: Env, _attester: Address) -> bool {
        true
    }
    pub fn is_attester_for_region(_env: Env, _attester: Address, _region: String) -> bool {
        true
    }
}

fn hex32(env: &Env, s: &str) -> BytesN<32> {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
    }
    BytesN::from_array(env, &out)
}

fn env() -> Env {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| {
        l.timestamp = NOW;
        l.sequence_number = 1_000;
    });
    env
}

fn register(env: &Env) -> AttestationRegistryClient<'static> {
    let stub = env.register(StubRegistry, ());
    let id = env.register(AttestationRegistry, (Address::generate(env), stub));
    AttestationRegistryClient::new(env, &id)
}

struct Token {
    attester: Address,
    record: BytesN<32>,
    key: SigningKey,
    nonce: BytesN<32>,
    expires_at: u64,
    attestation_expires_at: u64,
    signature: BytesN<64>,
}

fn token(env: &Env, client: &AttestationRegistryClient) -> Token {
    let mut t = Token {
        attester: Address::generate(env),
        record: BytesN::from_array(env, &[0xAB; 32]),
        key: SigningKey::from_bytes(&[7; 32]),
        nonce: BytesN::from_array(env, &[1; 32]),
        expires_at: NOW + DAY,
        attestation_expires_at: NOW + 300 * DAY,
        signature: BytesN::from_array(env, &[0; 64]),
    };
    let digest = client.consent_token_digest(
        &t.record,
        &t.attester,
        &t.nonce,
        &t.expires_at,
        &t.attestation_expires_at,
    );
    t.signature = BytesN::from_array(env, &t.key.sign(&digest.to_array()).to_bytes());
    t
}

fn submit(client: &AttestationRegistryClient, t: &Token) -> Result<(), Option<Error>> {
    let key = BytesN::from_array(&client.env, &t.key.verifying_key().to_bytes());
    match client.try_attest_with_consent_token(
        &t.attester,
        &t.record,
        &key,
        &t.nonce,
        &t.expires_at,
        &t.attestation_expires_at,
        &t.signature,
    ) {
        Ok(_) => Ok(()),
        Err(Ok(error)) => Err(Some(error)),
        Err(Err(_)) => Err(None), // host trap: signature did not verify
    }
}

#[test]
fn consent_token_digest_matches_shared_vectors() {
    let doc: serde_json::Value = serde_json::from_str(CONSENT_VECTORS).unwrap();
    for v in doc["vectors"].as_array().unwrap() {
        let s = |k: &str| v[k].as_str().unwrap();
        let env = env();
        let network = env
            .crypto()
            .sha256(&soroban_sdk::Bytes::from_slice(
                &env,
                s("network_passphrase").as_bytes(),
            ))
            .to_array();
        env.ledger().with_mut(|l| l.network_id = network);
        let stub = env.register(StubRegistry, ());
        let id = Address::from_str(&env, s("contract"));
        env.register_at(&id, AttestationRegistry, (Address::generate(&env), stub));
        let digest = AttestationRegistryClient::new(&env, &id).consent_token_digest(
            &hex32(&env, s("record_hash_hex")),
            &Address::from_str(&env, s("attester")),
            &hex32(&env, s("nonce_hex")),
            &s("expires_at").parse().unwrap(),
            &s("attestation_expires_at").parse().unwrap(),
        );
        assert_eq!(digest, hex32(&env, s("digest_hex")), "{}", s("name"));
    }
}

#[test]
fn consent_token_is_single_use() {
    let env = env();
    let client = register(&env);
    let t = token(&env, &client);
    assert_eq!(submit(&client, &t), Ok(()));
    assert_eq!(submit(&client, &t), Err(Some(Error::ConsentTokenReplayed)));
}

#[test]
fn consent_token_is_bound_to_contract_network_and_attester() {
    let env = env();
    let client = register(&env);
    let mut t = token(&env, &client);

    assert_eq!(submit(&register(&env), &t), Err(None), "other contract");

    let network = env.ledger().network_id().to_array();
    env.ledger().with_mut(|l| l.network_id = [9; 32]);
    assert_eq!(submit(&client, &t), Err(None), "other network");
    env.ledger().with_mut(|l| l.network_id = network);

    let attester = core::mem::replace(&mut t.attester, Address::generate(&env));
    assert_eq!(submit(&client, &t), Err(None), "other attester");

    t.attester = attester;
    assert_eq!(submit(&client, &t), Ok(()), "original context");
}

#[test]
fn consent_token_expiry_is_capped_by_max_attestation_age() {
    let env = env();
    let client = register(&env);
    client.set_max_attestation_age(&(30 * DAY));
    let t = token(&env, &client);
    assert_eq!(submit(&client, &t), Ok(()));
    let status = client.get_attestation_status(&t.record).unwrap();
    assert_eq!(status.expires_at, Some(NOW + 30 * DAY));
}

#[test]
fn status_list_root_must_match_segments() {
    let doc: serde_json::Value = serde_json::from_str(STATUS_LIST_VECTORS).unwrap();
    for v in doc["vectors"].as_array().unwrap() {
        let env = env();
        let client = register(&env);
        for (i, c) in v["commitments_hex"].as_array().unwrap().iter().enumerate() {
            client.publish_status_list_segment(&(i as u32), &1, &hex32(&env, c.as_str().unwrap()));
        }
        let root = hex32(&env, v["root_hex"].as_str().unwrap());
        assert_eq!(
            client.try_set_status_list_root(&1, &BytesN::from_array(&env, &[0; 32])),
            Err(Ok(Error::StatusListRootMismatch))
        );
        client.set_status_list_root(&1, &root);
        assert_eq!(client.get_status_list_root().unwrap().root, root);

        // Once a segment changes, the old root is no longer accepted.
        client.publish_status_list_segment(&0, &2, &BytesN::from_array(&env, &[5; 32]));
        assert_eq!(
            client.try_set_status_list_root(&2, &root),
            Err(Ok(Error::StatusListRootMismatch))
        );
    }
}

#[test]
fn status_list_rejects_gaps_overflow_and_rollback() {
    let env = env();
    let client = register(&env);
    let c = BytesN::from_array(&env, &[5; 32]);
    let invalid = Err(Ok(Error::InvalidStatusListSegment));
    assert_eq!(client.try_publish_status_list_segment(&1, &1, &c), invalid);
    for i in 0..MAX_STATUS_LIST_SEGMENTS {
        client.publish_status_list_segment(&i, &1, &c);
    }
    assert_eq!(
        client.try_publish_status_list_segment(&MAX_STATUS_LIST_SEGMENTS, &1, &c),
        invalid
    );
    let env = self::env();
    let client = register(&env);
    let c = BytesN::from_array(&env, &[5; 32]);
    client.publish_status_list_segment(&0, &1, &c);
    client.set_status_list_root(&3, &c);
    assert_eq!(
        client.try_set_status_list_root(&3, &c),
        Err(Ok(Error::InvalidStatusListSegment))
    );
}

fn attestation_ttl(env: &Env, client: &AttestationRegistryClient, record: &BytesN<32>) -> u32 {
    // `DataKey` is private; this is its on-ledger encoding.
    let key: Vec<Val> = Vec::from_array(
        env,
        [
            Symbol::new(env, "Attestation").into_val(env),
            record.into_val(env),
            1u64.into_val(env),
        ],
    );
    env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key))
}

#[test]
fn reads_do_not_extend_ttl_and_idle_attestations_archive() {
    let env = env();
    let client = register(&env);
    let t = token(&env, &client);
    assert_eq!(submit(&client, &t), Ok(()));
    assert_eq!(attestation_ttl(&env, &client, &t.record), BUMP);

    // Half-way through, verifier reads leave the TTL exactly where it was.
    let half = BUMP / 2;
    let idle = |ledgers: u32| {
        env.ledger().with_mut(|l| {
            l.sequence_number += ledgers;
            l.timestamp += u64::from(ledgers) * 5;
        })
    };
    idle(half);
    client.touch(); // the instance has its own TTL
    assert!(client.is_verified(&t.record));
    assert_eq!(
        client.get_verification_state(&t.record),
        VerificationState::Verified
    );
    client.get_attestation(&t.record).unwrap();
    assert_eq!(attestation_ttl(&env, &client, &t.record), BUMP - half);

    // Past the TTL the entries are archived while the attestation is still
    // within its validity. The test host restores archived entries in the
    // footprint, as a restoring transaction does on the network, and the
    // attestation comes back unchanged.
    idle(half + 1);
    client.touch();
    assert!(env.ledger().timestamp() < t.attestation_expires_at);
    assert_eq!(
        client.get_verification_state(&t.record),
        VerificationState::Verified
    );
    let restores = env.cost_estimate().resources().disk_read_entries;
    assert!(
        restores > 0,
        "read of an archived attestation must restore it"
    );
    assert_eq!(client.get_attestation(&t.record).unwrap().timestamp, NOW);
}

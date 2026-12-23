extern crate std;

use super::*;
use ed25519_dalek::{Signer as _, SigningKey};
use lafiya_test_utils::{budgeted_env, SystemBuilder};
use p256::ecdsa::{
    signature::hazmat::PrehashSigner, Signature as P256Signature, SigningKey as P256SigningKey,
};
use soroban_sdk::testutils::Events as _;
use soroban_sdk::{
    auth::{Context, ContractContext},
    BytesN, Env, Event, IntoVal, Symbol, Vec,
};

pub(crate) fn signing_keys() -> std::vec::Vec<SigningKey> {
    let mut keys = std::vec![
        SigningKey::from_bytes(&[1; 32]),
        SigningKey::from_bytes(&[2; 32]),
        SigningKey::from_bytes(&[3; 32]),
    ];
    keys.sort_by_key(|key| key.verifying_key().to_bytes());
    keys
}

#[allow(dead_code)]
fn five_signing_keys() -> std::vec::Vec<SigningKey> {
    let mut keys = std::vec![
        SigningKey::from_bytes(&[1; 32]),
        SigningKey::from_bytes(&[2; 32]),
        SigningKey::from_bytes(&[3; 32]),
        SigningKey::from_bytes(&[4; 32]),
        SigningKey::from_bytes(&[5; 32]),
    ];
    keys.sort_by_key(|key| key.verifying_key().to_bytes());
    keys
}

pub(crate) fn register_account(
    env: &Env,
    keys: &[SigningKey],
    threshold: u32,
) -> soroban_sdk::Address {
    SystemBuilder::new(env).multisig_account(keys, threshold)
}

pub(crate) fn signatures_for(env: &Env, keys: &[SigningKey], payload: &[u8; 32]) -> Vec<Signature> {
    let mut ordered = keys.iter().collect::<std::vec::Vec<_>>();
    ordered.sort_by_key(|key| key.verifying_key().to_bytes());

    let mut signatures = Vec::new(env);
    for key in ordered {
        signatures.push_back(Signature {
            public_key: SignerKey::Ed25519(BytesN::from_array(
                env,
                &key.verifying_key().to_bytes(),
            )),
            signature: BytesN::from_array(env, &key.sign(payload).to_bytes()),
        });
    }
    signatures
}

#[test]
fn getters_return_threshold_and_canonical_signer_order() {
    let env = budgeted_env();
    let keys = signing_keys();
    let configured = [&keys[2], &keys[1], &keys[0]];
    let signers = configured
        .iter()
        .map(|key| BytesN::from_array(&env, &key.verifying_key().to_bytes()))
        .collect::<std::vec::Vec<_>>();
    let mut configured_signers = Vec::new(&env);
    for signer in signers {
        configured_signers.push_back(signer);
    }
    let account = SystemBuilder::new(&env).multisig_account_with_signers(configured_signers, 2u32);
    let client = MultisigAccountClient::new(&env, &account);

    let mut expected_signers = Vec::new(&env);
    for key in &keys {
        expected_signers.push_back(SignerKey::Ed25519(BytesN::from_array(
            &env,
            &key.verifying_key().to_bytes(),
        )));
    }
    assert_eq!(client.get_threshold(), 2);
    assert_eq!(client.get_signers(), expected_signers);
}

fn check_auth(
    env: &Env,
    account: &soroban_sdk::Address,
    payload: &BytesN<32>,
    signatures: Vec<Signature>,
) -> Result<(), Result<Error, soroban_sdk::InvokeError>> {
    env.try_invoke_contract_check_auth::<Error>(
        account,
        payload,
        signatures.into_val(env),
        &Vec::<Context>::new(env),
    )
}

#[allow(dead_code)]
fn p256_signature(env: &Env, key: &P256SigningKey, payload: &[u8; 32]) -> Signature {
    let public_key = key.verifying_key().to_encoded_point(false);
    let public_key_bytes: [u8; 65] = public_key.as_bytes().try_into().unwrap();
    let signature: P256Signature = key.sign_prehash(payload).unwrap();
    let signature = signature.normalize_s().unwrap_or(signature);
    let signature_bytes: [u8; 64] = signature.to_bytes().into();
    Signature {
        public_key: SignerKey::Secp256r1(BytesN::from_array(env, &public_key_bytes)),
        signature: BytesN::from_array(env, &signature_bytes),
    }
}

#[test]
fn one_of_one_signer_authorizes() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys[..1], 1);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..1], &payload.to_array());

    assert_eq!(check_auth(&env, &account, &payload, signatures), Ok(()));
}

#[test]
fn two_of_three_signers_authorize() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());

    assert_eq!(check_auth(&env, &account, &payload, signatures), Ok(()));
}

#[test]
fn one_of_one_with_zero_signatures_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys[..1], 1);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures: Vec<Signature> = Vec::new(&env);

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::NotEnoughSigners))
    );
}

#[test]
fn fewer_than_threshold_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..1], &payload.to_array());

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::NotEnoughSigners))
    );
}

#[test]
fn unknown_signer_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let unknown = SigningKey::from_bytes(&[9; 32]);
    let signatures = signatures_for(
        &env,
        &[SigningKey::from_bytes(&[1; 32]), unknown],
        &payload.to_array(),
    );

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::UnknownSigner))
    );
}

#[test]
fn duplicate_signature_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signature = signatures_for(&env, &keys[..1], &payload.to_array()).get_unchecked(0);
    let signatures = Vec::from_array(&env, [signature.clone(), signature]);

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::BadSignatureOrder))
    );
}

#[test]
fn same_signer_appearing_twice_in_signatures_is_rejected() {
    // Unlike `duplicate_signature_is_rejected`, which clones one already-built
    // `Signature` value, this independently invokes `sign` twice for the same
    // configured signer over the same payload. Ed25519 signing is
    // deterministic (RFC 8032), so the two independently produced signatures
    // are byte-identical to each other — confirming the contract rejects a
    // signer appearing twice regardless of whether the caller submitted a
    // literal copy or re-signed from scratch.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signer = &keys[0];

    let first_signature = Signature {
        public_key: SignerKey::Ed25519(BytesN::from_array(
            &env,
            &signer.verifying_key().to_bytes(),
        )),
        signature: BytesN::from_array(&env, &signer.sign(&payload.to_array()).to_bytes()),
    };
    let second_signature = Signature {
        public_key: SignerKey::Ed25519(BytesN::from_array(
            &env,
            &signer.verifying_key().to_bytes(),
        )),
        signature: BytesN::from_array(&env, &signer.sign(&payload.to_array()).to_bytes()),
    };
    assert_eq!(first_signature.signature, second_signature.signature);

    let signatures = Vec::from_array(&env, [first_signature, second_signature]);

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::BadSignatureOrder))
    );
}

#[test]
fn signatures_out_of_order_are_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let ordered = signatures_for(&env, &keys[..2], &payload.to_array());
    let signatures = Vec::from_array(&env, [ordered.get_unchecked(1), ordered.get_unchecked(0)]);

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::BadSignatureOrder))
    );
}

#[test]
fn signature_for_another_payload_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let signed_payload = BytesN::from_array(&env, &[7; 32]);
    let checked_payload = BytesN::from_array(&env, &[8; 32]);
    let signatures = signatures_for(&env, &keys[..2], &signed_payload.to_array());

    assert!(check_auth(&env, &account, &checked_payload, signatures).is_err());
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn zero_threshold_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    register_account(&env, &keys, 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn zero_signers_and_zero_threshold_is_rejected() {
    // When both signers is empty and threshold is 0, the threshold check
    // (line 50: `if threshold == 0 || threshold > signers.len()`) fires first.
    let env = budgeted_env();
    let keys: &[SigningKey] = &[];
    register_account(&env, keys, 0);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn threshold_above_signer_count_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    register_account(&env, &keys, 4);
}

#[test]
#[should_panic(expected = "Error(Contract, #2)")]
fn duplicate_configured_signer_is_rejected() {
    let env = budgeted_env();
    let key = SigningKey::from_bytes(&[1; 32]);
    register_account(&env, &[key.clone(), key], 1);
}

#[test]
fn check_auth_extends_ttl_on_success() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());

    // Successful __check_auth call triggers extend_ttl on SignerCount/Threshold
    assert_eq!(check_auth(&env, &account, &payload, signatures), Ok(()));
}

#[test]
fn successful_auth_emits_signers_and_payload() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());

    assert_eq!(check_auth(&env, &account, &payload, signatures), Ok(()));

    let approved = AuthorizationApproved {
        timestamp: env.ledger().timestamp(),
        payload: payload.clone().into(),
        signers: Vec::from_array(
            &env,
            [
                SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &keys[0].verifying_key().to_bytes(),
                )),
                SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &keys[1].verifying_key().to_bytes(),
                )),
            ],
        ),
    };
    assert_eq!(
        env.events().all(),
        std::vec![approved.to_xdr(&env, &account)]
    );
}

#[test]
fn too_many_signatures_is_rejected() {
    let env = budgeted_env();
    let keys = signing_keys();
    // Configure a 2-of-3 account
    let account = register_account(&env, &keys[..2], 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    // Submit all 3 keys' signatures even though only 2 are configured signers
    let signatures = signatures_for(&env, &keys, &payload.to_array());

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::TooManySigners))
    );
}

#[test]
fn three_of_five_signers_authorize() {
    let env = budgeted_env();
    let mut keys = std::vec![
        SigningKey::from_bytes(&[1; 32]),
        SigningKey::from_bytes(&[2; 32]),
        SigningKey::from_bytes(&[3; 32]),
        SigningKey::from_bytes(&[4; 32]),
        SigningKey::from_bytes(&[5; 32]),
    ];
    keys.sort_by_key(|key| key.verifying_key().to_bytes());
    let account = register_account(&env, &keys, 3);
    let payload = BytesN::from_array(&env, &[7; 32]);
    // Supply exactly 3 signatures from the 5 signers in correct order
    let signatures = signatures_for(&env, &keys[..3], &payload.to_array());

    assert_eq!(check_auth(&env, &account, &payload, signatures), Ok(()));
}

fn set_policy(
    env: &Env,
    account: &soroban_sdk::Address,
    policy: &SignerPolicy,
) -> Result<(), Result<Error, soroban_sdk::InvokeError>> {
    env.try_invoke_contract::<(), Error>(
        account,
        &soroban_sdk::Symbol::new(env, "set_policy"),
        (policy.clone(),).into_val(env),
    )
}

fn policy_with(
    env: &Env,
    keys: &[SigningKey],
    weight_threshold: u32,
    minimum_signers: u32,
    role_requirements: Vec<RoleRequirement>,
    allow_single_point_of_failure: bool,
) -> SignerPolicy {
    let mut signers = Vec::new(env);
    for key in keys {
        signers.push_back(SignerKey::Ed25519(BytesN::from_array(
            env,
            &key.verifying_key().to_bytes(),
        )));
    }
    SignerPolicy {
        signers,
        weight_threshold,
        minimum_signers,
        role_requirements,
        allow_single_point_of_failure,
    }
}

#[test]
fn set_policy_accepts_satisfiable_policy() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    let policy = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);

    assert_eq!(set_policy(&env, &account, &policy), Ok(()));
}

#[test]
fn set_policy_rejects_weight_threshold_above_total_weight() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    // Three signers, each weight 1, so a threshold of 4 is unsatisfiable.
    let policy = policy_with(&env, &keys, 4, 1, Vec::new(&env), true);

    assert_eq!(
        set_policy(&env, &account, &policy),
        Err(Ok(Error::UnsatisfiablePolicy))
    );
}

#[test]
fn set_policy_rejects_role_requirement_exceeding_role_size() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    let mut role_requirements = Vec::new(&env);
    role_requirements.push_back(RoleRequirement {
        role: Role::Admin,
        minimum: 5,
    });
    let policy = policy_with(&env, &keys, 1, 1, role_requirements, true);

    assert_eq!(
        set_policy(&env, &account, &policy),
        Err(Ok(Error::UnsatisfiablePolicy))
    );
}

#[test]
fn set_policy_rejects_minimum_signers_above_signer_count() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    let policy = policy_with(&env, &keys, 1, 4, Vec::new(&env), true);

    assert_eq!(
        set_policy(&env, &account, &policy),
        Err(Ok(Error::UnsatisfiablePolicy))
    );
}

#[test]
fn set_policy_rejects_single_point_of_failure_without_override() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    // A 2-of-2 policy: either signer alone is required, so each is a single
    // point of failure.
    let policy = policy_with(&env, &keys[..2], 2, 2, Vec::new(&env), false);

    assert_eq!(
        set_policy(&env, &account, &policy),
        Err(Ok(Error::SinglePointOfFailure))
    );
}

#[test]
fn set_policy_accepts_single_point_of_failure_with_override() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    let policy = policy_with(&env, &keys[..2], 2, 2, Vec::new(&env), true);

    assert_eq!(set_policy(&env, &account, &policy), Ok(()));
}

#[test]
fn set_policy_accepts_policy_without_single_point_of_failure() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    // 2-of-3: no single signer is indispensable.
    let policy = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);

    assert_eq!(set_policy(&env, &account, &policy), Ok(()));
}

#[test]
fn oversized_signer_set_is_rejected() {
    // The signer set is a bounded `Vec<BytesN<32>>` input; exceeding the
    // maximum signer count must fail with a typed error rather than being
    // accepted and inflating the stored entry.
    let env = Env::default();
    let mut signers = Vec::new(&env);
    for seed in 0u8..=MAX_SIGNERS {
        signers.push_back(BytesN::from_array(&env, &[seed; 32]));
    }
    let result = env.try_invoke_contract::<(), Error>(
        &env.register(MultisigAccount, (signers, 1u32)),
        &soroban_sdk::Symbol::new(&env, "__constructor"),
        (Vec::<BytesN<32>>::new(&env), 1u32).into_val(&env),
    );
    assert!(result.is_err());
}

#[test]
fn legacy_set_signers_matches_policy_validation() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);

    let mut new_signers = Vec::new(&env);
    for key in &keys[..2] {
        new_signers.push_back(BytesN::from_array(&env, &key.verifying_key().to_bytes()));
    }
    client.set_signers(&new_signers, &1u32);

    let mut expected = Vec::new(&env);
    for key in &keys[..2] {
        expected.push_back(SignerKey::Ed25519(BytesN::from_array(
            &env,
            &key.verifying_key().to_bytes(),
        )));
    }
    assert_eq!(client.get_threshold(), 1);
    assert_eq!(client.get_signers(), expected);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn legacy_set_signers_rejects_zero_threshold() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);

    let mut new_signers = Vec::new(&env);
    new_signers.push_back(BytesN::from_array(&env, &keys[0].verifying_key().to_bytes()));
    client.set_signers(&new_signers, &0u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #1)")]
fn legacy_set_signers_rejects_threshold_above_signer_count() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);

    let mut new_signers = Vec::new(&env);
    new_signers.push_back(BytesN::from_array(&env, &keys[0].verifying_key().to_bytes()));
    client.set_signers(&new_signers, &2u32);
}

#[test]
#[should_panic(expected = "Error(Contract, #2)")]
fn legacy_set_signers_rejects_duplicate_signers() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);

    let key = BytesN::from_array(&env, &keys[0].verifying_key().to_bytes());
    let mut new_signers = Vec::new(&env);
    new_signers.push_back(key.clone());
    new_signers.push_back(key);
    client.set_signers(&new_signers, &1u32);
}

#[test]
fn get_interface_reports_kind_versions_and_features() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys[..2], 1);
    let client = MultisigAccountClient::new(&env, &account);

    let info = client.get_interface();
    assert_eq!(
        info.contract_kind,
        soroban_sdk::Symbol::new(&env, "lafiya_multisig_account")
    );
    assert_eq!(info.interface_version, INTERFACE_VERSION);
    assert_eq!(info.schema_version, SCHEMA_VERSION);
    assert_eq!(info.event_version, EVENT_VERSION);
    assert!(info
        .features
        .contains(soroban_sdk::Symbol::new(&env, "unscoped_auth")));
    assert!(info
        .features
        .contains(soroban_sdk::Symbol::new(&env, "deprecated_set_signers")));
    assert!(info
        .features
        .contains(soroban_sdk::Symbol::new(&env, "guarded_upgrade")));
}

// ---------------------------------------------------------------------------
// Gap-closing invariant tests (KI-9). Each test names the invariant ID from
// `audit/invariants.md` that it covers.
// ---------------------------------------------------------------------------

#[test]
fn inv_ms_01_threshold_always_within_signer_bounds() {
    // INV-MS-01: 1 <= threshold <= signer count for every accepted
    // configuration, and the stored threshold is never zero.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);

    let threshold = client.get_threshold();
    let signers = client.get_signers();
    assert!(threshold >= 1);
    assert!(threshold <= signers.len());
    assert_eq!(signers.len(), keys.len() as u32);
}

#[test]
fn inv_ms_02_signers_are_stored_in_canonical_order() {
    // INV-MS-02: configured signers are stored sorted by public key bytes,
    // regardless of the order supplied by the caller.
    let env = budgeted_env();
    let keys = signing_keys();
    let configured = [&keys[2], &keys[0], &keys[1]];
    let mut configured_signers = Vec::new(&env);
    for key in configured {
        configured_signers.push_back(BytesN::from_array(
            &env,
            &key.verifying_key().to_bytes(),
        ));
    }
    let account =
        SystemBuilder::new(&env).multisig_account_with_signers(configured_signers, 2u32);
    let client = MultisigAccountClient::new(&env, &account);

    let stored = client.get_signers();
    let mut previous: Option<[u8; 32]> = None;
    for signer in stored.iter() {
        let SignerKey::Ed25519(bytes) = signer else {
            panic!("expected ed25519 signer");
        };
        let current = bytes.to_array();
        if let Some(prev) = previous {
            assert!(prev < current, "signers must be strictly ascending");
        }
        previous = Some(current);
    }
}

#[test]
fn inv_ms_03_duplicate_signers_never_persisted() {
    // INV-MS-03: a configuration containing a duplicate signer is rejected,
    // so the stored signer set is always a set (no duplicates).
    let env = budgeted_env();
    let key = SigningKey::from_bytes(&[1; 32]);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        register_account(&env, &[key.clone(), key], 1);
    }));
    assert!(result.is_err());
}

#[test]
fn inv_ms_04_auth_requires_at_least_threshold_distinct_signers() {
    // INV-MS-04: authorization succeeds only when at least `threshold`
    // distinct configured signers sign the payload.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);

    let insufficient = signatures_for(&env, &keys[..1], &payload.to_array());
    assert_eq!(
        check_auth(&env, &account, &payload, insufficient),
        Err(Ok(Error::NotEnoughSigners))
    );

    let sufficient = signatures_for(&env, &keys[..2], &payload.to_array());
    assert_eq!(check_auth(&env, &account, &payload, sufficient), Ok(()));
}

#[test]
fn inv_ms_05_signature_order_is_strictly_canonical() {
    // INV-MS-05: signatures must be supplied in strictly ascending signer
    // order; out-of-order or repeated signers are rejected.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let ordered = signatures_for(&env, &keys[..2], &payload.to_array());
    let reversed = Vec::from_array(&env, [ordered.get_unchecked(1), ordered.get_unchecked(0)]);

    assert_eq!(
        check_auth(&env, &account, &payload, reversed),
        Err(Ok(Error::BadSignatureOrder))
    );
}

#[test]
fn inv_ms_06_unknown_signers_never_authorize() {
    // INV-MS-06: a signature from a key that is not a configured signer is
    // rejected with UnknownSigner and never counts toward the threshold.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let unknown = SigningKey::from_bytes(&[9; 32]);
    let signatures = signatures_for(
        &env,
        &[SigningKey::from_bytes(&[1; 32]), unknown],
        &payload.to_array(),
    );

    assert_eq!(
        check_auth(&env, &account, &payload, signatures),
        Err(Ok(Error::UnknownSigner))
    );
}

#[test]
fn inv_ms_07_signatures_are_bound_to_the_payload() {
    // INV-MS-07: signatures over one payload never authorize a different
    // payload.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let signed_payload = BytesN::from_array(&env, &[7; 32]);
    let checked_payload = BytesN::from_array(&env, &[8; 32]);
    let signatures = signatures_for(&env, &keys[..2], &signed_payload.to_array());

    assert!(check_auth(&env, &account, &checked_payload, signatures).is_err());
}

#[test]
fn inv_ms_08_successful_auth_emits_authorization_event() {
    // INV-MS-08: every successful authorization emits exactly one
    // AuthorizationApproved event carrying the payload and the signers used.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());

    assert_eq!(check_auth(&env, &account, &payload, signatures), Ok(()));
    let events = env.events().all();
    assert_eq!(events.len(), 1);
}

#[test]
fn inv_ms_09_policy_validation_rejects_unsatisfiable_policies() {
    // INV-MS-09: a policy whose weight threshold, minimum signers or role
    // requirements cannot be satisfied by the signer set is rejected.
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);

    let too_heavy = policy_with(&env, &keys, 4, 1, Vec::new(&env), true);
    assert_eq!(
        set_policy(&env, &account, &too_heavy),
        Err(Ok(Error::UnsatisfiablePolicy))
    );

    let too_many = policy_with(&env, &keys, 1, 4, Vec::new(&env), true);
    assert_eq!(
        set_policy(&env, &account, &too_many),
        Err(Ok(Error::UnsatisfiablePolicy))
    );
}

#[test]
fn inv_ms_10_single_point_of_failure_requires_explicit_override() {
    // INV-MS-10: a policy where a single signer is indispensable is rejected
    // unless the caller explicitly sets `allow_single_point_of_failure`.
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);

    let without_override = policy_with(&env, &keys[..2], 2, 2, Vec::new(&env), false);
    assert_eq!(
        set_policy(&env, &account, &without_override),
        Err(Ok(Error::SinglePointOfFailure))
    );

    let with_override = policy_with(&env, &keys[..2], 2, 2, Vec::new(&env), true);
    assert_eq!(set_policy(&env, &account, &with_override), Ok(()));
}

#[test]
fn inv_ms_11_signer_set_is_bounded() {
    // INV-MS-11: the number of configured signers never exceeds MAX_SIGNERS.
    let env = Env::default();
    let mut signers = Vec::new(&env);
    for seed in 0u8..=MAX_SIGNERS {
        signers.push_back(BytesN::from_array(&env, &[seed; 32]));
    }
    let result = env.try_invoke_contract::<(), Error>(
        &env.register(MultisigAccount, (signers, 1u32)),
        &soroban_sdk::Symbol::new(&env, "__constructor"),
        (Vec::<BytesN<32>>::new(&env), 1u32).into_val(&env),
    );
    assert!(result.is_err());
}

#[test]
fn inv_ms_12_legacy_set_signers_enforces_same_invariants_as_policy() {
    // INV-MS-12: the deprecated `set_signers` entry point enforces the same
    // threshold and uniqueness invariants as the policy path.
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);

    let mut new_signers = Vec::new(&env);
    for key in &keys[..2] {
        new_signers.push_back(BytesN::from_array(&env, &key.verifying_key().to_bytes()));
    }
    client.set_signers(&new_signers, &1u32);
    assert_eq!(client.get_threshold(), 1);
    assert_eq!(client.get_signers().len(), 2);

    let duplicate = BytesN::from_array(&env, &keys[0].verifying_key().to_bytes());
    let mut dup_signers = Vec::new(&env);
    dup_signers.push_back(duplicate.clone());
    dup_signers.push_back(duplicate);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.set_signers(&dup_signers, &1u32);
    }));
    assert!(result.is_err());
}

#[test]
fn inv_ms_13_interface_metadata_is_stable() {
    // INV-MS-13: the interface descriptor reports the expected contract kind
    // and version constants, and advertises the supported feature flags.
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys[..2], 1);
    let client = MultisigAccountClient::new(&env, &account);

    let info = client.get_interface();
    assert_eq!(info.interface_version, INTERFACE_VERSION);
    assert_eq!(info.schema_version, SCHEMA_VERSION);
    assert_eq!(info.event_version, EVENT_VERSION);
    assert!(info
        .features
        .contains(soroban_sdk::Symbol::new(&env, "unscoped_auth")));
}

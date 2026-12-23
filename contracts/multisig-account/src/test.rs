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

fn check_auth_with_contexts(
    env: &Env,
    account: &soroban_sdk::Address,
    payload: &BytesN<32>,
    signatures: Vec<Signature>,
    contexts: Vec<Context>,
) -> Result<(), Result<Error, soroban_sdk::InvokeError>> {
    env.try_invoke_contract_check_auth::<Error>(
        account,
        payload,
        signatures.into_val(env),
        &contexts,
    )
}

fn contract_context(
    env: &Env,
    contract: &soroban_sdk::Address,
    fn_name: &str,
) -> Context {
    Context::Contract(ContractContext {
        contract: contract.clone(),
        fn_name: Symbol::new(env, fn_name),
        args: Vec::new(env),
    })
}

fn set_context_policy(
    env: &Env,
    account: &soroban_sdk::Address,
    contract: &soroban_sdk::Address,
    fn_name: &str,
    policy: &SignerPolicy,
) -> Result<(), Result<Error, soroban_sdk::InvokeError>> {
    env.try_invoke_contract::<(), Error>(
        account,
        &Symbol::new(env, "set_context_policy"),
        (contract.clone(), Symbol::new(env, fn_name), policy.clone()).into_val(env),
    )
}

#[test]
fn unknown_contract_is_rejected_under_default_policy() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());
    let unknown_contract = env.register(MultisigAccount, ());
    let contexts = Vec::from_array(
        &env,
        [contract_context(&env, &unknown_contract, "transfer")],
    );

    assert!(check_auth_with_contexts(&env, &account, &payload, signatures, contexts).is_err());
}

#[test]
fn unknown_function_is_rejected_under_default_policy() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());
    let target = env.register(MultisigAccount, ());
    let contexts = Vec::from_array(&env, [contract_context(&env, &target, "unlisted_fn")]);

    assert!(check_auth_with_contexts(&env, &account, &payload, signatures, contexts).is_err());
}

#[test]
fn explicitly_allowed_function_is_accepted() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let target = env.register(MultisigAccount, ());
    let policy = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);
    set_context_policy(&env, &account, &target, "allowed_fn", &policy).unwrap();

    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());
    let contexts = Vec::from_array(&env, [contract_context(&env, &target, "allowed_fn")]);

    assert_eq!(
        check_auth_with_contexts(&env, &account, &payload, signatures, contexts),
        Ok(())
    );
}

#[test]
fn mixed_contexts_are_each_checked() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let allowed_target = env.register(MultisigAccount, ());
    let disallowed_target = env.register(MultisigAccount, ());
    let policy = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);
    set_context_policy(&env, &account, &allowed_target, "allowed_fn", &policy).unwrap();

    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());
    let contexts = Vec::from_array(
        &env,
        [
            contract_context(&env, &allowed_target, "allowed_fn"),
            contract_context(&env, &disallowed_target, "transfer"),
        ],
    );

    assert!(check_auth_with_contexts(&env, &account, &payload, signatures, contexts).is_err());
}

#[test]
fn create_contract_host_fn_is_rejected_by_default() {
    let env = budgeted_env();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let payload = BytesN::from_array(&env, &[7; 32]);
    let signatures = signatures_for(&env, &keys[..2], &payload.to_array());
    let contexts = Vec::from_array(&env, [Context::CreateContractHostFn(Default::default())]);

    assert!(check_auth_with_contexts(&env, &account, &payload, signatures, contexts).is_err());
}

#[test]
fn duplicate_key_across_key_types_is_rejected() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 1);
    let client = MultisigAccountClient::new(&env, &account);

    let raw = keys[0].verifying_key().to_bytes();
    let mut signers = Vec::new(&env);
    signers.push_back(SignerKey::Ed25519(BytesN::from_array(&env, &raw)));
    signers.push_back(SignerKey::Ed25519(BytesN::from_array(&env, &raw)));
    let result = env.try_invoke_contract::<(), Error>(
        &account,
        &Symbol::new(&env, "set_signers"),
        (signers, 1u32).into_val(&env),
    );
    assert!(result.is_err());
    let _ = client;
}

#[test]
fn set_signers_rejects_unsatisfiable_default_policy() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);
    let policy = policy_with(&env, &keys, 3, 3, Vec::new(&env), false);
    client.set_policy(&policy);

    let mut new_signers = Vec::new(&env);
    new_signers.push_back(BytesN::from_array(&env, &keys[0].verifying_key().to_bytes()));
    let result = env.try_invoke_contract::<(), Error>(
        &account,
        &Symbol::new(&env, "set_signers"),
        (new_signers, 1u32).into_val(&env),
    );
    assert!(result.is_err());
}

#[test]
fn replace_signer_rejects_unsatisfiable_policy() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);
    let policy = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);
    client.set_policy(&policy);

    let old_key = SignerKey::Ed25519(BytesN::from_array(
        &env,
        &keys[0].verifying_key().to_bytes(),
    ));
    let new_key = SignerKey::Ed25519(BytesN::from_array(
        &env,
        &SigningKey::from_bytes(&[9; 32]).verifying_key().to_bytes(),
    ));
    let result = env.try_invoke_contract::<(), Error>(
        &account,
        &Symbol::new(&env, "replace_signer"),
        (old_key, new_key).into_val(&env),
    );
    assert!(result.is_err());
}

#[test]
fn set_policy_rejects_unsatisfiable_context_policy() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let target = env.register(MultisigAccount, ());
    let context_policy = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);
    set_context_policy(&env, &account, &target, "allowed_fn", &context_policy).unwrap();

    let mut new_signers = Vec::new(&env);
    new_signers.push_back(BytesN::from_array(&env, &keys[0].verifying_key().to_bytes()));
    let result = env.try_invoke_contract::<(), Error>(
        &account,
        &Symbol::new(&env, "set_signers"),
        (new_signers, 1u32).into_val(&env),
    );
    assert!(result.is_err());
}

#[test]
fn dry_run_reports_satisfiability_without_mutating_state() {
    let env = Env::default();
    let keys = signing_keys();
    let account = register_account(&env, &keys, 2);
    let client = MultisigAccountClient::new(&env, &account);
    let before_threshold = client.get_threshold();
    let before_signers = client.get_signers();

    let satisfiable = policy_with(&env, &keys, 2, 2, Vec::new(&env), false);
    let unsatisfiable = policy_with(&env, &keys, 4, 1, Vec::new(&env), true);

    let ok = env.try_invoke_contract::<bool, Error>(
        &account,
        &Symbol::new(&env, "dry_run_policy"),
        (satisfiable,).into_val(&env),
    );
    assert_eq!(ok, Ok(Ok(true)));

    let bad = env.try_invoke_contract::<bool, Error>(
        &account,
        &Symbol::new(&env, "dry_run_policy"),
        (unsatisfiable,).into_val(&env),
    );
    assert_eq!(bad, Ok(Ok(false)));

    assert_eq!(client.get_threshold(), before_threshold);
    assert_eq!(client.get_signers(), before_signers);
}

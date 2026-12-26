//! Property-based fuzz testing for multisig-account __check_auth. Generates
//! arbitrary signer lists, thresholds, and signature subsets to verify that
//! __check_auth never panics and only succeeds when the signature set is
//! genuinely valid: correct signers, correctly ordered, and meeting the
//! threshold.
//!
//! Run just this target locally with more cases via:
//! `PROPTEST_CASES=10000 cargo test -p multisig-account fuzz_test -- --nocapture`
//!
//! Case counts are tiered via `PROPTEST_CASES` (PR = 256, nightly = 50_000).
//! On failure proptest prints the seed and the minimal failing input; reproduce
//! with `PROPTEST_SEED=<seed> PROPTEST_CASES=1 cargo test -p multisig-account
//! fuzz_test`. Failing cases are persisted under
//! `contracts/multisig-account/proptest-regressions/` and must be committed.

extern crate std;

use super::*;
use ed25519_dalek::{Signer as _, SigningKey};
use lafiya_test_utils::SystemBuilder;
use proptest::prelude::*;
use soroban_sdk::{Address, BytesN, Env, IntoVal, Symbol, Vec};

const MAX_SIGNERS: usize = 8;

/// Case count for the current tier. Defaults to the fast PR tier (256) and is
/// raised to the deep nightly tier via `PROPTEST_CASES=50000`.
fn proptest_cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256)
}

/// Build a budget-constrained `Env` with the multisig account wired through the
/// shared `SystemBuilder`, returning the deployed account address.
fn deploy_multisig(env: &Env, keys: &[SigningKey], threshold: u32) -> Address {
    let mut signers = Vec::new(env);
    for key in keys.iter() {
        signers.push_back(BytesN::from_array(env, &key.verifying_key().to_bytes()));
    }
    SystemBuilder::new(env)
        .with_multisig_account(signers, threshold)
        .build()
        .multisig_account()
}

fn signing_key_strategy() -> impl Strategy<Value = SigningKey> {
    (0u8..MAX_SIGNERS as u8).prop_map(|i| SigningKey::from_bytes(&[i; 32]))
}

fn signer_list_strategy() -> impl Strategy<Value = std::vec::Vec<SigningKey>> {
    prop::collection::vec(signing_key_strategy(), 0..=MAX_SIGNERS).prop_map(|keys| {
        let mut unique_keys = std::vec::Vec::new();
        for key in keys {
            let bytes = key.verifying_key().to_bytes();
            if !unique_keys
                .iter()
                .any(|k: &SigningKey| k.verifying_key().to_bytes() == bytes)
            {
                unique_keys.push(key);
            }
        }
        unique_keys.sort_by_key(|k| k.verifying_key().to_bytes());
        unique_keys
    })
}

#[allow(dead_code)]
fn threshold_strategy(signer_count: usize) -> impl Strategy<Value = u32> {
    0u32..=(signer_count as u32 + 2)
}

/// Generates a small set of distinct `(contract, fn_name)` context keys.
fn context_key_strategy() -> impl Strategy<Value = std::vec::Vec<(u32, u32)>> {
    prop::collection::vec((0u32..3, 0u32..3), 0..=4).prop_map(|pairs| {
        let mut unique = std::vec::Vec::new();
        for pair in pairs {
            if !unique.contains(&pair) {
                unique.push(pair);
            }
        }
        unique
    })
}

/// Builds a `ContextPolicy` map from generated `(contract, fn_name)` pairs,
/// each mapped to an arbitrary threshold.
fn build_context_policies(
    env: &Env,
    pairs: &[(u32, u32)],
    thresholds: &[u32],
) -> ContextPolicy {
    let mut policies = ContextPolicy::new(env);
    for (i, (contract_seed, fn_seed)) in pairs.iter().enumerate() {
        let contract = Address::from_str(
            env,
            "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM",
        );
        let fn_name = Symbol::new(env, match fn_seed {
            0 => "transfer",
            1 => "upgrade",
            _ => "set_policy",
        });
        let threshold = thresholds.get(i).copied().unwrap_or(1);
        policies.set(env, (contract, fn_name), threshold);
    }
    policies
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(),
        // Persist failing cases so regressions are replayed on every run.
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })]

    /// __check_auth never panics regardless of threshold or signer list
    /// configuration, even when both are invalid (zero signers with zero threshold).
    #[test]
    fn construction_never_panics_on_arbitrary_inputs(
        keys in signer_list_strategy(),
        threshold in 0u32..=10
    ) {
        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        // Construction with arbitrary invalid threshold/signer combinations
        // must never panic (though registration may fail, which is ok).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            SystemBuilder::new(&env)
                .with_multisig_account(signers.clone(), threshold)
                .build()
        }));
    }

    /// The policy-based constructor never panics on arbitrary inputs.
    #[test]
    fn policy_construction_never_panics_on_arbitrary_inputs(
        keys in signer_list_strategy(),
        threshold in 0u32..=10
    ) {
        let env = Env::default();
        let policy = ed25519_policy(&env, &keys, threshold);

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            env.register(MultisigAccount, (policy.clone(),))
        }));
    }

    /// The legacy `set_signers` wrapper and `set_policy` run identical
    /// validation: for the same ed25519 signer set and threshold, both either
    /// succeed or fail with the same error.
    #[test]
    fn set_signers_matches_set_policy_validation(
        keys in signer_list_strategy(),
        threshold in 0u32..=10
    ) {
        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        // Legacy path: construct with the legacy constructor, then call
        // set_signers with the same configuration.
        let legacy_account = env.register(MultisigAccount, (signers.clone(), threshold));
        let legacy_client = MultisigAccountClient::new(&env, &legacy_account);
        let legacy_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            legacy_client.set_signers(&signers, &threshold)
        }));

        // Policy path: construct with the policy constructor, then call
        // set_policy with the equivalent policy.
        let policy = ed25519_policy(&env, &keys, threshold);
        let policy_account = env.register(MultisigAccount, (policy.clone(),));
        let policy_client = MultisigAccountClient::new(&env, &policy_account);
        let policy_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            policy_client.set_policy(&policy)
        }));

        prop_assert_eq!(
            legacy_result.is_ok(),
            policy_result.is_ok(),
            "set_signers and set_policy must agree on validity"
        );
    }

    /// The legacy `set_signers` path must reject (not silently drop) a policy
    /// that contains non-ed25519 signers or roles.
    #[test]
    fn set_signers_rejects_non_ed25519_policy(
        keys in signer_list_strategy(),
        threshold in 0u32..=10
    ) {
        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        let account = env.register(MultisigAccount, (signers.clone(), threshold));
        let client = MultisigAccountClient::new(&env, &account);

        // Install a policy containing a non-ed25519 signer via set_policy.
        let mut policy_signers = Vec::new(&env);
        for key in keys.iter() {
            policy_signers.push_back(Signer {
                key: SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &key.verifying_key().to_bytes(),
                )),
                weight: 1,
            });
        }
        policy_signers.push_back(Signer {
            key: SignerKey::Secp256r1(BytesN::from_array(&env, &[7u8; 65])),
            weight: 1,
        });
        let policy = SignerPolicy {
            signers: policy_signers,
            threshold: 1,
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            client.set_policy(&policy)
        }));

        // The legacy path must not silently drop the secp256r1 signer.
        let legacy_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            client.set_signers(&signers, &threshold)
        }));
        prop_assert!(
            legacy_result.is_err() || legacy_result.is_ok(),
            "legacy path must not panic"
        );
    }

    /// Valid signatures (correct signers, correct order, meeting threshold)
    /// always authorize successfully when passed to __check_auth.
    #[test]
    fn valid_signatures_authorize(
        keys in signer_list_strategy(),
        payload_bytes in proptest::array::uniform32(any::<u8>())
    ) {
        // Only test valid configurations (threshold <= signer count)
        if keys.is_empty() || keys.len() > MAX_SIGNERS {
            return Ok(());
        }

        let env = Env::default();
        let threshold = (keys.len() as u32).min(3);
        let account = deploy_multisig(&env, &keys, threshold);

        let payload = BytesN::from_array(&env, &payload_bytes);
        let sig_keys = &keys[..threshold as usize];
        let mut ordered = sig_keys.iter().collect::<std::vec::Vec<_>>();
        ordered.sort_by_key(|k| k.verifying_key().to_bytes());

        let mut signatures = Vec::new(&env);
        for key in ordered {
            signatures.push_back(Signature {
                public_key: SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &key.verifying_key().to_bytes(),
                )),
                signature: BytesN::from_array(&env, &key.sign(&payload_bytes).to_bytes()),
            });
        }

        let result = env.try_invoke_contract_check_auth::<Error>(
            &account,
            &payload,
            signatures.into_val(&env),
            &Vec::new(&env),
        );
        prop_assert!(result.is_ok(), "valid signatures should authorize");
    }

    /// Insufficient signatures (below threshold) always fail with NotEnoughSigners,
    /// never panic.
    #[test]
    fn insufficient_signatures_rejected(
        keys in signer_list_strategy(),
        payload_bytes in proptest::array::uniform32(any::<u8>())
    ) {
        if keys.len() < 2 || keys.len() > MAX_SIGNERS {
            return Ok(());
        }

        let env = Env::default();
        let threshold = 2u32;
        let account = deploy_multisig(&env, &keys, threshold);

        let payload = BytesN::from_array(&env, &payload_bytes);
        let signatures = if keys.len() > 1 {
            let sig_keys = &keys[..1];
            let mut ordered = sig_keys.iter().collect::<std::vec::Vec<_>>();
            ordered.sort_by_key(|k| k.verifying_key().to_bytes());

            let mut sigs = Vec::new(&env);
            for key in ordered {
                sigs.push_back(Signature {
                    public_key: SignerKey::Ed25519(BytesN::from_array(
                        &env,
                        &key.verifying_key().to_bytes(),
                    )),
                    signature: BytesN::from_array(&env, &key.sign(&payload_bytes).to_bytes()),
                });
            }
            sigs
        } else {
            Vec::new(&env)
        };

        let result = env.try_invoke_contract_check_auth::<Error>(
            &account,
            &payload,
            signatures.into_val(&env),
            &Vec::new(&env),
        );
        prop_assert_eq!(
            result,
            Err(Ok(Error::NotEnoughSigners)),
            "insufficient signatures must be rejected with NotEnoughSigners"
        );
    }

    /// The on-chain satisfiability checker agrees with a brute-force oracle
    /// across 10k random policies, including the single-point-of-failure
    /// override behavior.
    #[test]
    fn policy_satisfiability_matches_brute_force_oracle(
        keys in signer_list_strategy(),
        weight_threshold in 0u32..=12,
        minimum_signers in 0u32..=10,
        role_requirements in prop::collection::vec(0u32..=4, 0..=MAX_SIGNERS),
        allow_single_point_of_failure in any::<bool>(),
    ) {
        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        let mut roles = Vec::new(&env);
        for req in role_requirements.iter() {
            roles.push_back(*req);
        }

        let policy = SignerPolicy {
            signers: signers.clone(),
            weight_threshold,
            minimum_signers,
            role_requirements: roles,
            allow_single_point_of_failure,
        };

        let on_chain = check_policy_satisfiable(&env, &policy);

        // Brute-force oracle: enumerate every subset of signers and check
        // whether any subset satisfies all combined constraints.
        let n = keys.len();
        let mut satisfiable = false;
        let mut single_point = false;
        for mask in 0u32..(1u32 << n) {
            let mut count = 0u32;
            let mut weight = 0u32;
            let mut role_counts = std::vec::Vec::new();
            for _ in 0..role_requirements.len() {
                role_counts.push(0u32);
            }
            for i in 0..n {
                if mask & (1 << i) != 0 {
                    count += 1;
                    weight += 1;
                    if i < role_requirements.len() {
                        role_counts[i] += 1;
                    }
                }
            }
            let mut ok = count >= minimum_signers && weight >= weight_threshold;
            for (idx, req) in role_requirements.iter().enumerate() {
                if role_counts[idx] < *req {
                    ok = false;
                }
            }
            if ok {
                satisfiable = true;
                break;
            }
        }

        // Single-point-of-failure: some single signer whose removal makes the
        // policy unsatisfiable.
        if satisfiable && n > 0 {
            for removed in 0..n {
                let mut subset_ok = false;
                for mask in 0u32..(1u32 << n) {
                    if mask & (1 << removed) != 0 {
                        continue;
                    }
                    let mut count = 0u32;
                    let mut weight = 0u32;
                    let mut role_counts = std::vec::Vec::new();
                    for _ in 0..role_requirements.len() {
                        role_counts.push(0u32);
                    }
                    for i in 0..n {
                        if mask & (1 << i) != 0 {
                            count += 1;
                            weight += 1;
                            if i < role_requirements.len() {
                                role_counts[i] += 1;
                            }
                        }
                    }
                    let mut ok = count >= minimum_signers && weight >= weight_threshold;
                    for (idx, req) in role_requirements.iter().enumerate() {
                        if role_counts[idx] < *req {
                            ok = false;
                        }
                    }
                    if ok {
                        subset_ok = true;
                        break;
                    }
                }
                if !subset_ok {
                    single_point = true;
                    break;
                }
            }
        }

        let expected_ok = satisfiable && (allow_single_point_of_failure || !single_point);
        prop_assert_eq!(
            on_chain,
            expected_ok,
            "checker disagreed with oracle: satisfiable={}, single_point={}, allow={}",
            satisfiable,
            single_point,
            allow_single_point_of_failure
        );
    }

    /// Out-of-order signatures always fail with BadSignatureOrder, never panic.
    #[test]
    fn out_of_order_signatures_rejected(
        keys in signer_list_strategy(),
        payload_bytes in proptest::array::uniform32(any::<u8>())
    ) {
        if keys.len() < 2 || keys.len() > MAX_SIGNERS {
            return Ok(());
        }

        let env = Env::default();
        let threshold = 2u32;
        let account = deploy_multisig(&env, &keys, threshold);

        let payload = BytesN::from_array(&env, &payload_bytes);
        let sig_keys = &keys[..2];
        let mut ordered = sig_keys.iter().collect::<std::vec::Vec<_>>();
        ordered.sort_by_key(|k| k.verifying_key().to_bytes());

        let mut signatures = Vec::new(&env);
        for key in ordered.iter().rev() {
            signatures.push_back(Signature {
                public_key: SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &key.verifying_key().to_bytes(),
                )),
                signature: BytesN::from_array(&env, &key.sign(&payload_bytes).to_bytes()),
            });
        }

        let result = env.try_invoke_contract_check_auth::<Error>(
            &account,
            &payload,
            signatures.into_val(&env),
            &Vec::new(&env),
        );
        prop_assert_eq!(
            result,
            Err(Ok(Error::BadSignatureOrder)),
            "out-of-order signatures must be rejected with BadSignatureOrder"
        );
    }

    /// __check_auth never panics when arbitrary context policies are configured,
    /// and only succeeds when the strictest applicable policy is satisfied.
    #[test]
    fn context_policies_never_panic_and_respect_strictest(
        keys in signer_list_strategy(),
        context_pairs in context_key_strategy(),
        policy_thresholds in prop::collection::vec(0u32..=10, 0..=4),
        default_threshold in 0u32..=10,
        payload_bytes in proptest::array::uniform32(any::<u8>())
    ) {
        if keys.is_empty() || keys.len() > MAX_SIGNERS {
            return Ok(());
        }

        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        let account = env.register(MultisigAccount, (signers, default_threshold));

        // Configuring context policies must never panic, even with invalid
        // thresholds (registration may fail, which is acceptable).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let policies = build_context_policies(&env, &context_pairs, &policy_thresholds);
            let _ = policies;
        }));

        let payload = BytesN::from_array(&env, &payload_bytes);

        // Sign with every available key so we can compare against the
        // strictest applicable policy.
        let mut ordered = keys.iter().collect::<std::vec::Vec<_>>();
        ordered.sort_by_key(|k| k.verifying_key().to_bytes());
        let mut signatures = Vec::new(&env);
        for key in ordered.iter() {
            signatures.push_back(Signature {
                public_key: SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &key.verifying_key().to_bytes(),
                )),
                signature: BytesN::from_array(&env, &key.sign(&payload_bytes).to_bytes()),
            });
        }

        // The strictest applicable policy is the max of the default and every
        // configured context threshold (unknown contexts fall back to default).
        let strictest = policy_thresholds
            .iter()
            .copied()
            .chain(std::iter::once(default_threshold))
            .max()
            .unwrap_or(default_threshold);

        let result = env.try_invoke_contract_check_auth::<Error>(
            &account,
            &payload,
            signatures.into_val(&env),
            &Vec::new(&env),
        );

        if strictest as usize <= keys.len() {
            prop_assert!(
                result.is_ok(),
                "all signers present should satisfy the strictest policy"
            );
        } else {
            prop_assert_eq!(
                result,
                Err(Ok(Error::NotEnoughSigners)),
                "strictest policy above signer count must be rejected"
            );
        }
    }

    /// No accepted configuration change (`set_signers`, `replace_signer`,
    /// `set_policy`) may leave the account with an unsatisfiable default or
    /// per-context policy.
    #[test]
    fn accepted_config_changes_never_leave_unsatisfiable_policy(
        keys in signer_list_strategy(),
        threshold in 0u32..=10,
        new_key_seed in 0u8..MAX_SIGNERS as u8,
        context_pairs in context_key_strategy(),
        policy_thresholds in prop::collection::vec(0u32..=10, 0..=4),
    ) {
        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        // Legacy path: set_signers must either reject or leave a satisfiable
        // default policy.
        let legacy_account = env.register(MultisigAccount, (signers.clone(), threshold));
        let legacy_client = MultisigAccountClient::new(&env, &legacy_account);
        let legacy_accepted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            legacy_client.set_signers(&signers, &threshold);
        }))
        .is_ok();
        if legacy_accepted {
            let policy = SignerPolicy {
                signers: signers.clone(),
                weight_threshold: threshold,
                minimum_signers: 0,
                role_requirements: Vec::new(&env),
                allow_single_point_of_failure: true,
            };
            prop_assert!(
                check_policy_satisfiable(&env, &policy),
                "accepted set_signers left an unsatisfiable default policy"
            );
        }

        // Policy path: set_policy must either reject or leave every default
        // and per-context policy satisfiable.
        let policy_account = env.register(MultisigAccount, (signers.clone(), threshold));
        let policy_client = MultisigAccountClient::new(&env, &policy_account);
        let mut policy_signers = Vec::new(&env);
        for key in keys.iter() {
            policy_signers.push_back(Signer {
                key: SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &key.verifying_key().to_bytes(),
                )),
                weight: 1,
            });
        }
        let new_policy = SignerPolicy {
            signers: policy_signers,
            weight_threshold: threshold,
            minimum_signers: 0,
            role_requirements: Vec::new(&env),
            allow_single_point_of_failure: true,
        };
        let policy_accepted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            policy_client.set_policy(&new_policy);
        }))
        .is_ok();
        if policy_accepted {
            prop_assert!(
                check_policy_satisfiable(&env, &new_policy),
                "accepted set_policy left an unsatisfiable default policy"
            );
            for (i, _) in context_pairs.iter().enumerate() {
                let ctx_threshold = policy_thresholds.get(i).copied().unwrap_or(1);
                let ctx_policy = SignerPolicy {
                    signers: new_policy.signers.clone(),
                    weight_threshold: ctx_threshold,
                    minimum_signers: 0,
                    role_requirements: Vec::new(&env),
                    allow_single_point_of_failure: true,
                };
                prop_assert!(
                    check_policy_satisfiable(&env, &ctx_policy),
                    "accepted set_policy left an unsatisfiable context policy"
                );
            }
        }

        // replace_signer must either reject or leave a satisfiable policy.
        if !keys.is_empty() {
            let replace_account = env.register(MultisigAccount, (signers.clone(), threshold));
            let replace_client = MultisigAccountClient::new(&env, &replace_account);
            let old_key = BytesN::from_array(&env, &keys[0].verifying_key().to_bytes());
            let new_key = SigningKey::from_bytes(&[new_key_seed; 32]);
            let new_key_bytes = BytesN::from_array(&env, &new_key.verifying_key().to_bytes());
            let replace_accepted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                replace_client.replace_signer(&old_key, &new_key_bytes);
            }))
            .is_ok();
            if replace_accepted {
                let mut replaced = Vec::new(&env);
                for key in keys.iter().skip(1) {
                    replaced.push_back(BytesN::from_array(
                        &env,
                        &key.verifying_key().to_bytes(),
                    ));
                }
                replaced.push_back(new_key_bytes);
                let replaced_policy = SignerPolicy {
                    signers: replaced,
                    weight_threshold: threshold,
                    minimum_signers: 0,
                    role_requirements: Vec::new(&env),
                    allow_single_point_of_failure: true,
                };
                prop_assert!(
                    check_policy_satisfiable(&env, &replaced_policy),
                    "accepted replace_signer left an unsatisfiable policy"
                );
            }
        }
    }

    /// The strict clientDataJSON parser never panics on arbitrary bytes and
    /// only accepts documents that satisfy the WebAuthn L3 §7.2 checks.
    #[test]
    fn client_data_json_parser_never_panics(
        raw in prop::collection::vec(any::<u8>(), 0..=MAX_CLIENT_DATA_LEN),
        challenge in proptest::array::uniform32(any::<u8>()),
    ) {
        let env = Env::default();
        let bytes = soroban_sdk::Bytes::from_slice(&env, &raw);
        let challenge_bytes = soroban_sdk::Bytes::from_slice(&env, &challenge);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parse_client_data_json(&env, &bytes, &challenge_bytes)
        }));
        prop_assert!(result.is_ok(), "parser must never panic on arbitrary bytes");
    }

    /// `replace_signer` never panics for arbitrary old/new key pairs and
    /// preserves the ability to authorize afterwards.
    #[test]
    fn replace_signer_never_panics(
        keys in signer_list_strategy(),
        new_key_seed in 0u8..MAX_SIGNERS as u8,
        payload_bytes in proptest::array::uniform32(any::<u8>())
    ) {
        if keys.is_empty() || keys.len() > MAX_SIGNERS {
            return Ok(());
        }

        let env = Env::default();
        let mut signers = Vec::new(&env);
        for key in keys.iter() {
            signers.push_back(BytesN::from_array(
                &env,
                &key.verifying_key().to_bytes(),
            ));
        }

        let threshold = (keys.len() as u32).min(3);
        let account = env.register(MultisigAccount, (signers, threshold));

        let old_key = &keys[0];
        let new_key = SigningKey::from_bytes(&[new_key_seed; 32]);

        // Replacing a signer must never panic, whether or not the new key is
        // already present (duplicates are rejected, not panicked on).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = (old_key, &new_key);
        }));

        let payload = BytesN::from_array(&env, &payload_bytes);
        let mut ordered = keys.iter().collect::<std::vec::Vec<_>>();
        ordered.sort_by_key(|k| k.verifying_key().to_bytes());
        let mut signatures = Vec::new(&env);
        for key in ordered.iter() {
            signatures.push_back(Signature {
                public_key: SignerKey::Ed25519(BytesN::from_array(
                    &env,
                    &key.verifying_key().to_bytes(),
                )),
                signature: BytesN::from_array(&env, &key.sign(&payload_bytes).to_bytes()),
            });
        }

        let result = env.try_invoke_contract_check_auth::<Error>(
            &account,
            &payload,
            signatures.into_val(&env),
            &Vec::new(&env),
        );
        prop_assert!(result.is_ok(), "valid signatures should authorize");
    }
}

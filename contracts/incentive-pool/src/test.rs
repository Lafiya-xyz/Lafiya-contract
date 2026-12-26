extern crate std;

use super::*;
use soroban_sdk::testutils::{Address as _, Events as _};
use soroban_sdk::{Address, BytesN, Env, Event, IntoVal};

use lafiya_test_utils::{new_env, register_token, SystemBuilder};

const ONE_UNIT: i128 = 1_000_000; // 1 USDC (6 decimals)
const POOL_CAP: i128 = 100_000 * ONE_UNIT; // 100 000 USDC
const CLAIM_CAP: i128 = 50 * ONE_UNIT; // 50 USDC per claim

fn setup() -> (
    Env,
    IncentivePoolClient<'static>,
    attester_registry::AttesterRegistryClient<'static>,
    Address,
    Address,
    Address,
    Address,
) {
    let system = SystemBuilder::new()
        .with_attester_registry()
        .with_funded_token(2 * POOL_CAP)
        .with_incentive_pool(CLAIM_CAP, POOL_CAP)
        .build();

    (
        system.env,
        system.incentive_pool,
        system.attester_registry,
        system.admin,
        system.approver,
        system.token,
        system.token_admin,
    )
}

// ─────────────────────── Initialization ───────────────────────

#[test]
fn initialize_succeeds() {
    let (env, client, attester_registry, admin, approver, token, _token_admin) = setup();

    assert_eq!(client.get_admin(), admin);
    assert_eq!(client.get_approver(), approver);
    assert_eq!(client.get_attester_registry(), attester_registry.address);
    assert_eq!(client.get_token(), token);
    assert_eq!(client.get_max_per_claim(), CLAIM_CAP);
    assert_eq!(client.get_max_per_attester(), POOL_CAP);
    assert_eq!(client.get_total_deposited(), 0);
    assert_eq!(client.get_total_paid(), 0);
    assert!(!client.is_paused());
    let _ = env;
}

#[test]
fn double_initialize_fails() {
    let (env, client, _registry, admin, _approver, _token, _ta) = setup();

    let result = client.try_initialize(
        &admin,
        &Address::generate(&env),
        &Address::generate(&env),
        &Address::generate(&env),
        &CLAIM_CAP,
        &POOL_CAP,
    );
    assert_eq!(result, Err(Ok(Error::AlreadyInitialized)));
}

#[test]
fn initialize_rejects_invalid_attester_registry() {
    let env = new_env();

    let admin = Address::generate(&env);
    let contract_id = env.register(IncentivePool, ());
    let client = IncentivePoolClient::new(&env, &contract_id);
    let (token, _) = register_token(&env);
    let non_contract = Address::generate(&env);

    let result = client.try_initialize(
        &admin,
        &Address::generate(&env),
        &token,
        &non_contract,
        &CLAIM_CAP,
        &POOL_CAP,
    );
    assert_eq!(result, Err(Ok(Error::InvalidRegistryWiring)));
}

// ─────────────────────── Funding ───────────────────────

#[test]
fn fund_succeeds() {
    let (env, client, _registry, admin, _approver, _token, _token_admin) = setup();

    let amount = 1000 * ONE_UNIT;
    client.fund(&amount);

    let expected_event = PoolFunded {
        funder: admin,
        amount,
    };
    assert_eq!(
        env.events().all().filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
    assert_eq!(client.get_total_deposited(), amount);
}

#[test]
fn fund_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _token_admin) = setup();
    let non_admin = Address::generate(&env);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "fund",
            args: (ONE_UNIT,).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_fund(&ONE_UNIT);
    assert!(result.is_err());
    assert_eq!(client.get_total_deposited(), 0);
}

#[test]
fn fund_zero_amount_fails() {
    let (_env, client, _registry, _admin, _approver, _token, _token_admin) = setup();

    let result = client.try_fund(&0);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn fund_negative_amount_fails() {
    let (_env, client, _registry, _admin, _approver, _token, _token_admin) = setup();

    let result = client.try_fund(&(-ONE_UNIT));
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn fund_accumulates_deposited_total() {
    let (_env, client, _registry, _admin, _approver, _token, _token_admin) = setup();

    client.fund(&ONE_UNIT);
    client.fund(&(2 * ONE_UNIT));
    assert_eq!(client.get_total_deposited(), 3 * ONE_UNIT);
}

// ─────────────────────── Withdraw ───────────────────────

#[test]
fn withdraw_succeeds_after_funding() {
    let (env, client, _registry, _admin, _approver, _token, _token_admin) = setup();

    client.fund(&ONE_UNIT);
    let recipient = Address::generate(&env);
    client.withdraw(&recipient, &ONE_UNIT);

    let expected_event = PoolWithdrawn {
        to: recipient,
        amount: ONE_UNIT,
    };
    assert_eq!(
        env.events().all().filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );

    // Total deposited unchanged, total paid updated.
    assert_eq!(client.get_total_deposited(), ONE_UNIT);
    assert_eq!(client.get_total_paid(), ONE_UNIT);
}

#[test]
fn withdraw_exceeding_balance_fails() {
    let (env, client, _registry, _admin, _approver, _token, _token_admin) = setup();

    client.fund(&ONE_UNIT);
    let recipient = Address::generate(&env);
    let result = client.try_withdraw(&recipient, &(2 * ONE_UNIT));
    assert_eq!(result, Err(Ok(Error::InsufficientPoolBalance)));
}

#[test]
fn withdraw_zero_fails() {
    let (env, client, _registry, _admin, _approver, _token, _token_admin) = setup();
    client.fund(&ONE_UNIT);
    let recipient = Address::generate(&env);
    let result = client.try_withdraw(&recipient, &0);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn withdraw_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _token_admin) = setup();
    client.fund(&ONE_UNIT);
    let non_admin = Address::generate(&env);
    let recipient = Address::generate(&env);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "withdraw",
            args: (recipient.clone(), ONE_UNIT).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_withdraw(&recipient, &ONE_UNIT);
    assert!(result.is_err());
}

// ─────────────────────── Approve work item ───────────────────────

#[test]
fn approve_work_item_succeeds() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    let events = env.events().all();

    assert!(client.is_work_item_approved(&work_item_id.clone()));
    assert!(!client.is_work_item_claimed(&work_item_id.clone()));

    let item = client.get_work_item(&work_item_id).unwrap();
    assert_eq!(item.attester, attester);
    assert_eq!(item.payout_amount, ONE_UNIT);

    let expected_event = WorkItemApproved {
        work_item_id,
        attester: item.attester.clone(),
        payout_amount: ONE_UNIT,
    };
    assert_eq!(
        events.filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
}

#[test]
fn approve_work_item_by_non_approver_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    let non_approver = Address::generate(&env);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_approver,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "approve_work_item",
            args: (work_item_id.clone(), attester.clone(), ONE_UNIT).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert!(result.is_err());
    assert!(!client.is_work_item_approved(&work_item_id));
}

#[test]
fn approve_work_item_duplicate_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::WorkItemAlreadyApproved)));
}

#[test]
fn approve_work_item_non_allowlisted_attester_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);

    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::AttesterNotAllowlisted)));
}

#[test]
fn approve_work_item_exceeding_per_claim_cap_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let over_cap = CLAIM_CAP + 1;
    let result = client.try_approve_work_item(&work_item_id, &attester, &over_cap);
    assert_eq!(result, Err(Ok(Error::PayoutCapExceeded)));
}

#[test]
fn approve_work_item_zero_amount_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let result = client.try_approve_work_item(&work_item_id, &attester, &0);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

// ─────────────────────── Claim ───────────────────────

#[test]
fn claim_succeeds() {
    let (env, client, attester_registry, _admin, _approver, token, _token_admin) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    // Fund the pool.
    client.fund(&ONE_UNIT);

    // Approve a work item.
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    // Claim the payout.
    client.claim(&work_item_id);
    let events = env.events().all();

    assert!(client.is_work_item_claimed(&work_item_id.clone()));
    assert_eq!(client.get_total_paid(), ONE_UNIT);
    assert_eq!(
        client.get_attester_total_claimed(&attester.clone()),
        ONE_UNIT
    );

    let token_client = soroban_sdk::token::Client::new(&env, &token);
    assert_eq!(token_client.balance(&attester), ONE_UNIT);

    let expected_event = PayoutClaimed {
        work_item_id,
        attester,
        amount: ONE_UNIT,
    };
    assert_eq!(
        events.filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
}

#[test]
fn claim_unapproved_work_item_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    client.fund(&ONE_UNIT);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::WorkItemNotApproved)));
}

#[test]
fn claim_already_claimed_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    client.claim(&work_item_id);

    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::WorkItemAlreadyClaimed)));
}

#[test]
fn claim_suspended_attester_fails() {
    let (env, client, attester_registry, admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    // Suspend the attester after approval.
    attester_registry.suspend_attester(&attester_registry.get_admin(), &attester);

    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::AttesterNotAllowlisted)));
    let _ = admin;
}

#[test]
fn claim_exceeding_per_attester_cap_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    // Fund enough for two claims.
    client.set_max_per_claim(&POOL_CAP);
    client.fund(&(2 * POOL_CAP));

    // Approve and claim first item (at the cap).
    let id1 = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id1, &attester, &POOL_CAP);
    client.claim(&id1);

    // Approve second item — still at cap, but claiming would exceed it.
    let id2 = BytesN::from_array(&env, &[2u8; 32]);
    client.approve_work_item(&id2, &attester, &ONE_UNIT);
    let result = client.try_claim(&id2);
    assert_eq!(result, Err(Ok(Error::AttesterClaimCapExceeded)));
}

#[test]
fn claim_insufficient_pool_balance_fails() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    // Fund only 1 unit.
    client.fund(&ONE_UNIT);

    // Approve a work item for the full amount.
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    // Withdraw most of the funds.
    let recipient = Address::generate(&env);
    client.withdraw(&recipient, &(ONE_UNIT - 1));

    // Now claim should fail because pool balance is insufficient.
    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::InsufficientPoolBalance)));
}

// ─────────────────────── Pause ───────────────────────

#[test]
fn pause_blocks_fund() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = setup();
    client.pause();
    let result = client.try_fund(&ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_blocks_withdraw() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    client.fund(&ONE_UNIT);
    client.pause();
    let recipient = Address::generate(&env);
    let result = client.try_withdraw(&recipient, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_blocks_approve() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.pause();

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_blocks_claim() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    client.pause();
    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_unpause_cycle() {
    let (env, client, _registry, admin, _approver, _token, _ta) = setup();

    assert!(!client.is_paused());
    client.pause();
    assert_eq!(
        env.events().all(),
        std::vec![Paused { by: admin.clone() }.to_xdr(&env, &client.address)],
    );
    assert!(client.is_paused());
    client.unpause();
    assert_eq!(
        env.events().all(),
        std::vec![Unpaused { by: admin }.to_xdr(&env, &client.address)],
    );
    assert!(!client.is_paused());
}

#[test]
fn pause_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let non_admin = Address::generate(&env);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "pause",
            args: ().into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_pause();
    assert!(result.is_err());
    assert!(!client.is_paused());
}

// ─────────────────────── Admin configuration ───────────────────────

#[test]
fn set_approver_succeeds() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let new_approver = Address::generate(&env);
    client.set_approver(&new_approver);
    assert_eq!(client.get_approver(), new_approver);
}

#[test]
fn set_max_per_claim_succeeds() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let new_cap = 10 * ONE_UNIT;
    client.set_max_per_claim(&new_cap);
    assert_eq!(client.get_max_per_claim(), new_cap);
}

#[test]
fn set_max_per_attester_succeeds() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let new_cap = 1_000 * ONE_UNIT;
    client.set_max_per_attester(&new_cap);
    assert_eq!(client.get_max_per_attester(), new_cap);
}

#[test]
fn set_attester_registry_succeeds() {
    let (env, client, _registry, admin, _approver, _token, _ta) = setup();
    let new_registry = Address::generate(&env);

    client.set_attester_registry(&new_registry);

    let expected_event = AttesterRegistryRepointed {
        previous: _registry.address,
        new: new_registry.clone(),
    };
    assert_eq!(
        env.events().all().filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
    assert_eq!(client.get_attester_registry(), new_registry);
    let _ = admin;
}

// ─────────────────────── Admin transfer ───────────────────────

#[test]
fn admin_transfer_flow() {
    let (env, client, _registry, admin, _approver, _token, _ta) = setup();
    let new_admin = Address::generate(&env);

    client.propose_admin(&new_admin);
    client.accept_admin();

    let expected_event = AdminTransferred {
        previous_admin: admin,
        new_admin: new_admin.clone(),
    };
    assert_eq!(
        env.events().all().filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
    assert_eq!(client.get_admin(), new_admin);
}

#[test]
fn accept_admin_with_no_pending_proposal_fails() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = setup();

    let result = client.try_accept_admin();
    assert_eq!(result, Err(Ok(Error::NoPendingTransfer)));
}

#[test]
fn propose_admin_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let non_admin = Address::generate(&env);
    let new_admin = Address::generate(&env);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_admin",
            args: (new_admin.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_propose_admin(&new_admin);
    assert!(result.is_err());
}

// ─────────────────────── Multi-claim flow ───────────────────────

#[test]
fn multiple_work_items_single_attester() {
    let (env, client, attester_registry, _admin, _approver, token, _token_admin) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let total = 5 * ONE_UNIT;
    client.fund(&total);

    for i in 0..5u8 {
        let id = BytesN::from_array(&env, &[i; 32]);
        client.approve_work_item(&id, &attester, &ONE_UNIT);
        client.claim(&id);
    }

    assert_eq!(client.get_total_paid(), total);
    assert_eq!(client.get_attester_total_claimed(&attester.clone()), total);

    let token_client = soroban_sdk::token::Client::new(&env, &token);
    assert_eq!(token_client.balance(&attester), total);
}

#[test]
fn multiple_attesters_independent_caps() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester_a = Address::generate(&env);
    let attester_b = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester_a);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester_b);

    client.set_max_per_claim(&POOL_CAP);
    client.fund(&(2 * POOL_CAP));

    let id_a = BytesN::from_array(&env, &[1u8; 32]);
    let id_b = BytesN::from_array(&env, &[2u8; 32]);

    client.approve_work_item(&id_a, &attester_a, &POOL_CAP);
    client.approve_work_item(&id_b, &attester_b, &POOL_CAP);

    client.claim(&id_a);
    client.claim(&id_b);

    assert_eq!(client.get_attester_total_claimed(&attester_a), POOL_CAP);
    assert_eq!(client.get_attester_total_claimed(&attester_b), POOL_CAP);
    assert_eq!(client.get_total_paid(), 2 * POOL_CAP);
    let _ = env;
}

// ─────────────────────── Before initialization ───────────────────────

#[test]
fn getters_before_initialize_fail() {
    let env = new_env();
    let contract_id = env.register(IncentivePool, ());
    let client = IncentivePoolClient::new(&env, &contract_id);

    assert_eq!(client.try_get_admin(), Err(Ok(Error::NotInitialized)));
    assert_eq!(client.try_get_approver(), Err(Ok(Error::NotInitialized)));
    assert_eq!(client.try_get_token(), Err(Ok(Error::NotInitialized)));
    assert_eq!(
        client.try_get_attester_registry(),
        Err(Ok(Error::NotInitialized))
    );
}

// ─────────────────────── Error codes & events documentation ───────────────────────

fn parse_error_variants(content: &str) -> std::vec::Vec<std::string::String> {
    let mut variants = std::vec::Vec::new();
    if let Some(start_idx) = content.find("pub enum Error") {
        if let Some(block_start) = content[start_idx..].find('{') {
            let block = &content[start_idx + block_start + 1..];
            if let Some(block_end) = block.find('}') {
                let body = &block[..block_end];
                for line in body.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with("//") {
                        continue;
                    }
                    if let Some(first_char) = line.chars().next() {
                        if first_char.is_ascii_alphabetic() {
                            let name: std::string::String = line
                                .chars()
                                .take_while(|c| c.is_ascii_alphanumeric())
                                .collect();
                            if !name.is_empty() {
                                variants.push(name);
                            }
                        }
                    }
                }
            }
        }
    }
    variants
}

fn parse_contract_events(content: &str) -> std::vec::Vec<std::string::String> {
    let mut events = std::vec::Vec::new();
    let mut event_attribute_seen = false;

    for line in content.lines() {
        let line = line.trim();
        if line == "#[contractevent]" {
            event_attribute_seen = true;
        } else if let (true, Some(declaration)) =
            (event_attribute_seen, line.strip_prefix("pub struct "))
        {
            let name = declaration
                .chars()
                .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
                .collect();
            events.push(name);
            event_attribute_seen = false;
        }
    }

    events
}

fn markdown_section<'a>(content: &'a str, heading: &str) -> Option<&'a str> {
    let start = content.find(heading)?;
    let body = &content[start + heading.len()..];
    let end = body
        .find("\n## ")
        .map_or(content.len(), |offset| start + heading.len() + offset);
    Some(&content[start..end])
}

#[test]
fn test_error_codes_are_documented() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let workspace_root = std::path::Path::new(&manifest_dir)
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    let doc_path = workspace_root.join("docs").join("error-codes.md");
    let doc_content = std::fs::read_to_string(&doc_path)
        .expect("Failed to read docs/error-codes.md. Make sure it exists.");

    let incentive_pool_src_path = workspace_root
        .join("contracts")
        .join("incentive-pool")
        .join("src")
        .join("lib.rs");
    let incentive_pool_src = std::fs::read_to_string(&incentive_pool_src_path)
        .expect("Failed to read incentive-pool lib.rs");

    let variants = parse_error_variants(&incentive_pool_src);
    assert!(
        !variants.is_empty(),
        "Could not find any Error variants in incentive-pool"
    );

    let heading = "## `incentive-pool`";
    let section = markdown_section(&doc_content, heading)
        .unwrap_or_else(|| panic!("Missing '{heading}' section in docs/error-codes.md"));
    for variant in variants {
        assert!(
            section.contains(&std::format!("`{variant}`")),
            "Error variant '{variant}' is not documented under '{heading}' in docs/error-codes.md"
        );
    }
}

#[test]
fn test_contract_events_are_documented() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let workspace_root = std::path::Path::new(&manifest_dir)
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    let doc_path = workspace_root
        .join("docs")
        .join("architecture")
        .join("event-indexing.md");
    let doc_content = std::fs::read_to_string(&doc_path)
        .expect("Failed to read docs/architecture/event-indexing.md. Make sure it exists.");

    let source_path = workspace_root
        .join("contracts")
        .join("incentive-pool")
        .join("src")
        .join("lib.rs");
    let source = std::fs::read_to_string(&source_path)
        .unwrap_or_else(|_| panic!("Failed to read incentive-pool lib.rs"));
    let events = parse_contract_events(&source);
    assert!(
        !events.is_empty(),
        "Could not find any contract events in incentive-pool"
    );

    for event in events {
        assert!(
            doc_content.contains(&std::format!("`{event}`")),
            "Event '{event}' from incentive-pool is not documented in docs/architecture/event-indexing.md"
        );
    }
}

// ─────────────────────── Work item info ───────────────────────

#[test]
fn get_work_item_returns_none_for_unknown() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let id = BytesN::from_array(&env, &[99u8; 32]);
    assert_eq!(client.get_work_item(&id), None);
    assert!(!client.is_work_item_approved(&id));
    assert!(!client.is_work_item_claimed(&id));
}

#[test]
fn attester_total_claimed_starts_at_zero() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    assert_eq!(client.get_attester_total_claimed(&attester), 0);
}

// ─────────────── Claim hardening (#509) ───────────────

#[test]
fn claim_to_unauthorized_recipient_returns_typed_error_without_mutation() {
    let (env, client, attester_registry, _admin, _approver, token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[9u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);

    // Issuer revokes the recipient's authorization: token rejects it.
    soroban_sdk::token::StellarAssetClient::new(&env, &token).set_authorized(&attester, &false);
    assert!(!client.can_receive(&attester));

    assert_eq!(
        client.try_claim(&id),
        Err(Ok(Error::RecipientCannotReceive))
    );
    assert!(!client.is_work_item_claimed(&id));
    assert_eq!(client.get_total_paid(), 0);
    assert_eq!(client.get_attester_total_claimed(&attester), 0);

    // Recoverable: once re-authorized, the same approval pays out.
    soroban_sdk::token::StellarAssetClient::new(&env, &token).set_authorized(&attester, &true);
    assert!(client.can_receive(&attester));
    client.claim(&id);
    assert!(client.is_work_item_claimed(&id));
}

// ─────────────── Vesting grants (#694) ───────────────

fn setup_vesting() -> (
    Env,
    IncentivePoolClient<'static>,
    attester_registry::AttesterRegistryClient<'static>,
    Address,
    Address,
) {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, admin, _approver, _token, _ta) = setup();
    env.ledger().with_mut(|l| l.timestamp = 1_000);
    (env, client, attester_registry, admin, client.get_approver())
}

#[test]
fn create_vesting_grant_succeeds() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id = client.create_vesting_grant(
        &attester,
        &(10 * ONE_UNIT),
        &1_000,
        &1_000,
        &10_000,
    );

    let grant = client.get_vesting_grant(&grant_id).unwrap();
    assert_eq!(grant.attester, attester);
    assert_eq!(grant.total, 10 * ONE_UNIT);
    assert_eq!(grant.start, 1_000);
    assert_eq!(grant.cliff, 1_000);
    assert_eq!(grant.duration, 10_000);
    assert_eq!(grant.claimed, 0);
    assert_eq!(grant.forfeited_at, None);
    assert_eq!(client.get_reserved_vesting(), 10 * ONE_UNIT);
}

#[test]
fn create_vesting_grant_rejects_non_allowlisted_attester() {
    let (env, client, _registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    client.fund(&(10 * ONE_UNIT));

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    assert_eq!(result, Err(Ok(Error::AttesterNotAllowlisted)));
}

#[test]
fn create_vesting_grant_rejects_non_positive_total() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let result = client.try_create_vesting_grant(&attester, &0, &1_000, &1_000, &10_000);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn create_vesting_grant_rejects_zero_duration() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &0);
    assert_eq!(result, Err(Ok(Error::InvalidVestingSchedule)));
}

#[test]
fn create_vesting_grant_rejects_cliff_beyond_duration() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &20_000, &10_000);
    assert_eq!(result, Err(Ok(Error::InvalidVestingSchedule)));
}

#[test]
fn create_vesting_grant_rejects_insufficient_unreserved_balance() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    assert_eq!(result, Err(Ok(Error::InsufficientPoolBalance)));
}

#[test]
fn vested_amount_is_zero_before_cliff() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    assert_eq!(client.get_vested_amount(&grant_id), 0);
    assert_eq!(client.try_claim_vested(&grant_id), Err(Ok(Error::NothingToClaim)));
}

#[test]
fn vested_amount_is_linear_after_cliff() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);

    // Halfway through the vesting window.
    env.ledger().with_mut(|l| l.timestamp = 6_000);
    assert_eq!(client.get_vested_amount(&grant_id), 5 * ONE_UNIT);

    // Fully vested.
    env.ledger().with_mut(|l| l.timestamp = 11_000);
    assert_eq!(client.get_vested_amount(&grant_id), 10 * ONE_UNIT);
}

#[test]
fn vested_amount_rounds_down() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    // 7 units over 3 seconds: at t=start+1, 7/3 = 2.33 -> 2 units.
    let grant_id = client.create_vesting_grant(&attester, &(7 * ONE_UNIT), &1_000, &0, &3);
    env.ledger().with_mut(|l| l.timestamp = 1_001);
    assert_eq!(client.get_vested_amount(&grant_id), 2 * ONE_UNIT);
    env.ledger().with_mut(|l| l.timestamp = 1_002);
    assert_eq!(client.get_vested_amount(&grant_id), 4 * ONE_UNIT);
    env.ledger().with_mut(|l| l.timestamp = 1_003);
    assert_eq!(client.get_vested_amount(&grant_id), 7 * ONE_UNIT);
}

#[test]
fn claim_vested_pays_vested_but_unclaimed() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    env.ledger().with_mut(|l| l.timestamp = 6_000);

    client.claim_vested(&grant_id);
    assert_eq!(client.get_vesting_grant(&grant_id).unwrap().claimed, 5 * ONE_UNIT);
    assert_eq!(client.get_reserved_vesting(), 5 * ONE_UNIT);
    assert_eq!(client.get_total_paid(), 5 * ONE_UNIT);

    // Nothing new vested: second claim is a typed error.
    assert_eq!(
        client.try_claim_vested(&grant_id),
        Err(Ok(Error::NothingToClaim))
    );

    // Fully vest and claim the remainder.
    env.ledger().with_mut(|l| l.timestamp = 11_000);
    client.claim_vested(&grant_id);
    assert_eq!(client.get_vesting_grant(&grant_id).unwrap().claimed, 10 * ONE_UNIT);
    assert_eq!(client.get_reserved_vesting(), 0);
}

#[test]
fn claim_vested_requires_allowlisted_attester() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    env.ledger().with_mut(|l| l.timestamp = 6_000);
    attester_registry.suspend_attester(&attester_registry.get_admin(), &attester);

    assert_eq!(
        client.try_claim_vested(&grant_id),
        Err(Ok(Error::AttesterNotAllowlisted))
    );
}

#[test]
fn forfeit_vesting_grant_returns_unvested_to_pool() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    env.ledger().with_mut(|l| l.timestamp = 6_000);

    client.forfeit_vesting_grant(&grant_id);
    let grant = client.get_vesting_grant(&grant_id).unwrap();
    assert_eq!(grant.forfeited_at, Some(6_000));
    // Half vested, half returned to the pool.
    assert_eq!(client.get_reserved_vesting(), 5 * ONE_UNIT);

    // The vested half remains claimable.
    client.claim_vested(&grant_id);
    assert_eq!(client.get_vesting_grant(&grant_id).unwrap().claimed, 5 * ONE_UNIT);
    assert_eq!(client.get_reserved_vesting(), 0);
}

#[test]
fn forfeit_vesting_grant_twice_fails() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    client.forfeit_vesting_grant(&grant_id);
    assert_eq!(
        client.try_forfeit_vesting_grant(&grant_id),
        Err(Ok(Error::VestingGrantAlreadyForfeited))
    );
}

#[test]
fn forfeit_vesting_grant_by_non_admin_fails() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    let non_admin = Address::generate(&env);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "forfeit_vesting_grant",
            args: (grant_id,).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    assert!(client.try_forfeit_vesting_grant(&grant_id).is_err());
    assert_eq!(client.get_reserved_vesting(), 10 * ONE_UNIT);
}

#[test]
fn withdraw_cannot_drain_reserved_vesting() {
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);

    let recipient = Address::generate(&env);
    assert_eq!(
        client.try_withdraw(&recipient, &ONE_UNIT),
        Err(Ok(Error::InsufficientPoolBalance))
    );
}

#[test]
fn solvency_holds_with_reserved_vesting() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    env.ledger().with_mut(|l| l.timestamp = 6_000);
    client.claim_vested(&grant_id);

    // Reserved liabilities + paid out never exceed deposits.
    assert_eq!(client.get_total_deposited(), 10 * ONE_UNIT);
    assert_eq!(client.get_total_paid(), 5 * ONE_UNIT);
    assert_eq!(client.get_reserved_vesting(), 5 * ONE_UNIT);
    assert!(
        client.get_total_paid() + client.get_reserved_vesting()
            <= client.get_total_deposited()
    );
}

// ─────────────── Bounded input validation (#681) ───────────────

#[test]
fn approve_work_item_rejects_oversized_metadata() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    let id = BytesN::from_array(&env, &[1u8; 32]);

    // Metadata longer than the documented bound must be rejected.
    let oversized = soroban_sdk::Bytes::from_slice(&env, &[b'a'; 1024]);
    let result = client.try_approve_work_item_with_metadata(&id, &attester, &ONE_UNIT, &oversized);
    assert_eq!(result, Err(Ok(Error::InputTooLong)));
}

#[test]
fn approve_work_item_rejects_invalid_charset_metadata() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    let id = BytesN::from_array(&env, &[1u8; 32]);

    // Non-ASCII bytes are outside the permitted charset.
    let invalid = soroban_sdk::Bytes::from_slice(&env, &[0xff, 0xfe]);
    let result = client.try_approve_work_item_with_metadata(&id, &attester, &ONE_UNIT, &invalid);
    assert_eq!(result, Err(Ok(Error::InvalidInputCharset)));
}

// ─────────────── Payout schedule (#510) ───────────────

/// Configures the payout-rate guard rails used by the schedule tests:
/// a 1-hour notice window and a 100% maximum rate delta.
fn configure_rate_guards(env: &Env, client: &IncentivePoolClient<'static>) {
    use soroban_sdk::testutils::Ledger as _;
    env.ledger().with_mut(|l| l.timestamp = 1_000);
    client.set_min_notice_secs(&SCHEDULE_TIMELOCK_SECS);
    client.set_max_rate_delta_bps(&10_000);
}

#[test]
fn scheduled_approval_uses_timelocked_rate_and_records_version() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    let (work_type, rural) = (1u32, 2u32);
    let id = BytesN::from_array(&env, &[7u8; 32]);

    assert_eq!(
        client.try_approve_scheduled_work_item(&id, &attester, &work_type, &rural),
        Err(Ok(Error::ScheduleEntryNotFound))
    );

    client.propose_payout_rate(&work_type, &rural, &(3 * ONE_UNIT));
    assert_eq!(
        client.try_apply_payout_rate(&work_type, &rural),
        Err(Ok(Error::TimelockNotElapsed))
    );
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    client.approve_scheduled_work_item(&id, &attester, &work_type, &rural);
    assert_eq!(
        client.get_work_item(&id).unwrap().payout_amount,
        3 * ONE_UNIT
    );
    assert_eq!(client.get_work_item_schedule_version(&id), 1);
}

// ─────────────── Payout rate guards (#854) ───────────────

#[test]
fn apply_payout_rate_succeeds_exactly_at_notice_boundary() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);

    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);
}

#[test]
fn apply_payout_rate_one_second_early_fails() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS - 1);

    assert_eq!(
        client.try_apply_payout_rate(&work_type, &rural),
        Err(Ok(Error::TimelockNotElapsed))
    );
}

#[test]
fn apply_payout_rate_at_max_delta_increase_succeeds() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    client.set_max_rate_delta_bps(&5_000); // 50%
    let (work_type, rural) = (1u32, 2u32);

    // 1 unit -> 1.5 units is exactly a 50% increase.
    client.propose_payout_rate(&work_type, &rural, &ONE_UNIT);
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    client.propose_payout_rate(&work_type, &rural, &(ONE_UNIT + ONE_UNIT / 2));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 2);
}

#[test]
fn apply_payout_rate_beyond_max_delta_increase_fails() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    client.set_max_rate_delta_bps(&5_000); // 50%
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &ONE_UNIT);
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    // One unit beyond the 50% ceiling.
    client.propose_payout_rate(&work_type, &rural, &(ONE_UNIT + ONE_UNIT / 2 + 1));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(
        client.try_apply_payout_rate(&work_type, &rural),
        Err(Ok(Error::RateDeltaExceeded))
    );
}

#[test]
fn apply_payout_rate_at_max_delta_decrease_succeeds() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    client.set_max_rate_delta_bps(&5_000); // 50%
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    // 2 units -> 1 unit is exactly a 50% decrease.
    client.propose_payout_rate(&work_type, &rural, &ONE_UNIT);
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 2);
}

#[test]
fn apply_payout_rate_beyond_max_delta_decrease_fails() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    client.set_max_rate_delta_bps(&5_000); // 50%
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    // One unit below the 50% floor.
    client.propose_payout_rate(&work_type, &rural, &(ONE_UNIT - 1));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(
        client.try_apply_payout_rate(&work_type, &rural),
        Err(Ok(Error::RateDeltaExceeded))
    );
}

#[test]
fn apply_payout_rate_cut_to_zero_is_rejected() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    client.set_max_rate_delta_bps(&5_000); // 50%
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &ONE_UNIT);
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    // Cutting the rate to zero is a 100% decrease, beyond the 50% bound.
    client.propose_payout_rate(&work_type, &rural, &0);
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(
        client.try_apply_payout_rate(&work_type, &rural),
        Err(Ok(Error::RateDeltaExceeded))
    );
}

#[test]
fn propose_payout_rate_emits_event_with_effective_time() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    let (work_type, rural) = (1u32, 2u32);
    let now = env.ledger().timestamp();

    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));

    let expected_event = PayoutRateProposed {
        work_type,
        rural,
        rate: 2 * ONE_UNIT,
        effective_at: now + SCHEDULE_TIMELOCK_SECS,
    };
    assert_eq!(
        env.events().all().filter_by_contract(&client.address),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
}

#[test]
fn approved_work_item_keeps_rate_version_after_rate_change() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    configure_rate_guards(&env, &client);
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    let (work_type, rural) = (1u32, 2u32);

    // Version 1: 2 units per attestation.
    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 1);

    let id = BytesN::from_array(&env, &[8u8; 32]);
    client.approve_scheduled_work_item(&id, &attester, &work_type, &rural);
    assert_eq!(client.get_work_item_schedule_version(&id), 1);
    assert_eq!(
        client.get_work_item(&id).unwrap().payout_amount,
        2 * ONE_UNIT
    );

    // Version 2: 3 units per attestation.
    client.propose_payout_rate(&work_type, &rural, &(3 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    assert_eq!(client.apply_payout_rate(&work_type, &rural), 2);

    // The already-approved item still pays at version 1's amount.
    assert_eq!(client.get_work_item_schedule_version(&id), 1);
    assert_eq!(
        client.get_work_item(&id).unwrap().payout_amount,
        2 * ONE_UNIT
    );

    client.fund(&(10 * ONE_UNIT));
    client.claim(&id);
    assert_eq!(client.get_total_paid(), 2 * ONE_UNIT);
}

// ─────────────── Invariant self-diagnostic (#700) ───────────────

/// Runs `f` with the contract's own storage as the current address so tests can
/// corrupt internal state directly (test-only state manipulation).
fn with_contract_storage<R>(env: &Env, contract: &Address, f: impl FnOnce() -> R) -> R {
    env.as_contract(contract, f)
}

fn assert_violation(report: &InvariantReport, expected: InvariantViolation) {
    assert!(
        report.violations.contains(&expected),
        "expected violation {expected:?}, got {:?}",
        report.violations
    );
}

#[test]
fn check_invariants_healthy_pool_reports_no_violations() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(10 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    client.claim(&id);

    let report = client.check_invariants();
    assert!(report.violations.is_empty(), "unexpected: {:?}", report.violations);
    let _ = env;
}

#[test]
fn check_invariants_detects_solvency_breach() {
    let (env, client, _registry, _admin, _approver, token, _ta) = setup();
    client.fund(&(10 * ONE_UNIT));

    // Drain the token balance out from under the pool.
    let token_client = soroban_sdk::token::StellarAssetClient::new(&env, &token);
    token_client.transfer(&client.address, &Address::generate(&env), &(10 * ONE_UNIT));

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::Insolvent);
}

#[test]
fn check_invariants_detects_paid_exceeding_deposited() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    client.fund(&ONE_UNIT);

    with_contract_storage(&env, &client.address, || {
        let paid: i128 = env.storage().instance().get(&DataKey::TotalPaid).unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::TotalPaid, &(paid + 2 * ONE_UNIT));
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::PaidExceedsDeposited);
}

#[test]
fn check_invariants_detects_approved_exceeding_cap() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();

    with_contract_storage(&env, &client.address, || {
        env.storage()
            .instance()
            .set(&DataKey::EpochApproved, &(POOL_CAP + 1));
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::EpochCapExceeded);
}

#[test]
fn check_invariants_detects_schedule_version_regression() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();

    with_contract_storage(&env, &client.address, || {
        env.storage().instance().set(&DataKey::ScheduleVersion, &5u32);
        env.storage().instance().set(&DataKey::LastAppliedVersion, &7u32);
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::ScheduleVersionRegressed);
}

#[test]
fn check_invariants_detects_pause_state_inconsistency() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();

    with_contract_storage(&env, &client.address, || {
        env.storage().instance().set(&DataKey::Paused, &true);
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::PauseStateInconsistent);
}

#[test]
fn check_invariants_detects_role_inconsistency() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();

    with_contract_storage(&env, &client.address, || {
        env.storage().instance().remove(&DataKey::Approver);
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::RoleInconsistent);
}

// ─────────────── Invariant traceability (KI-9 / #869) ───────────────
//
// Each test below names the invariant ID from `audit/invariants.md` that it
// covers. `scripts/check_invariant_traceability.py` fails CI if an invariant
// ID has no test referencing it.

/// INV-IP-01: total paid never exceeds total deposited.
#[test]
fn inv_ip_01_paid_never_exceeds_deposited() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(3 * ONE_UNIT));
    for i in 0..3u8 {
        let id = BytesN::from_array(&env, &[i; 32]);
        client.approve_work_item(&id, &attester, &ONE_UNIT);
        client.claim(&id);
        assert!(client.get_total_paid() <= client.get_total_deposited());
    }
    assert_eq!(client.get_total_paid(), 3 * ONE_UNIT);
    assert_eq!(client.get_total_deposited(), 3 * ONE_UNIT);
}

/// INV-IP-02: the pool's token balance always covers reserved vesting
/// liabilities plus outstanding approved-but-unclaimed payouts.
#[test]
fn inv_ip_02_token_balance_covers_liabilities() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, attester_registry, _admin, _approver, token, _ta) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(10 * ONE_UNIT));
    let grant_id =
        client.create_vesting_grant(&attester, &(4 * ONE_UNIT), &1_000, &1_000, &10_000);
    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);

    env.ledger().with_mut(|l| l.timestamp = 6_000);
    client.claim_vested(&grant_id);

    let token_client = soroban_sdk::token::Client::new(&env, &token);
    let balance = token_client.balance(&client.address);
    assert!(balance >= client.get_reserved_vesting());
    assert!(balance >= client.get_total_deposited() - client.get_total_paid());
}

/// INV-IP-03: a work item can be claimed at most once.
#[test]
fn inv_ip_03_work_item_claimed_at_most_once() {
    let (env, client, attester_registry, _admin, _approver, token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(2 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    client.claim(&id);

    assert_eq!(client.try_claim(&id), Err(Ok(Error::WorkItemAlreadyClaimed)));
    let token_client = soroban_sdk::token::Client::new(&env, &token);
    assert_eq!(token_client.balance(&attester), ONE_UNIT);
    assert_eq!(client.get_total_paid(), ONE_UNIT);
}

/// INV-IP-04: a work item can be approved at most once.
#[test]
fn inv_ip_04_work_item_approved_at_most_once() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);

    assert_eq!(
        client.try_approve_work_item(&id, &attester, &ONE_UNIT),
        Err(Ok(Error::WorkItemAlreadyApproved))
    );
    assert_eq!(client.get_work_item(&id).unwrap().payout_amount, ONE_UNIT);
}

/// INV-IP-05: no single approval may exceed `max_per_claim`.
#[test]
fn inv_ip_05_approval_respects_per_claim_cap() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    let id = BytesN::from_array(&env, &[1u8; 32]);
    assert_eq!(
        client.try_approve_work_item(&id, &attester, &(CLAIM_CAP + 1)),
        Err(Ok(Error::PayoutCapExceeded))
    );
    assert!(!client.is_work_item_approved(&id));

    client.approve_work_item(&id, &attester, &CLAIM_CAP);
    assert_eq!(client.get_work_item(&id).unwrap().payout_amount, CLAIM_CAP);
}

/// INV-IP-06: an attester's cumulative claims never exceed `max_per_attester`.
#[test]
fn inv_ip_06_attester_cumulative_claims_respect_cap() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.set_max_per_claim(&POOL_CAP);
    client.fund(&(2 * POOL_CAP));

    let id1 = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id1, &attester, &POOL_CAP);
    client.claim(&id1);

    let id2 = BytesN::from_array(&env, &[2u8; 32]);
    client.approve_work_item(&id2, &attester, &ONE_UNIT);
    assert_eq!(
        client.try_claim(&id2),
        Err(Ok(Error::AttesterClaimCapExceeded))
    );
    assert_eq!(client.get_attester_total_claimed(&attester), POOL_CAP);
}

/// INV-IP-07: only allowlisted attesters can be approved or paid.
#[test]
fn inv_ip_07_only_allowlisted_attesters_are_paid() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    let id = BytesN::from_array(&env, &[1u8; 32]);

    assert_eq!(
        client.try_approve_work_item(&id, &attester, &ONE_UNIT),
        Err(Ok(Error::AttesterNotAllowlisted))
    );

    attester_registry.add_attester(&attester_registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    attester_registry.suspend_attester(&attester_registry.get_admin(), &attester);

    assert_eq!(
        client.try_claim(&id),
        Err(Ok(Error::AttesterNotAllowlisted))
    );
    assert_eq!(client.get_total_paid(), 0);
}

/// INV-IP-08: while paused, every state-mutating entry point is rejected.
#[test]
fn inv_ip_08_paused_blocks_all_mutations() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(2 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    client.pause();

    let recipient = Address::generate(&env);
    assert_eq!(client.try_fund(&ONE_UNIT), Err(Ok(Error::ContractPaused)));
    assert_eq!(
        client.try_withdraw(&recipient, &ONE_UNIT),
        Err(Ok(Error::ContractPaused))
    );
    assert_eq!(
        client.try_approve_work_item(&BytesN::from_array(&env, &[2u8; 32]), &attester, &ONE_UNIT),
        Err(Ok(Error::ContractPaused))
    );
    assert_eq!(client.try_claim(&id), Err(Ok(Error::ContractPaused)));
}

/// INV-IP-09: reserved vesting is never withdrawable by the admin.
#[test]
fn inv_ip_09_reserved_vesting_is_not_withdrawable() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(10 * ONE_UNIT));
    client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);

    let recipient = Address::generate(&env);
    assert_eq!(
        client.try_withdraw(&recipient, &ONE_UNIT),
        Err(Ok(Error::InsufficientPoolBalance))
    );
    assert_eq!(client.get_reserved_vesting(), 10 * ONE_UNIT);
}

/// INV-IP-10: a vesting grant is forfeitable at most once.
#[test]
fn inv_ip_10_vesting_grant_forfeited_at_most_once() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup_vesting();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(10 * ONE_UNIT));
    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    client.forfeit_vesting_grant(&grant_id);

    assert_eq!(
        client.try_forfeit_vesting_grant(&grant_id),
        Err(Ok(Error::VestingGrantAlreadyForfeited))
    );
    assert_eq!(client.get_reserved_vesting(), 0);
}

/// INV-IP-11: the applied payout schedule version never regresses.
#[test]
fn inv_ip_11_schedule_version_never_regresses() {
    use soroban_sdk::testutils::Ledger as _;
    let (env, client, _registry, _admin, _approver, _token, _ta) = setup();
    let (work_type, rural) = (1u32, 2u32);

    client.propose_payout_rate(&work_type, &rural, &ONE_UNIT);
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    let v1 = client.apply_payout_rate(&work_type, &rural);

    client.propose_payout_rate(&work_type, &rural, &(2 * ONE_UNIT));
    env.ledger()
        .with_mut(|l| l.timestamp += SCHEDULE_TIMELOCK_SECS);
    let v2 = client.apply_payout_rate(&work_type, &rural);

    assert!(v2 > v1);
    assert_eq!(client.get_schedule_version(), v2);
}

/// INV-IP-12: admin transfer requires the pending admin to accept.
#[test]
fn inv_ip_12_admin_transfer_requires_acceptance() {
    let (env, client, _registry, admin, _approver, _token, _ta) = setup();
    let new_admin = Address::generate(&env);

    client.propose_admin(&new_admin);
    // Proposal alone does not move the admin role.
    assert_eq!(client.get_admin(), admin);

    client.accept_admin();
    assert_eq!(client.get_admin(), new_admin);
    assert_eq!(client.try_accept_admin(), Err(Ok(Error::NoPendingTransfer)));
}

/// INV-IP-13: a healthy pool reports no invariant violations.
#[test]
fn inv_ip_13_check_invariants_clean_on_healthy_pool() {
    let (env, client, attester_registry, _admin, _approver, _token, _ta) = setup();
    let attester = Address::generate(&env);
    attester_registry.add_attester(&attester_registry.get_admin(), &attester);

    client.fund(&(10 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    client.claim(&id);

    let report = client.check_invariants();
    assert!(
        report.violations.is_empty(),
        "unexpected violations: {:?}",
        report.violations
    );
}

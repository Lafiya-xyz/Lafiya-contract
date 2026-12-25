//! Targeted tests for the `check_invariants` self-diagnostic (#700),
//! including the epoch-budget invariant under the boundary-effective config
//! rule (#846).

extern crate std;

use super::test::{assert_violation, pool_setup, with_contract_storage};
use super::*;
use lafiya_contract_common::InvariantViolation;
use soroban_sdk::testutils::Ledger as _;
use soroban_sdk::{Address, BytesN};

const ONE_UNIT: i128 = 1_000_000;
const EPOCH_LENGTH: u64 = 1_000_000;
const EPOCH_DELAY: u64 = 48 * 60 * 60;

fn configure_epoch(client: &IncentivePoolClient<'static>, budget: i128) {
    client.propose_epoch_config(&EPOCH_LENGTH, &budget, &false);
    let now = client.env.ledger().timestamp();
    client
        .env
        .ledger()
        .set_timestamp(now.saturating_add(EPOCH_DELAY + 1));
    client.apply_epoch_config();
}

#[test]
fn check_invariants_healthy_pool_reports_no_violations() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    client.fund(&(10 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    client.claim(&id);

    let report = client.check_invariants();
    assert!(
        report.is_ok(),
        "unexpected violations: {:?}",
        report.violations
    );
}

#[test]
fn check_invariants_detects_solvency_breach() {
    let (env, client, _registry, _admin, _approver, token, _ta) = pool_setup();
    client.fund(&(10 * ONE_UNIT));

    // Drain the token balance out from under the pool.
    let token_client = soroban_sdk::token::StellarAssetClient::new(&env, &token);
    token_client.transfer(&client.address, &Address::generate(&env), &(10 * ONE_UNIT));

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::Insolvent);
}

#[test]
fn check_invariants_detects_paid_exceeding_deposited() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    client.fund(&ONE_UNIT);

    with_contract_storage(&env, &client.address, || {
        let paid: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::TotalPaid)
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&DataKey::TotalPaid, &(paid + 2 * ONE_UNIT));
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::PaidExceedsDeposited);
}

#[test]
fn check_invariants_detects_approved_exceeding_cap() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    let budget = 2 * ONE_UNIT;
    configure_epoch(&client, budget);

    // Corrupt the persistent counter for the epoch governed by the applied
    // config so it exceeds the cap in force (#846).
    let now = env.ledger().timestamp();
    let epoch_start = now / EPOCH_LENGTH * EPOCH_LENGTH;
    with_contract_storage(&env, &client.address, || {
        IncentivePool::test_set_epoch_approved(&env, &epoch_start, &(budget + ONE_UNIT));
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::EpochCapExceeded);
}

#[test]
fn check_invariants_detects_schedule_version_regression() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    with_contract_storage(&env, &client.address, || {
        IncentivePool::test_set_schedule_version(&env, 5);
        IncentivePool::test_set_schedule_high_water(&env, 7);
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::ScheduleVersionRegressed);
}

#[test]
fn check_invariants_detects_pause_state_inconsistency() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    with_contract_storage(&env, &client.address, || {
        IncentivePool::test_set_paused(&env, true);
        IncentivePool::test_clear_admin(&env);
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::PauseStateInconsistent);
}

#[test]
fn check_invariants_detects_role_inconsistency() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    with_contract_storage(&env, &client.address, || {
        env.storage().instance().remove(&DataKey::Approver);
    });

    let report = client.check_invariants();
    assert_violation(&report, InvariantViolation::RoleInconsistent);
}

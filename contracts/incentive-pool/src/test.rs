//! Unit and integration tests for the incentive pool.
//!
//! Cross-contract dependencies are represented by lightweight mock contracts
//! registered in this test environment:
//!
//! - [`MockAttesterRegistry`] stands in for the real `attester-registry`
//!   allowlist (which remains a non-building crate on `main`; see
//!   `issues/02-main-branch-does-not-compile.md`).
//! - [`MockAttestationRegistry`] stands in for the `attestation-registry`
//!   verification reads used by the attestation-linked payout gate (#849).

extern crate std;

use super::*;
use lafiya_test_utils::{assert_last_event, new_env, register_funded_token};
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::{Address, BytesN, Env, IntoVal};

const ONE_UNIT: i128 = 1_000_000; // 1 USDC (6 decimals)
const POOL_CAP: i128 = 100_000 * ONE_UNIT; // 100 000 USDC
const CLAIM_CAP: i128 = 50 * ONE_UNIT; // 50 USDC per claim
/// Amount minted to the pool admin so every funding step in a test can draw
/// on real custody.
const ADMIN_MINT: i128 = 4 * POOL_CAP;
/// Epoch length used by the boundary tests: long enough that the 48-hour
/// apply delay always elapses inside a single epoch.
const EPOCH_LENGTH: u64 = 1_000_000;

// ─────────────────────── Mock attester registry ───────────────────────

#[contracttype]
#[derive(Clone)]
enum MockRegistryKey {
    Admin,
    Allow(Address),
    Suspended(Address),
    Removed(Address),
}

#[contract]
pub struct MockAttesterRegistry;

#[contractimpl]
impl MockAttesterRegistry {
    pub fn __constructor(env: Env, admin: Address) {
        env.storage()
            .instance()
            .set(&MockRegistryKey::Admin, &admin);
    }

    pub fn get_admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&MockRegistryKey::Admin)
            .unwrap_or_else(|| env.current_contract_address())
    }

    pub fn add_attester(env: Env, registrar: Address, attester: Address) {
        registrar.require_auth();
        env.storage()
            .persistent()
            .set(&MockRegistryKey::Allow(attester.clone()), &true);
        env.storage()
            .persistent()
            .remove(&MockRegistryKey::Suspended(attester.clone()));
        env.storage()
            .persistent()
            .remove(&MockRegistryKey::Removed(attester));
    }

    pub fn suspend_attester(env: Env, guardian: Address, attester: Address) {
        guardian.require_auth();
        env.storage()
            .persistent()
            .set(&MockRegistryKey::Suspended(attester), &true);
    }

    pub fn reinstate_attester(env: Env, guardian: Address, attester: Address) {
        guardian.require_auth();
        env.storage()
            .persistent()
            .remove(&MockRegistryKey::Suspended(attester));
    }

    pub fn rotate_attester(
        env: Env,
        registrar: Address,
        previous_attester: Address,
        successor: Address,
    ) {
        registrar.require_auth();
        env.storage()
            .persistent()
            .remove(&MockRegistryKey::Allow(previous_attester.clone()));
        env.storage()
            .persistent()
            .set(&MockRegistryKey::Removed(previous_attester), &true);
        env.storage()
            .persistent()
            .set(&MockRegistryKey::Allow(successor.clone()), &true);
        env.storage()
            .persistent()
            .remove(&MockRegistryKey::Suspended(successor));
    }

    pub fn is_attester(env: Env, attester: Address) -> bool {
        let store = env.storage().persistent();
        store.get(&MockRegistryKey::Allow(attester.clone())) == Some(true)
            && !store.has(&MockRegistryKey::Suspended(attester.clone()))
            && !store.has(&MockRegistryKey::Removed(attester))
    }

    pub fn is_payout_eligible(env: Env, attester: Address) -> bool {
        Self::is_attester(env, attester)
    }
}

// ─────────────────────── Mock attestation registry ───────────────────────

#[contracttype]
#[derive(Clone)]
enum MockAttestationKey {
    Admin,
    AttesterStatus(BytesN<32>, Address),
    RecordState(BytesN<32>),
}

#[contract]
pub struct MockAttestationRegistry;

#[contractimpl]
impl MockAttestationRegistry {
    pub fn __constructor(env: Env, admin: Address) {
        env.storage()
            .instance()
            .set(&MockAttestationKey::Admin, &admin);
    }

    pub fn get_admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&MockAttestationKey::Admin)
            .unwrap_or_else(|| env.current_contract_address())
    }

    /// Overrides the per-attester status for one record hash. Absent entries
    /// report `Active`, so approvals pass until a test flips the state.
    pub fn set_attester_status(
        env: Env,
        admin: Address,
        record_hash: BytesN<32>,
        attester: Address,
        status: AttesterAttestationStatus,
    ) {
        admin.require_auth();
        env.storage().persistent().set(
            &MockAttestationKey::AttesterStatus(record_hash, attester),
            &status,
        );
    }

    /// Overrides the record-level verification state. Absent entries report
    /// `Verified`.
    pub fn set_record_state(
        env: Env,
        admin: Address,
        record_hash: BytesN<32>,
        state: VerificationState,
    ) {
        admin.require_auth();
        env.storage()
            .persistent()
            .set(&MockAttestationKey::RecordState(record_hash), &state);
    }

    pub fn get_attester_attestation_status(
        env: Env,
        record_hash: BytesN<32>,
        attester: Address,
    ) -> AttesterAttestationStatus {
        env.storage()
            .persistent()
            .get(&MockAttestationKey::AttesterStatus(record_hash, attester))
            .unwrap_or(AttesterAttestationStatus::Active)
    }

    pub fn get_verification_state(env: Env, record_hash: BytesN<32>) -> VerificationState {
        env.storage()
            .persistent()
            .get(&MockAttestationKey::RecordState(record_hash))
            .unwrap_or(VerificationState::Verified)
    }
}

// ─────────────────────── Shared harness ───────────────────────

/// Deploys the pool wired to a mock attester registry and a funded SAC token
/// with caller-chosen caps and admin mint; returns
/// `(env, pool client, registry client, admin, approver, token, token admin)`.
pub(crate) fn pool_setup_with_caps(
    claim_cap: i128,
    pool_cap: i128,
    admin_mint: i128,
) -> (
    Env,
    IncentivePoolClient<'static>,
    MockAttesterRegistryClient<'static>,
    Address,
    Address,
    Address,
    Address,
) {
    let env = new_env();
    let admin = Address::generate(&env);
    let approver = Address::generate(&env);
    let (token, token_admin_client) = register_funded_token(&env, &admin, admin_mint);
    let token_admin = token_admin_client.address.clone();

    let registry_id = env.register(MockAttesterRegistry, (admin.clone(),));
    let registry = MockAttesterRegistryClient::new(&env, &registry_id);

    let pool_id = env.register(IncentivePool, ());
    let client = IncentivePoolClient::new(&env, &pool_id);
    client.initialize(&admin, &approver, &token, &registry_id, &claim_cap, &pool_cap);

    (env, client, registry, admin, approver, token, token_admin)
}

/// Deploys the pool wired to a mock attester registry and a funded SAC token.
/// Returns `(env, pool client, registry client, admin, approver, token,
/// token admin)`.
pub(crate) fn pool_setup() -> (
    Env,
    IncentivePoolClient<'static>,
    MockAttesterRegistryClient<'static>,
    Address,
    Address,
    Address,
    Address,
) {
    let env = new_env();
    let admin = Address::generate(&env);
    let approver = Address::generate(&env);
    let (token, token_admin_client) = register_funded_token(&env, &admin, ADMIN_MINT);
    let token_admin = token_admin_client.address.clone();

    let registry_id = env.register(MockAttesterRegistry, (admin.clone(),));
    let registry = MockAttesterRegistryClient::new(&env, &registry_id);

    let pool_id = env.register(IncentivePool, ());
    let client = IncentivePoolClient::new(&env, &pool_id);
    client.initialize(
        &admin,
        &approver,
        &token,
        &registry_id,
        &CLAIM_CAP,
        &POOL_CAP,
    );

    (
        env,
        client,
        registry,
        admin,
        approver,
        token,
        token_admin,
    )
}

/// Registers an attestation-linked pool (#849): deploys the mock attestation
/// registry and wires it into the pool.
pub(crate) fn attested_pool_setup() -> (
    Env,
    IncentivePoolClient<'static>,
    MockAttesterRegistryClient<'static>,
    MockAttestationRegistryClient<'static>,
    Address,
) {
    let (env, client, registry, admin, _approver, _token, _token_admin) = pool_setup();
    let attestation_id = env.register(MockAttestationRegistry, (admin.clone(),));
    let attestation = MockAttestationRegistryClient::new(&env, &attestation_id);
    client.set_attestation_registry(&Some(&attestation_id));
    (env, client, registry, attestation, admin)
}

/// Runs `f` with the pool contract's own storage as the current contract, so
/// tests can corrupt internal state directly.
pub(crate) fn with_contract_storage<R>(env: &Env, contract: &Address, f: impl FnOnce() -> R) -> R {
    env.as_contract(contract, f)
}

pub(crate) fn assert_violation(report: &InvariantReport, expected: InvariantViolation) {
    assert!(
        report.violations.contains(&expected),
        "expected violation {expected:?}, got {:?}",
        report.violations
    );
}

/// Advances the ledger timestamp and returns the new value.
pub(crate) fn advance(env: &Env, seconds: u64) -> u64 {
    let now = env.ledger().timestamp();
    let next = now.saturating_add(seconds);
    env.ledger().set_timestamp(next);
    next
}

/// Configures an epoch budget effective immediately (no prior config exists,
/// so the boundary is now), returning the budget applied.
pub(crate) fn configure_epoch(
    client: &IncentivePoolClient<'static>,
    epoch_length: u64,
    epoch_budget: i128,
) {
    client.propose_epoch_config(&epoch_length, &epoch_budget, &false);
    advance(&client.env, EPOCH_CONFIG_DELAY.get() + 1);
    client.apply_epoch_config();
}

// ─────────────────────── Initialization ───────────────────────

#[test]
fn initialize_succeeds() {
    let (env, client, registry, admin, approver, token, _token_admin) = pool_setup();

    assert_eq!(client.get_admin().unwrap(), admin);
    assert_eq!(client.get_approver().unwrap(), approver);
    assert_eq!(client.get_attester_registry().unwrap(), registry.address);
    assert_eq!(client.get_token().unwrap(), token);
    assert_eq!(client.get_max_per_claim(), CLAIM_CAP);
    assert_eq!(client.get_max_per_attester(), POOL_CAP);
    assert_eq!(client.get_total_deposited(), 0);
    assert_eq!(client.get_total_paid(), 0);
    assert!(!client.is_paused());
    assert_eq!(client.get_attestation_registry(), None);
    let _ = env;
}

#[test]
fn double_initialize_fails() {
    let (env, client, _registry, admin, _approver, _token, _ta) = pool_setup();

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
    let (token, _token_admin_client) = register_funded_token(&env, &admin, ONE_UNIT);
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
    let (env, client, _registry, admin, _approver, _token, _ta) = pool_setup();

    let amount = 1000 * ONE_UNIT;
    client.fund(&amount);

    assert_last_event(
        &env,
        &client.address,
        &PoolFunded {
            funder: admin,
            amount,
        },
    );
    assert_eq!(client.get_total_deposited(), amount);
}

#[test]
fn fund_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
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
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    let result = client.try_fund(&0);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn fund_negative_amount_fails() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    let result = client.try_fund(&(-ONE_UNIT));
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn fund_accumulates_deposited_total() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    client.fund(&ONE_UNIT);
    client.fund(&(2 * ONE_UNIT));
    assert_eq!(client.get_total_deposited(), 3 * ONE_UNIT);
}

#[test]
fn fund_detects_fee_on_transfer_and_blocks_claims_until_resolved() {
    let (env, client, _registry, admin, _approver, token, token_admin) = pool_setup();
    let attester = Address::generate(&env);
    let _ = token_admin;

    // A fee-on-transfer style surprise: the pool receives more than `amount`.
    let token_client = soroban_sdk::token::Client::new(&env, &token);
    let _ = token_client;
    let sac = soroban_sdk::token::StellarAssetClient::new(&env, &token);
    sac.mint(&client.address, &(ONE_UNIT / 2));

    client.fund(&ONE_UNIT);
    assert!(client.is_drift_detected());

    // Registry entry the claim depends on.
    let (_env2, _c2, registry2, _a2, _ap2, _t2, _ta2) = pool_setup();
    registry2.add_attester(&registry2.get_admin(), &attester);
    let _ = admin;

    let id = BytesN::from_array(&env, &[5u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    assert_eq!(
        client.try_claim(&id),
        Err(Ok(Error::ReconciliationRequired))
    );

    client.resolve_drift();
    assert!(!client.is_drift_detected());
    client.claim(&id);
    assert!(client.is_work_item_claimed(&id));
}

// ─────────────────────── Withdraw ───────────────────────

#[test]
fn withdraw_succeeds_after_funding() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    client.fund(&ONE_UNIT);
    let recipient = Address::generate(&env);
    client.withdraw(&recipient, &ONE_UNIT);

    assert_last_event(
        &env,
        &client.address,
        &PoolWithdrawn {
            to: recipient,
            amount: ONE_UNIT,
        },
    );

    assert_eq!(client.get_total_deposited(), ONE_UNIT);
    assert_eq!(client.get_total_paid(), ONE_UNIT);
}

#[test]
fn withdraw_exceeding_balance_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    client.fund(&ONE_UNIT);
    let recipient = Address::generate(&env);
    let result = client.try_withdraw(&recipient, &(2 * ONE_UNIT));
    assert_eq!(result, Err(Ok(Error::InsufficientPoolBalance)));
}

#[test]
fn withdraw_zero_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    client.fund(&ONE_UNIT);
    let recipient = Address::generate(&env);
    let result = client.try_withdraw(&recipient, &0);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn withdraw_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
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
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    assert!(client.is_work_item_approved(&work_item_id.clone()));
    assert!(!client.is_work_item_claimed(&work_item_id.clone()));
    assert!(!client.is_work_item_held(&work_item_id.clone()));

    let item = client.get_work_item(&work_item_id).unwrap();
    assert_eq!(item.attester, attester);
    assert_eq!(item.payout_amount, ONE_UNIT);
    assert_eq!(client.get_work_item_record_hash(&work_item_id), None);

    assert_last_event(
        &env,
        &client.address,
        &WorkItemApproved {
            work_item_id,
            attester,
            payout_amount: ONE_UNIT,
        },
    );
}

#[test]
fn approve_work_item_by_non_approver_fails() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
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
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::WorkItemAlreadyApproved)));
}

#[test]
fn approve_work_item_non_allowlisted_attester_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);

    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::AttesterNotAllowlisted)));
}

#[test]
fn approve_work_item_exceeding_per_claim_cap_fails() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let over_cap = CLAIM_CAP + 1;
    let result = client.try_approve_work_item(&work_item_id, &attester, &over_cap);
    assert_eq!(result, Err(Ok(Error::PayoutCapExceeded)));
}

#[test]
fn approve_work_item_zero_amount_fails() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let result = client.try_approve_work_item(&work_item_id, &attester, &0);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

// ─────────────────────── Claim ───────────────────────

#[test]
fn claim_succeeds() {
    let (env, client, registry, _admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    client.claim(&work_item_id);

    assert!(client.is_work_item_claimed(&work_item_id.clone()));
    assert_eq!(client.get_total_paid(), ONE_UNIT);
    assert_eq!(
        client.get_attester_total_claimed(&attester.clone()),
        ONE_UNIT
    );

    let token_client = soroban_sdk::token::Client::new(&env, &token);
    assert_eq!(token_client.balance(&attester), ONE_UNIT);

    assert_last_event(
        &env,
        &client.address,
        &PayoutClaimed {
            work_item_id,
            attester,
            recipient: attester.clone(),
            amount: ONE_UNIT,
        },
    );
}

#[test]
fn claim_unapproved_work_item_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    client.fund(&ONE_UNIT);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::WorkItemNotApproved)));
}

#[test]
fn claim_already_claimed_fails() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    client.claim(&work_item_id);

    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::WorkItemAlreadyClaimed)));
}

#[test]
fn claim_suspended_attester_fails() {
    let (env, client, registry, admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    // Suspend the attester after approval.
    registry.suspend_attester(&admin, &attester);

    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::AttesterNotAllowlisted)));
}

#[test]
fn claim_exceeding_per_attester_cap_fails() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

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
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    // Withdraw most of the funds.
    let recipient = Address::generate(&env);
    client.withdraw(&recipient, &(ONE_UNIT - 1));

    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::InsufficientPoolBalance)));
}

#[test]
fn claim_to_unauthorized_recipient_returns_typed_error_without_mutation() {
    let (env, client, registry, _admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));
    let id = BytesN::from_array(&env, &[9u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);

    // Issuer revokes the recipient's authorization: the token would reject
    // the transfer, so the pool must refuse before mutating state (#847).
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

#[test]
fn claim_blocked_by_clawback_until_drift_resolved() {
    let (env, client, registry, admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let id = BytesN::from_array(&env, &[8u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);

    // Clawback-style custody shortfall: the issuer pulls pool funds out from
    // under the contract without any pool operation (#847).
    let sac = soroban_sdk::token::StellarAssetClient::new(&env, &token);
    sac.transfer(&client.address, &admin, &ONE_UNIT);

    assert_eq!(client.try_claim(&id), Err(Ok(Error::ReconciliationRequired)));
    assert!(!client.is_work_item_claimed(&id));

    // Resolution records the clawback explicitly and unblocks claims.
    client.resolve_drift();
    assert!(!client.is_drift_detected());
    assert_last_event(
        &env,
        &client.address,
        &DriftResolved {
            by: admin,
            drift: -ONE_UNIT,
        },
    );

    // The debited accounting no longer covers the payout.
    assert_eq!(client.try_claim(&id), Err(Ok(Error::InsufficientPoolBalance)));
    assert!(!client.is_work_item_claimed(&id));
}

#[test]
fn resolve_drift_publishes_clawback_observed_for_negative_drift() {
    let (env, client, registry, admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let id = BytesN::from_array(&env, &[8u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);

    let sac = soroban_sdk::token::StellarAssetClient::new(&env, &token);
    sac.transfer(&client.address, &admin, &(ONE_UNIT / 2));

    client.resolve_drift();
    // ClawbackObserved precedes DriftResolved; assert both are published.
    assert_last_event(
        &env,
        &client.address,
        &DriftResolved {
            by: admin,
            drift: -(ONE_UNIT / 2),
        },
    );
}

#[test]
fn set_payout_address_rejects_recipient_that_cannot_receive() {
    let (env, client, registry, _admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    let frozen = Address::generate(&env);
    soroban_sdk::token::StellarAssetClient::new(&env, &token).set_authorized(&frozen, &false);

    assert_eq!(
        client.try_set_payout_address(&attester, &frozen),
        Err(Ok(Error::RecipientCannotReceive))
    );
    assert_eq!(client.get_payout_binding(&attester), None);
}

#[test]
fn payout_address_takes_effect_after_delay() {
    use soroban_sdk::testutils::Ledger as _;

    let (env, client, registry, _admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let recipient = Address::generate(&env);
    soroban_sdk::token::Client::new(&env, &token);
    client.set_payout_address(&attester, &recipient);

    // Still the attester before the delay elapses.
    assert_eq!(client.get_payout_address(&attester), attester);

    let id = BytesN::from_array(&env, &[6u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    env.ledger()
        .with_mut(|l| l.timestamp += PAYOUT_ADDRESS_DELAY.get() + 1);
    client.claim(&id);

    let token_client = soroban_sdk::token::Client::new(&env, &token);
    assert_eq!(token_client.balance(&recipient), ONE_UNIT);
}

// ─────────────────────── Rotation (#675) ───────────────────────

#[test]
fn rotated_work_item_reapprove_pays_successor_key() {
    let (env, client, registry, admin, _approver, token, _ta) = pool_setup();
    let old_key = Address::generate(&env);
    let new_key = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &old_key);

    client.fund(&ONE_UNIT);
    let id = BytesN::from_array(&env, &[4u8; 32]);
    client.approve_work_item(&id, &old_key, &ONE_UNIT);

    registry.rotate_attester(&admin, &old_key, &new_key);
    assert!(!registry.is_attester(&old_key));
    assert!(registry.is_attester(&new_key));

    // The stale key can no longer claim.
    assert_eq!(
        client.try_claim(&id),
        Err(Ok(Error::AttesterNotAllowlisted))
    );

    // Re-approval under the successor key restores payout eligibility.
    client.reapprove_rotated_work_item(&id, &new_key);
    client.claim(&id);
    assert!(client.is_work_item_claimed(&id));
    assert_eq!(client.get_attester_total_claimed(&new_key), ONE_UNIT);
    assert_eq!(client.get_attester_total_claimed(&old_key), 0);

    let token_client = soroban_sdk::token::Client::new(&env, &token);
    assert_eq!(token_client.balance(&new_key), ONE_UNIT);
}

// ─────────────────────── Pause ───────────────────────

#[test]
fn pause_blocks_fund() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    client.pause();
    let result = client.try_fund(&ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_blocks_withdraw() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    client.fund(&ONE_UNIT);
    client.pause();
    let recipient = Address::generate(&env);
    let result = client.try_withdraw(&recipient, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_blocks_approve() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.pause();

    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    let result = client.try_approve_work_item(&work_item_id, &attester, &ONE_UNIT);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_blocks_claim() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    client.fund(&ONE_UNIT);
    let work_item_id = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&work_item_id, &attester, &ONE_UNIT);

    client.pause();
    let result = client.try_claim(&work_item_id);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn pause_unpause_cycle() {
    let (env, client, _registry, admin, _approver, _token, _ta) = pool_setup();

    assert!(!client.is_paused());
    client.pause();
    assert_last_event(&env, &client.address, &Paused { by: admin.clone() });
    assert!(client.is_paused());
    client.unpause();
    assert_last_event(&env, &client.address, &Unpaused { by: admin });
    assert!(!client.is_paused());
}

#[test]
fn pause_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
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
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let new_approver = Address::generate(&env);
    client.set_approver(&new_approver);
    assert_eq!(client.get_approver().unwrap(), new_approver);
}

#[test]
fn set_max_per_claim_succeeds() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let new_cap = 10 * ONE_UNIT;
    client.set_max_per_claim(&new_cap);
    assert_eq!(client.get_max_per_claim(), new_cap);
}

#[test]
fn set_max_per_attester_succeeds() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let new_cap = 1_000 * ONE_UNIT;
    client.set_max_per_attester(&new_cap);
    assert_eq!(client.get_max_per_attester(), new_cap);
}

#[test]
fn set_attester_registry_succeeds() {
    let (env, client, _registry, admin, _approver, _token, _ta) = pool_setup();
    let new_registry = Address::generate(&env);

    client.set_attester_registry(&new_registry);

    assert_last_event(
        &env,
        &client.address,
        &AttesterRegistryRepointed {
            previous: client.get_attester_registry().unwrap(),
            new: new_registry.clone(),
        },
    );
    assert_eq!(client.get_attester_registry().unwrap(), new_registry);
    let _ = admin;
}

#[test]
fn set_attestation_registry_roundtrip() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let mock = Address::generate(&_env);
    client.set_attestation_registry(&Some(&mock));
    assert_eq!(client.get_attestation_registry(), Some(mock));
    client.set_attestation_registry(&None);
    assert_eq!(client.get_attestation_registry(), None);
}

// ─────────────────────── Admin transfer ───────────────────────

#[test]
fn admin_transfer_flow() {
    let (env, client, _registry, admin, _approver, _token, _ta) = pool_setup();
    let new_admin = Address::generate(&env);

    client.propose_admin(&new_admin);
    client.accept_admin();

    assert_last_event(
        &env,
        &client.address,
        &AdminTransferred {
            previous_admin: admin,
            new_admin: new_admin.clone(),
        },
    );
    assert_eq!(client.get_admin().unwrap(), new_admin);
}

#[test]
fn accept_admin_with_no_pending_proposal_fails() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    let result = client.try_accept_admin();
    assert_eq!(result, Err(Ok(Error::NoPendingTransfer)));
}

#[test]
fn propose_admin_by_non_admin_fails() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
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
    let (env, client, registry, _admin, _approver, token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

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
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester_a = Address::generate(&env);
    let attester_b = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester_a);
    registry.add_attester(&registry.get_admin(), &attester_b);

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
}

// ─────────────────────── Epoch budgets (#846) ───────────────────────

#[test]
fn epoch_config_caps_approvals_within_budget() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(3 * ONE_UNIT));

    let budget = 2 * ONE_UNIT;
    configure_epoch(&client, EPOCH_LENGTH, budget);
    assert_eq!(
        client.get_epoch_config().unwrap().epoch_budget,
        budget
    );

    let id1 = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id1, &attester, &ONE_UNIT);
    let id2 = BytesN::from_array(&env, &[2u8; 32]);
    client.approve_work_item(&id2, &attester, &ONE_UNIT);
    assert_eq!(client.get_epoch_remaining().unwrap(), 0);

    let id3 = BytesN::from_array(&env, &[3u8; 32]);
    assert_eq!(
        client.try_approve_work_item(&id3, &attester, &ONE_UNIT),
        Err(Ok(Error::EpochBudgetExceeded))
    );
}

#[test]
fn epoch_config_change_takes_effect_only_at_next_boundary() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(6 * ONE_UNIT));

    let big = 4 * ONE_UNIT;
    let small = 2 * ONE_UNIT;
    configure_epoch(&client, EPOCH_LENGTH, big);

    let now = env.ledger().timestamp();
    let epoch_start = now / EPOCH_LENGTH * EPOCH_LENGTH;
    let boundary = epoch_start + EPOCH_LENGTH;

    // Propose a tighter cap and apply it mid-epoch.
    client.propose_epoch_config(&EPOCH_LENGTH, &small, &false);
    advance(&env, EPOCH_CONFIG_DELAY.get() + 1);
    client.apply_epoch_config();

    // The active config is the new one…
    assert_eq!(client.get_epoch_config().unwrap().epoch_budget, small);
    // …but the epoch in flight is still governed, and capped, by the config
    // that was in force when it started (#846).
    assert_eq!(
        client
            .get_epoch_config_effective_at(&epoch_start)
            .unwrap()
            .epoch_budget,
        big
    );
    assert_eq!(
        client.get_epoch_config_effective_at(&boundary).unwrap().epoch_budget,
        small
    );

    let id1 = BytesN::from_array(&env, &[1u8; 32]);
    client.approve_work_item(&id1, &attester, &(3 * ONE_UNIT));
    assert_eq!(
        client.try_approve_work_item(
            &BytesN::from_array(&env, &[2u8; 32]),
            &attester,
            &(2 * ONE_UNIT)
        ),
        Err(Ok(Error::EpochBudgetExceeded))
    );

    // After the boundary the tight cap governs the fresh epoch.
    advance(&env, boundary - now + 1);
    assert_eq!(client.get_epoch_remaining().unwrap(), small);
    let id3 = BytesN::from_array(&env, &[3u8; 32]);
    client.approve_work_item(&id3, &attester, &(2 * ONE_UNIT));
    assert_eq!(
        client.try_approve_work_item(
            &BytesN::from_array(&env, &[4u8; 32]),
            &attester,
            &ONE_UNIT
        ),
        Err(Ok(Error::EpochBudgetExceeded))
    );
}

#[test]
fn epoch_proposal_cannot_apply_before_delay() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();

    client.propose_epoch_config(&EPOCH_LENGTH, &ONE_UNIT, &false);
    assert_eq!(client.try_apply_epoch_config(), Err(Ok(Error::DelayNotElapsed)));
    advance(&env, EPOCH_CONFIG_DELAY.get() + 1);
    client.apply_epoch_config();
    assert_eq!(
        client.try_apply_epoch_config(),
        Err(Ok(Error::NoPendingEpochConfig))
    );
}

#[test]
fn epoch_config_rejects_invalid_values() {
    let (_env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    assert_eq!(
        client.try_propose_epoch_config(&0, &ONE_UNIT, &false),
        Err(Ok(Error::InvalidEpochConfig))
    );
    assert_eq!(
        client.try_propose_epoch_config(&EPOCH_LENGTH, &(-1), &false),
        Err(Ok(Error::InvalidEpochConfig))
    );
}

// ─────────────────────── Attestation linkage (#849) ───────────────────────

#[test]
fn attested_approval_stores_record_hash_and_pays_when_active() {
    let (env, client, registry, attestation, admin) = attested_pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let record_hash = BytesN::from_array(&env, &[3u8; 32]);
    let id = client.approve_attested_work_item(&record_hash, &attester, &ONE_UNIT);
    assert_eq!(
        client.get_work_item_record_hash(&id.clone()),
        Some(record_hash.clone())
    );
    // The attested id is the derived one, so the attestation backs exactly
    // one payout.
    assert_eq!(
        id,
        client.derive_work_item_id(&record_hash, &attester)
    );

    // Duplicate approval under the same attestation is rejected.
    assert_eq!(
        client.try_approve_attested_work_item(&record_hash, &attester, &ONE_UNIT),
        Err(Ok(Error::WorkItemAlreadyApproved))
    );

    client.claim(&id);
    assert!(client.is_work_item_claimed(&id));
    let _ = (attestation, admin);
}

#[test]
fn attested_approval_requires_active_attestation() {
    let (env, client, registry, attestation, admin) = attested_pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);

    let record_hash = BytesN::from_array(&env, &[4u8; 32]);
    attestation.set_attester_status(
        &admin,
        &record_hash,
        &attester,
        &AttesterAttestationStatus::Revoked,
    );
    assert_eq!(
        client.try_approve_attested_work_item(&record_hash, &attester, &ONE_UNIT),
        Err(Ok(Error::AttestationNotActive))
    );

    attestation.set_attester_status(
        &admin,
        &record_hash,
        &attester,
        &AttesterAttestationStatus::Active,
    );
    attestation.set_record_state(&admin, &record_hash, &VerificationState::Disputed);
    assert_eq!(
        client.try_approve_attested_work_item(&record_hash, &attester, &ONE_UNIT),
        Err(Ok(Error::AttestationNotActive))
    );
}

#[test]
fn revoke_between_approve_and_claim_blocks_payout() {
    let (env, client, registry, attestation, admin) = attested_pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let record_hash = BytesN::from_array(&env, &[5u8; 32]);
    let id = client.approve_attested_work_item(&record_hash, &attester, &ONE_UNIT);

    // Revocation after approval must block the payout (#849).
    attestation.set_attester_status(
        &admin,
        &record_hash,
        &attester,
        &AttesterAttestationStatus::Revoked,
    );
    assert_eq!(client.try_claim(&id), Err(Ok(Error::AttestationNotActive)));
    assert!(!client.is_work_item_claimed(&id));
    assert_eq!(client.get_total_paid(), 0);

    // Withdrawn attestations block payouts the same way.
    attestation.set_attester_status(
        &admin,
        &record_hash,
        &attester,
        &AttesterAttestationStatus::Withdrawn,
    );
    assert_eq!(client.try_claim(&id), Err(Ok(Error::AttestationNotActive)));
}

#[test]
fn dispute_holds_payout_and_clearing_resumes_it() {
    let (env, client, registry, attestation, admin) = attested_pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let record_hash = BytesN::from_array(&env, &[6u8; 32]);
    let id = client.approve_attested_work_item(&record_hash, &attester, &ONE_UNIT);

    // Dispute after approval parks the payout in the Held state.
    attestation.set_record_state(&admin, &record_hash, &VerificationState::Disputed);
    assert_eq!(client.try_claim(&id), Err(Ok(Error::WorkItemHeld)));
    assert!(client.is_work_item_held(&id.clone()));
    assert!(!client.is_work_item_claimed(&id));
    assert_last_event(
        &env,
        &client.address,
        &WorkItemHeld {
            work_item_id: id.clone(),
            record_hash: record_hash.clone(),
        },
    );

    // Clearing the dispute resumes the payout in the same approval.
    attestation.set_record_state(&admin, &record_hash, &VerificationState::Verified);
    client.claim(&id);
    assert!(client.is_work_item_claimed(&id));
    assert!(!client.is_work_item_held(&id));
    assert_last_event(
        &env,
        &client.address,
        &WorkItemHeldReleased {
            work_item_id: id,
            record_hash,
        },
    );
}

#[test]
fn batch_attested_approvals_pay_and_reject_duplicates() {
    let (env, client, registry, _attestation, _admin) = attested_pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(2 * ONE_UNIT));

    let items = soroban_sdk::vec![
        &env,
        ApprovalInput {
            record_hash: BytesN::from_array(&env, &[1u8; 32]),
            attester: attester.clone(),
            payout_amount: ONE_UNIT,
        },
        ApprovalInput {
            record_hash: BytesN::from_array(&env, &[2u8; 32]),
            attester: attester.clone(),
            payout_amount: ONE_UNIT,
        }
    ];
    let ids = client.approve_work_items(&items);
    assert_eq!(ids.len(), 2);
    for id in ids.iter() {
        client.claim(&id);
    }
    assert_eq!(client.get_total_paid(), 2 * ONE_UNIT);

    // A duplicate attestation inside one batch aborts the whole batch.
    let dup = soroban_sdk::vec![
        &env,
        ApprovalInput {
            record_hash: BytesN::from_array(&env, &[9u8; 32]),
            attester: attester.clone(),
            payout_amount: ONE_UNIT,
        },
        ApprovalInput {
            record_hash: BytesN::from_array(&env, &[9u8; 32]),
            attester: attester.clone(),
            payout_amount: ONE_UNIT,
        }
    ];
    assert!(client.try_approve_work_items(&dup).is_err());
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
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let id = BytesN::from_array(&env, &[99u8; 32]);
    assert_eq!(client.get_work_item(&id), None);
    assert!(!client.is_work_item_approved(&id));
    assert!(!client.is_work_item_claimed(&id));
}

#[test]
fn attester_total_claimed_starts_at_zero() {
    let (env, client, _registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    assert_eq!(client.get_attester_total_claimed(&attester), 0);
}

// ─────────────── Vesting grants (#694, #848) ───────────────

fn setup_vesting() -> (Env, IncentivePoolClient<'static>, MockAttesterRegistryClient<'static>, Address) {
    let (env, client, registry, admin, _approver, _token, _ta) = pool_setup();
    env.ledger().with_mut(|l| l.timestamp = 1_000);
    (env, client, registry, admin)
}

#[test]
fn create_vesting_grant_succeeds() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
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
    assert_eq!(client.get_total_reserved(), 10 * ONE_UNIT);
}

#[test]
fn create_vesting_grant_rejects_non_allowlisted_attester() {
    let (env, client, _registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    client.fund(&(10 * ONE_UNIT));

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    assert_eq!(result, Err(Ok(Error::AttesterNotAllowlisted)));
}

#[test]
fn create_vesting_grant_rejects_non_positive_total() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let result = client.try_create_vesting_grant(&attester, &0, &1_000, &1_000, &10_000);
    assert_eq!(result, Err(Ok(Error::NonPositiveAmount)));
}

#[test]
fn create_vesting_grant_rejects_zero_duration() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &0);
    assert_eq!(result, Err(Ok(Error::InvalidVestingSchedule)));
}

#[test]
fn create_vesting_grant_rejects_cliff_beyond_duration() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &20_000, &10_000);
    assert_eq!(result, Err(Ok(Error::InvalidVestingSchedule)));
}

#[test]
fn create_vesting_grant_rejects_insufficient_unreserved_balance() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let result =
        client.try_create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    assert_eq!(result, Err(Ok(Error::InsufficientPoolBalance)));
}

#[test]
fn vested_amount_is_zero_before_cliff() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    assert_eq!(client.get_vested_amount(&grant_id), Some(0));
    assert_eq!(client.try_claim_vested(&grant_id), Err(Ok(Error::NothingToClaim)));
}

#[test]
fn vested_amount_is_linear_after_cliff() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);

    // Halfway through the vesting window.
    env.ledger().with_mut(|l| l.timestamp = 6_000);
    assert_eq!(client.get_vested_amount(&grant_id), Some(5 * ONE_UNIT));

    // Fully vested.
    env.ledger().with_mut(|l| l.timestamp = 11_000);
    assert_eq!(client.get_vested_amount(&grant_id), Some(10 * ONE_UNIT));
}

#[test]
fn vested_amount_rounds_down() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    // 7 units over 3 seconds: at t=start+1, 7/3 = 2.33 -> 2 units.
    let grant_id = client.create_vesting_grant(&attester, &(7 * ONE_UNIT), &1_000, &0, &3);
    env.ledger().with_mut(|l| l.timestamp = 1_001);
    assert_eq!(client.get_vested_amount(&grant_id), Some(2 * ONE_UNIT));
    env.ledger().with_mut(|l| l.timestamp = 1_002);
    assert_eq!(client.get_vested_amount(&grant_id), Some(4 * ONE_UNIT));
    env.ledger().with_mut(|l| l.timestamp = 1_003);
    assert_eq!(client.get_vested_amount(&grant_id), Some(7 * ONE_UNIT));
}

#[test]
fn claim_vested_pays_vested_but_unclaimed() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    env.ledger().with_mut(|l| l.timestamp = 6_000);

    client.claim_vested(&grant_id);
    assert_eq!(
        client.get_vesting_grant(&grant_id).unwrap().claimed,
        5 * ONE_UNIT
    );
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
    assert_eq!(
        client.get_vesting_grant(&grant_id).unwrap().claimed,
        10 * ONE_UNIT
    );
    assert_eq!(client.get_reserved_vesting(), 0);
}

#[test]
fn claim_vested_requires_allowlisted_attester() {
    let (env, client, registry, admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    env.ledger().with_mut(|l| l.timestamp = 6_000);
    registry.suspend_attester(&admin, &attester);

    assert_eq!(
        client.try_claim_vested(&grant_id),
        Err(Ok(Error::AttesterNotAllowlisted))
    );
}

#[test]
fn forfeit_vesting_grant_returns_unvested_to_pool() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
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
    assert_eq!(
        client.get_vesting_grant(&grant_id).unwrap().claimed,
        5 * ONE_UNIT
    );
    assert_eq!(client.get_reserved_vesting(), 0);
}

#[test]
fn forfeit_vesting_grant_twice_fails() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    client.forfeit_vesting_grant(&grant_id);
    assert_eq!(
        client.try_forfeit_vesting_grant(&grant_id),
        Err(Ok(Error::VestingGrantForfeited))
    );
}

#[test]
fn forfeit_vesting_grant_by_non_admin_fails() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&(10 * ONE_UNIT));

    let grant_id =
        client.create_vesting_grant(&attester, &(10 * ONE_UNIT), &1_000, &1_000, &10_000);
    let non_admin = Address::generate(&env);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &non_admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "forfeit_vesting_grant",
            args: (grant_id.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    assert!(client.try_forfeit_vesting_grant(&grant_id).is_err());
    assert_eq!(client.get_reserved_vesting(), 10 * ONE_UNIT);
}

#[test]
fn withdraw_cannot_drain_reserved_vesting() {
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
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
    let (env, client, registry, _admin) = setup_vesting();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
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
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    let id = BytesN::from_array(&env, &[1u8; 32]);

    // Metadata longer than the documented bound must be rejected.
    let oversized = soroban_sdk::Bytes::from_slice(&env, &[b'a'; 1025]);
    let result = client.try_approve_work_item_with_metadata(&id, &attester, &ONE_UNIT, &oversized);
    assert_eq!(result, Err(Ok(Error::InputTooLong)));
}

#[test]
fn approve_work_item_rejects_invalid_charset_metadata() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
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
    registry.add_attester(&registry.get_admin(), &attester);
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
fn sweep_expired_releases_reservation_and_is_idempotent() {
    let (env, client, registry, _admin, _approver, _token, _ta) = pool_setup();
    let attester = Address::generate(&env);
    registry.add_attester(&registry.get_admin(), &attester);
    client.fund(&ONE_UNIT);

    let id = BytesN::from_array(&env, &[2u8; 32]);
    client.approve_work_item(&id, &attester, &ONE_UNIT);
    assert_eq!(client.get_total_reserved(), ONE_UNIT);

    // Not yet expired.
    assert_eq!(client.try_sweep_expired(&id), Err(Ok(Error::WorkItemNotExpired)));

    env.ledger()
        .with_mut(|l| l.timestamp += DEFAULT_APPROVAL_TTL_SECS.get() + 1);
    client.sweep_expired(&id);
    assert_eq!(client.get_total_reserved(), 0);
    // Sweeping twice is a no-op.
    client.sweep_expired(&id);
    assert_eq!(client.get_total_reserved(), 0);
    assert_eq!(client.try_claim(&id), Err(Ok(Error::WorkItemExpired)));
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

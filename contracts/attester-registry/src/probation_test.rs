//! Promotion criteria and cost of `try_promote` (#829).

extern crate std;

use super::*;
use soroban_sdk::testutils::{Address as _, Ledger as _};

const WEEK: u64 = 7 * 24 * 60 * 60;

/// An attester on probation with `counters` and enough tenure, under a policy
/// that tolerates any number of disputes and revocations.
fn setup(counters: ProbationCounters) -> (Env, AttesterRegistryClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(AttesterRegistry, (admin.clone(),));
    let client = AttesterRegistryClient::new(&env, &id);
    client.grant_role(&Role::Registrar, &admin);
    client.set_probation_config(&(2 * WEEK), &0, &0, &false);
    client.set_probation_policy(&10, &WEEK, &u32::MAX, &u32::MAX);
    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    env.as_contract(&id, || {
        env.storage()
            .persistent()
            .set(&DataKey::ProbationCounters(attester.clone()), &counters);
    });
    env.ledger().set_timestamp(WEEK);
    (env, client, attester)
}

fn counters(n: u32) -> ProbationCounters {
    ProbationCounters {
        attestations: n,
        upheld_disputes: n,
        revocations: n,
    }
}

/// (instructions, entries read, entries written) of one successful promotion.
fn promotion_cost(n: u32) -> (i64, u32, u32) {
    let (env, client, attester) = setup(counters(n));
    client.try_promote(&attester);
    let used = env.cost_estimate().resources();
    assert_eq!(
        client.get_probation_state(&attester),
        ProbationState::Standard
    );
    (
        used.instructions,
        used.memory_read_entries + used.disk_read_entries,
        used.write_entries,
    )
}

#[test]
fn try_promote_cost_does_not_depend_on_history_length() {
    let (base, reads, writes) = promotion_cost(10);
    for n in [1_000, 1_000_000, u32::MAX] {
        let (instructions, r, w) = promotion_cost(n);
        std::println!("counters={n}: {instructions} instructions (base {base})");
        assert_eq!((r, w), (reads, writes));
        // Only address-dependent map ordering may vary; allow 2% for it.
        assert!((instructions - base).abs() * 50 <= base);
    }
}

#[test]
fn counters_saturate_so_a_busy_attester_can_still_be_promoted() {
    let (env, client, attester) = setup(counters(u32::MAX));
    let registrar = Address::generate(&env);
    client.grant_role(&Role::Registrar, &registrar);
    client.record_probation_attestation(&registrar, &attester);
    client.record_probation_dispute(&registrar, &attester);
    client.record_probation_revocation(&registrar, &attester);
    assert_eq!(client.get_probation_counters(&attester), counters(u32::MAX));
    client.try_promote(&attester);
}

#[test]
fn promotion_needs_enough_attestations() {
    let (_env, client, attester) = setup(counters(9));
    assert_eq!(
        client.try_try_promote(&attester),
        Err(Ok(Error::ProbationCriteriaNotMet))
    );
}

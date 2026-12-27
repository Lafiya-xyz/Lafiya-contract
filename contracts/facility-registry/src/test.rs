extern crate std;

use super::*;
use lafiya_test_utils::SystemBuilder;
use soroban_sdk::testutils::{Address as _, Ledger as _};

fn setup() -> (Env, FacilityRegistryClient<'static>) {
    let system = SystemBuilder::new().with_timestamp(100).build();
    (system.env().clone(), system.facility_registry())
}

fn license(env: &Env) -> BytesN<32> {
    BytesN::from_array(env, &[1; 32])
}

#[test]
fn enrolls_facilities_with_sequential_ids_and_mutation_cursor() {
    let (env, client) = setup();
    assert_eq!(client.get_mutation_seq(), 0);
    assert_eq!(client.enroll_facility(&license(&env), &None), 1);
    assert_eq!(client.enroll_facility(&license(&env), &None), 2);
    assert_eq!(client.get_facility_count(), 2);
    assert_eq!(client.get_mutation_seq(), 2);
    let info = client.get_facility(&1).unwrap();
    assert!(info.active);
    assert_eq!(info.enrolled_at, 100);
    assert!(client.get_facility(&3).is_none());
}

#[test]
fn affiliation_requires_active_facility_and_is_not_duplicated() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    assert!(client.try_affiliate_attester(&1, &attester).is_err());
    let id = client.enroll_facility(&license(&env), &None);

    assert!(!client.is_affiliated(&id, &attester));
    client.affiliate_attester(&id, &attester);
    assert!(client.is_affiliated(&id, &attester));
    assert_eq!(client.get_affiliate_count(&id), 1);
    assert!(client.try_affiliate_attester(&id, &attester).is_err());
}

#[test]
fn disaffiliation_preserves_history_for_existing_attestations() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(200);
    client.disaffiliate_attester(&id, &attester);

    assert!(!client.is_affiliated(&id, &attester));
    assert_eq!(client.get_affiliate_count(&id), 0);
    // Boundaries: `since` inclusive, `until` exclusive.
    assert!(!client.was_affiliated_at(&id, &attester, &99));
    assert!(client.was_affiliated_at(&id, &attester, &100));
    assert!(client.was_affiliated_at(&id, &attester, &199));
    assert!(!client.was_affiliated_at(&id, &attester, &200));
    assert!(client.try_disaffiliate_attester(&id, &attester).is_err());

    // Re-affiliation adds a period instead of rewriting the earlier one.
    env.ledger().set_timestamp(300);
    client.affiliate_attester(&id, &attester);
    assert_eq!(client.get_affiliation_periods(&id, &attester).len(), 2);
    assert!(client.was_affiliated_at(&id, &attester, &150));
    assert!(!client.was_affiliated_at(&id, &attester, &250));
}

#[test]
fn deactivation_voids_affiliations_without_erasing_them() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(500);
    client.deactivate_facility(&id);

    assert!(!client.is_facility_active(&id));
    assert!(!client.is_affiliated(&id, &attester));
    assert!(client.was_affiliated_at(&id, &attester, &400));
    assert_eq!(client.get_facility(&id).unwrap().deactivated_at, Some(500));
    assert!(client.try_deactivate_facility(&id).is_err());
    assert!(client
        .try_affiliate_attester(&id, &Address::generate(&env))
        .is_err());

    client.reactivate_facility(&id);
    assert!(client.is_affiliated(&id, &attester));
    assert!(client.try_reactivate_facility(&id).is_err());
}

#[test]
fn affiliation_period_history_is_paged_and_bounded() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    let cycles: u32 = 1_000;
    for i in 0..cycles {
        env.ledger().set_timestamp(1_000 + (i as u64) * 10);
        client.affiliate_attester(&id, &attester);
        env.ledger().set_timestamp(1_005 + (i as u64) * 10);
        client.disaffiliate_attester(&id, &attester);
    }
    // Every page entry stays within the fixed page size.
    let pages = client.get_affiliation_page_count(&id, &attester);
    assert!(pages >= 1);
    for p in 0..pages {
        let page = client.get_affiliation_page(&id, &attester, &p);
        assert!(page.len() <= AFFILIATION_PAGE_SIZE);
    }
    // The header only holds the latest period.
    assert_eq!(client.get_affiliation_periods(&id, &attester, &0, &1).len(), 1);
}

#[test]
fn was_affiliated_at_is_correct_across_page_boundaries() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    let cycles: u32 = AFFILIATION_PAGE_SIZE * 2 + 3;
    for i in 0..cycles {
        env.ledger().set_timestamp(1_000 + (i as u64) * 10);
        client.affiliate_attester(&id, &attester);
        env.ledger().set_timestamp(1_005 + (i as u64) * 10);
        client.disaffiliate_attester(&id, &attester);
    }
    for i in 0..cycles {
        let start = 1_000 + (i as u64) * 10;
        let end = 1_005 + (i as u64) * 10;
        assert!(client.was_affiliated_at(&id, &attester, &start));
        assert!(client.was_affiliated_at(&id, &attester, &(end - 1)));
        assert!(!client.was_affiliated_at(&id, &attester, &end));
        assert!(!client.was_affiliated_at(&id, &attester, &(start - 1)));
    }
}

#[test]
fn get_affiliation_periods_paginates_with_cursor_and_limit() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    for i in 0..5u64 {
        env.ledger().set_timestamp(1_000 + i * 10);
        client.affiliate_attester(&id, &attester);
        env.ledger().set_timestamp(1_005 + i * 10);
        client.disaffiliate_attester(&id, &attester);
    }
    let first = client.get_affiliation_periods(&id, &attester, &0, &2);
    assert_eq!(first.len(), 2);
    assert_eq!(first.get(0).unwrap().since, 1_000);
    assert_eq!(first.get(1).unwrap().since, 1_010);
    let second = client.get_affiliation_periods(&id, &attester, &2, &2);
    assert_eq!(second.len(), 2);
    assert_eq!(second.get(0).unwrap().since, 1_020);
    let last = client.get_affiliation_periods(&id, &attester, &4, &2);
    assert_eq!(last.len(), 1);
    assert_eq!(last.get(0).unwrap().since, 1_040);
    assert_eq!(client.get_affiliation_periods(&id, &attester, &5, &2).len(), 0);
}

#[test]
fn deactivation_records_reason_and_timestamp() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(500);
    client.deactivate_facility(&id, &DeactivationReason::Closed);
    let info = client.get_facility(&id).unwrap();
    assert_eq!(info.deactivated_at, Some(500));
    assert_eq!(info.deactivation_reason, Some(DeactivationReason::Closed));
    // Non-fraud deactivation keeps past attestations valid.
    assert!(client.was_affiliated_at(&id, &attester, &400));
    assert_eq!(
        client.get_attestation_facility_status(&id, &400),
        FacilityStatus::Valid
    );
}

#[test]
fn fraud_deactivation_marks_past_attestations_untrusted() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(500);
    client.deactivate_facility(&id, &DeactivationReason::Fraud);
    let info = client.get_facility(&id).unwrap();
    assert_eq!(info.deactivation_reason, Some(DeactivationReason::Fraud));
    assert_eq!(
        client.get_attestation_facility_status(&id, &400),
        FacilityStatus::FacilityUntrusted
    );
    assert_eq!(
        client.get_attestation_facility_status(&id, &500),
        FacilityStatus::FacilityUntrusted
    );
}

#[test]
fn portable_facility_id_derivation_and_lookup() {
    let (env, client) = setup();
    let jurisdiction = BytesN::from_array(&env, &[2; 32]);
    let authority = BytesN::from_array(&env, &[3; 32]);
    let code = BytesN::from_array(&env, &[4; 32]);
    let expected = derive_facility_id(&env, &jurisdiction, &authority, &code);
    let id = client.enroll_facility_portable(&jurisdiction, &authority, &code, &None);
    assert_eq!(id, expected);
    assert_eq!(client.get_facility_by_portable_id(&expected).unwrap(), 1);
    assert_eq!(client.get_facility_by_external_code_hash(&code), Some(1));
    // u64 alias remains for compatibility.
    assert_eq!(client.get_facility(&1).unwrap().portable_id, expected);
    assert!(client.get_facility_by_portable_id(&BytesN::from_array(&env, &[9; 32])).is_none());
}

#[test]
fn every_mutation_advances_the_cursor() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    client.disaffiliate_attester(&id, &attester);
    client.deactivate_facility(&id);
    client.reactivate_facility(&id);
    assert_eq!(client.get_mutation_seq(), 5);
    // Failed calls do not advance it.
    assert!(client.try_reactivate_facility(&id).is_err());
    assert_eq!(client.get_mutation_seq(), 5);
}

#[test]
fn enroll_rejects_oversized_metadata() {
    let (env, client) = setup();
    let mut long = [b'a'; 256];
    let oversized = String::from_str(&env, core::str::from_utf8(&long).unwrap());
    assert_eq!(
        client.try_enroll_facility(&license(&env), &Some(oversized)),
        Err(Ok(Error::InputTooLong))
    );
    // Boundary: exactly at the limit is accepted.
    long[0] = b'a';
    let at_limit = String::from_str(&env, core::str::from_utf8(&long[..MAX_METADATA_LEN]).unwrap());
    assert!(client.try_enroll_facility(&license(&env), &Some(at_limit)).is_ok());
}

#[test]
fn enroll_rejects_invalid_charset_metadata() {
    let (env, client) = setup();
    let bad = String::from_str(&env, "clinic\u{00e9}");
    assert_eq!(
        client.try_enroll_facility(&license(&env), &Some(bad)),
        Err(Ok(Error::InvalidCharset))
    );
}

#[test]
fn enroll_rejects_oversized_and_invalid_license_bytes() {
    let (env, client) = setup();
    let oversized = Bytes::from_slice(&env, &[1u8; 64]);
    assert_eq!(
        client.try_enroll_facility(&oversized, &None),
        Err(Ok(Error::InputTooLong))
    );
    let empty = Bytes::new(&env);
    assert_eq!(
        client.try_enroll_facility(&empty, &None),
        Err(Ok(Error::InvalidInput))
    );
}

// KI-9 gap closure: FR-INV-01 — facility ids are strictly sequential and
// never reused, even after deactivation.
#[test]
fn inv_fr_inv_01_facility_ids_are_sequential_and_never_reused() {
    let (env, client) = setup();
    let first = client.enroll_facility(&license(&env), &None);
    let second = client.enroll_facility(&license(&env), &None);
    assert_eq!(first, 1);
    assert_eq!(second, 2);
    client.deactivate_facility(&first);
    let third = client.enroll_facility(&license(&env), &None);
    assert_eq!(third, 3);
    assert_eq!(client.get_facility_count(), 3);
    assert_eq!(client.get_facility(&1).unwrap().deactivated_at, Some(100));
}

// KI-9 gap closure: FR-INV-02 — the mutation cursor advances by exactly one
// per successful mutation and never on a failed call.
#[test]
fn inv_fr_inv_02_mutation_cursor_is_monotonic_and_exact() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    assert_eq!(client.get_mutation_seq(), 1);
    client.affiliate_attester(&id, &attester);
    assert_eq!(client.get_mutation_seq(), 2);
    // Duplicate affiliation fails and must not move the cursor.
    assert!(client.try_affiliate_attester(&id, &attester).is_err());
    assert_eq!(client.get_mutation_seq(), 2);
    client.disaffiliate_attester(&id, &attester);
    assert_eq!(client.get_mutation_seq(), 3);
    // Disaffiliating an unknown attester fails and must not move the cursor.
    assert!(client
        .try_disaffiliate_attester(&id, &Address::generate(&env))
        .is_err());
    assert_eq!(client.get_mutation_seq(), 3);
}

// KI-9 gap closure: FR-INV-03 — an attester can hold at most one open
// affiliation period per facility at any time.
#[test]
fn inv_fr_inv_03_at_most_one_open_affiliation_period() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    assert!(client.try_affiliate_attester(&id, &attester).is_err());
    assert_eq!(client.get_affiliation_periods(&id, &attester, &0, &10).len(), 1);
    let period = client.get_affiliation_periods(&id, &attester, &0, &1).get(0).unwrap();
    assert_eq!(period.until, None);
    env.ledger().set_timestamp(200);
    client.disaffiliate_attester(&id, &attester);
    let closed = client.get_affiliation_periods(&id, &attester, &0, &1).get(0).unwrap();
    assert_eq!(closed.until, Some(200));
}

// KI-9 gap closure: FR-INV-04 — affiliation periods are half-open
// `[since, until)` and never overlap for the same attester.
#[test]
fn inv_fr_inv_04_affiliation_periods_are_half_open_and_disjoint() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    env.ledger().set_timestamp(100);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(200);
    client.disaffiliate_attester(&id, &attester);
    env.ledger().set_timestamp(300);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(400);
    client.disaffiliate_attester(&id, &attester);

    let periods = client.get_affiliation_periods(&id, &attester, &0, &10);
    assert_eq!(periods.len(), 2);
    let p0 = periods.get(0).unwrap();
    let p1 = periods.get(1).unwrap();
    assert_eq!(p0.since, 100);
    assert_eq!(p0.until, Some(200));
    assert_eq!(p1.since, 300);
    assert_eq!(p1.until, Some(400));
    assert!(p0.until.unwrap() <= p1.since);
    // Boundaries: `since` inclusive, `until` exclusive.
    assert!(client.was_affiliated_at(&id, &attester, &100));
    assert!(!client.was_affiliated_at(&id, &attester, &200));
    assert!(client.was_affiliated_at(&id, &attester, &300));
    assert!(!client.was_affiliated_at(&id, &attester, &400));
}

// KI-9 gap closure: FR-INV-05 — deactivation never erases affiliation
// history; reactivation restores the current affiliation view.
#[test]
fn inv_fr_inv_05_deactivation_preserves_affiliation_history() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let id = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&id, &attester);
    env.ledger().set_timestamp(500);
    client.deactivate_facility(&id, &DeactivationReason::Closed);

    assert!(!client.is_affiliated(&id, &attester));
    assert_eq!(client.get_affiliation_periods(&id, &attester, &0, &10).len(), 1);
    assert!(client.was_affiliated_at(&id, &attester, &400));

    client.reactivate_facility(&id);
    assert!(client.is_facility_active(&id));
    assert!(client.is_affiliated(&id, &attester));
    assert_eq!(client.get_affiliation_periods(&id, &attester, &0, &10).len(), 1);
}

// KI-9 gap closure: FR-INV-06 — only fraud deactivation marks past
// attestations untrusted; other reasons keep them valid.
#[test]
fn inv_fr_inv_06_only_fraud_deactivation_untrusts_past_attestations() {
    let (env, client) = setup();
    let attester = Address::generate(&env);
    let closed = client.enroll_facility(&license(&env), &None);
    let fraud = client.enroll_facility(&license(&env), &None);
    client.affiliate_attester(&closed, &attester);
    client.affiliate_attester(&fraud, &attester);
    env.ledger().set_timestamp(500);
    client.deactivate_facility(&closed, &DeactivationReason::Closed);
    client.deactivate_facility(&fraud, &DeactivationReason::Fraud);

    assert_eq!(
        client.get_attestation_facility_status(&closed, &400),
        FacilityStatus::Valid
    );
    assert_eq!(
        client.get_attestation_facility_status(&fraud, &400),
        FacilityStatus::FacilityUntrusted
    );
    assert_eq!(
        client.get_attestation_facility_status(&fraud, &500),
        FacilityStatus::FacilityUntrusted
    );
}

// KI-9 gap closure: FR-INV-07 — portable facility ids are a deterministic
// function of (jurisdiction, authority, code) and are unique per enrollment.
#[test]
fn inv_fr_inv_07_portable_ids_are_deterministic_and_unique() {
    let (env, client) = setup();
    let jurisdiction = BytesN::from_array(&env, &[2; 32]);
    let authority = BytesN::from_array(&env, &[3; 32]);
    let code_a = BytesN::from_array(&env, &[4; 32]);
    let code_b = BytesN::from_array(&env, &[5; 32]);

    let expected_a = derive_facility_id(&env, &jurisdiction, &authority, &code_a);
    let expected_b = derive_facility_id(&env, &jurisdiction, &authority, &code_b);
    assert_ne!(expected_a, expected_b);

    let id_a = client.enroll_facility_portable(&jurisdiction, &authority, &code_a, &None);
    let id_b = client.enroll_facility_portable(&jurisdiction, &authority, &code_b, &None);
    assert_ne!(id_a, id_b);
    assert_eq!(client.get_facility_by_portable_id(&expected_a), Some(id_a));
    assert_eq!(client.get_facility_by_portable_id(&expected_b), Some(id_b));
    assert_eq!(client.get_facility_by_external_code_hash(&code_a), Some(id_a));
    assert_eq!(client.get_facility_by_external_code_hash(&code_b), Some(id_b));
    // Re-enrolling the same portable identity is rejected.
    assert!(client
        .try_enroll_facility_portable(&jurisdiction, &authority, &code_a, &None)
        .is_err());
}

// KI-9 gap closure: FR-INV-08 — metadata and license inputs are bounded and
// charset-validated before any state is written.
#[test]
fn inv_fr_inv_08_inputs_are_bounded_and_validated_before_state_writes() {
    let (env, client) = setup();
    let oversized_meta = String::from_str(&env, &"a".repeat(MAX_METADATA_LEN + 1));
    assert_eq!(
        client.try_enroll_facility(&license(&env), &Some(oversized_meta)),
        Err(Ok(Error::InputTooLong))
    );
    let bad_charset = String::from_str(&env, "clinic\u{00e9}");
    assert_eq!(
        client.try_enroll_facility(&license(&env), &Some(bad_charset)),
        Err(Ok(Error::InvalidCharset))
    );
    let oversized_license = Bytes::from_slice(&env, &[1u8; 64]);
    assert_eq!(
        client.try_enroll_facility(&oversized_license, &None),
        Err(Ok(Error::InputTooLong))
    );
    let empty_license = Bytes::new(&env);
    assert_eq!(
        client.try_enroll_facility(&empty_license, &None),
        Err(Ok(Error::InvalidInput))
    );
    // No rejected call may leave state behind.
    assert_eq!(client.get_facility_count(), 0);
    assert_eq!(client.get_mutation_seq(), 0);
}

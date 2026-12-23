//! Batch leaf-revocation storage (#821): entry bound, repeat revocations and
//! migration of schema 4 per-segment entries.

use crate::{
    storage, AttestationBatch, AttestationRegistry, AttestationRegistryClient, DataKey,
    MAX_BATCH_LEAVES,
};
use soroban_sdk::{
    testutils::{Address as _, Events as _},
    Address, BytesN, Env,
};

fn fixture() -> (Env, AttestationRegistryClient<'static>, Address, BytesN<32>) {
    let env = lafiya_test_utils::new_env();
    env.cost_estimate().budget().reset_unlimited();
    let admin = Address::generate(&env);
    let registry = env.register(attester_registry::AttesterRegistry, (admin.clone(),));
    let id = env.register(AttestationRegistry, (admin, registry));
    let client = AttestationRegistryClient::new(&env, &id);
    let attester = Address::generate(&env);
    let root = BytesN::from_array(&env, &[9u8; 32]);
    env.as_contract(&id, || {
        storage::set(
            &env,
            &DataKey::AttesterBatch(attester.clone(), root.clone()),
            &AttestationBatch {
                attester: attester.clone(),
                timestamp: 0,
                leaf_count: MAX_BATCH_LEAVES,
            },
        );
    });
    (env, client, attester, root)
}

#[test]
fn revoking_every_leaf_uses_four_entries() {
    let (env, client, attester, root) = fixture();
    for leaf in 0..MAX_BATCH_LEAVES {
        client.revoke_batch_leaf(&attester, &attester, &root, &leaf);
    }
    env.as_contract(&client.address, || {
        let chunk = |i| DataKey::BatchRevocationChunk(attester.clone(), root.clone(), i);
        let segment = |i| DataKey::BatchLeafRevoked(attester.clone(), root.clone(), i);
        for i in 0..4 {
            assert_eq!(
                storage::get::<_, BytesN<32>>(&env, &chunk(i)),
                Some(BytesN::from_array(&env, &[0xff; 32]))
            );
        }
        assert!(!storage::has(&env, &chunk(4)));
        assert!((0..8).all(|i| !storage::has(&env, &segment(i))));
    });
}

#[test]
fn repeated_leaf_revocation_emits_no_second_event() {
    let (env, client, attester, root) = fixture();
    client.revoke_batch_leaf(&attester, &attester, &root, &5);
    assert_eq!(env.events().all().events().len(), 1);
    client.revoke_batch_leaf(&attester, &attester, &root, &5);
    assert_eq!(env.events().all().events().len(), 0);
    assert!(client.is_batch_leaf_revoked(&attester, &root, &5));
}

#[test]
fn legacy_segments_stay_readable_and_fold_on_write() {
    let (env, client, attester, root) = fixture();
    let segment = |i| DataKey::BatchLeafRevoked(attester.clone(), root.clone(), i);
    env.as_contract(&client.address, || {
        storage::set(&env, &segment(0), &(1u128 << 3));
        storage::set(&env, &segment(1), &(1u128 << 127));
        storage::set(&env, &segment(2), &1u128);
    });
    // Readable before any write touches the batch.
    for leaf in [3, 255, 256] {
        assert!(client.is_batch_leaf_revoked(&attester, &root, &leaf));
    }
    assert!(!client.is_batch_leaf_revoked(&attester, &root, &4));

    // A write to chunk 0 folds segments 0 and 1 and leaves segment 2 alone.
    client.revoke_batch_leaf(&attester, &attester, &root, &4);
    env.as_contract(&client.address, || {
        assert!(!storage::has(&env, &segment(0)));
        assert!(!storage::has(&env, &segment(1)));
        assert!(storage::has(&env, &segment(2)));
    });
    for leaf in [3, 4, 255, 256] {
        assert!(client.is_batch_leaf_revoked(&attester, &root, &leaf));
    }
    assert!(!client.is_batch_leaf_revoked(&attester, &root, &5));
}

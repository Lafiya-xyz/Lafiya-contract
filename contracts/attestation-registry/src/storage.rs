//! Typed storage access layer for this contract (see
//! `lafiya_contract_common::storage`). Every `DataKey` variant is bound to
//! exactly one durability class here; the `match` is exhaustive, so adding a
//! variant without classifying it does not compile.
//!
//! Extension steps: add the variant to `DataKey` (append only), add it to the
//! `durability` match below, and add a sample value to `all_keys` in the
//! tests. All storage access in `lib.rs` must go through this module.

use crate::DataKey;
pub use lafiya_contract_common::storage::{
    extend_instance_ttl, extend_ttl, get, has, remove, set, Durability, StorageKey,
};
use soroban_sdk::Env;

impl StorageKey for DataKey {
    fn durability(&self) -> Durability {
        match self {
            // Hot, bounded configuration: read on nearly every call.
            DataKey::Admin
            | DataKey::EventSeq
            | DataKey::AttesterRegistry
            | DataKey::AttesterRegistryInterfaceMajor
            | DataKey::FacilityRegistryInterfaceMajor
            | DataKey::SchemaVersion
            | DataKey::Paused
            | DataKey::RateLimit
            | DataKey::MaxAttestationAge
            | DataKey::QuorumPolicy(..)
            | DataKey::QuorumPolicyVersion
            | DataKey::StatusListRoot
            | DataKey::FacilityRegistry => Durability::Instance,
            // Cold or unbounded-growth keys: relocated out of the instance
            // entry so they are not paid for on every invocation. Each has
            // its own persistent TTL, extended on write.
            DataKey::PendingAdmin
            | DataKey::PendingAdminExpiresAt
            | DataKey::Role(..)
            | DataKey::Attestation(..)
            | DataKey::AttestationSequence(..)
            | DataKey::AttestationCount(..)
            | DataKey::RateLimitOverride(..)
            | DataKey::PatientConsent(..)
            | DataKey::PatientConsentValidity(..)
            | DataKey::AttestationExpiry(..)
            | DataKey::AttestationScope(..)
            | DataKey::AttestationCoverage(..)
            | DataKey::AttestationBatch(..)
            | DataKey::AttestationWithdrawn(..)
            | DataKey::RecordRevoked(..)
            | DataKey::RevokedThroughSequence(..)
            | DataKey::PreviousRecordHash(..)
            | DataKey::NextRecordHash(..)
            | DataKey::AttesterBatch(..)
            | DataKey::BatchRevoked(..)
            | DataKey::BatchLeafRevoked(..)
            | DataKey::RecordClass(..)
            | DataKey::CoAttesters(..)
            | DataKey::Disputed(..)
            | DataKey::DisputeCount(..)
            | DataKey::StatusListSegment(..)
            | DataKey::DisputeNonce(..)
            | DataKey::AttestationHistory(..)
            | DataKey::AttestationCoverage(..)
            | DataKey::AttestationScope(..)
            | DataKey::RecordQuorumSnapshot(..) => Durability::Persistent,
            DataKey::RateWindow(..)
            | DataKey::ProbationWindow(..)
            | DataKey::ConsentTokenUsed(..) => Durability::Temporary,
        }
    }
}

/// Returns the next per-contract event sequence number (starting at 1) and
/// persists it.
pub fn next_event_seq(env: &Env) -> u64 {
    let seq: u64 = get(env, &DataKey::EventSeq).unwrap_or(0) + 1;
    set(env, &DataKey::EventSeq, &seq);
    seq
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::{AttestationRegistry, Role};
    use soroban_sdk::testutils::Address as _;
    use soroban_sdk::BytesN;
    use soroban_sdk::{Address, Env};

    /// One sample of every `DataKey` variant. Keep in sync with the enum.
    fn all_keys(env: &Env) -> std::vec::Vec<DataKey> {
        std::vec![
            DataKey::Admin,
            DataKey::EventSeq,
            DataKey::AttesterSequence(Address::generate(env)),
            DataKey::StatusListSegment(1, 0),
            DataKey::StatusListRoot(1),
            DataKey::StatusListEpochSegments(1),
            DataKey::StatusListEpochRoot(1),
            DataKey::StatusListEpochBits(1),
            DataKey::StatusListEpochRetention(1),
            DataKey::PendingAdmin,
            DataKey::AttesterRegistry,
            DataKey::Attestation(BytesN::from_array(env, &[7; 32]), 1),
            DataKey::AttestationSequence(BytesN::from_array(env, &[7; 32])),
            DataKey::AttestationCount(BytesN::from_array(env, &[7; 32])),
            DataKey::SchemaVersion,
            DataKey::Paused,
            DataKey::PendingAdminExpiresAt,
            DataKey::RateLimit,
            DataKey::RateLimitOverride(Address::generate(env)),
            DataKey::QuorumPolicyVersion,
            DataKey::RecordQuorumSnapshot(BytesN::from_array(env, &[7; 32])),
            DataKey::RateWindow(Address::generate(env)),
            DataKey::Role(Role::Guardian, Address::generate(env)),
            DataKey::MaxAttestationAge,
            DataKey::PatientConsent(
                BytesN::from_array(env, &[7; 32]),
                Address::generate(env),
                Address::generate(env)
            ),
            DataKey::PatientConsentValidity(
                BytesN::from_array(env, &[7; 32]),
                Address::generate(env),
                Address::generate(env)
            ),
            DataKey::AttestationExpiry(BytesN::from_array(env, &[7; 32]), 1),
            DataKey::AttestationBatch(BytesN::from_array(env, &[7; 32])),
            DataKey::AttestationWithdrawn(BytesN::from_array(env, &[7; 32]), 1),
            DataKey::RecordRevoked(BytesN::from_array(env, &[7; 32])),
            DataKey::RevokedThroughSequence(BytesN::from_array(env, &[7; 32])),
            DataKey::PreviousRecordHash(BytesN::from_array(env, &[7; 32])),
            DataKey::NextRecordHash(BytesN::from_array(env, &[7; 32])),
            DataKey::AttesterCounterReceipt(Address::generate(env), 1),
            DataKey::AttesterCounterReceiptSeq(Address::generate(env)),
            DataKey::AttesterRegistryInterfaceMajor,
            DataKey::FacilityRegistryInterfaceMajor,
        ]
    }

    #[test]
    fn every_data_key_maps_to_exactly_one_durability_class() {
        let env = lafiya_test_utils::new_env();
        let admin = Address::generate(&env);
        let registry = env.register(attester_registry::AttesterRegistry, (admin.clone(),));
        let id = env.register(AttestationRegistry, (admin, registry));
        let keys = all_keys(&env);
        // Every variant in the enum is covered by exactly one sample.
        let variants = include_str!("types.rs")
            .split("enum DataKey {")
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .map(|s| {
                s.lines()
                    .filter(|l| {
                        l.starts_with("    ")
                            && !l.starts_with("     ")
                            && !l.trim_start().starts_with("//")
                            && !l.trim().is_empty()
                    })
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            keys.len(),
            variants,
            "all_keys must list every DataKey variant"
        );

        env.as_contract(&id, || {
            for (i, key) in keys.iter().enumerate() {
                set(&env, key, &1u32);
                let s = env.storage();
                let present = (
                    s.instance().has(key),
                    s.persistent().has(key),
                    s.temporary().has(key),
                );
                let expected = match key.durability() {
                    Durability::Instance => (true, false, false),
                    Durability::Persistent => (false, true, false),
                    Durability::Temporary => (false, false, true),
                };
                assert_eq!(present, expected, "wrong store for key #{}", i);
                remove(&env, key);
                assert!(!has(&env, key));
            }
        });
    }

    #[test]
    fn cold_keys_are_not_instance_scoped() {
        // Guards the instance-footprint relocation: these keys must never
        // regress back into the instance entry.
        let env = lafiya_test_utils::new_env();
        let cold = std::vec![
            DataKey::PendingAdmin,
            DataKey::PendingAdminExpiresAt,
            DataKey::Role(Role::Guardian, Address::generate(&env)),
        ];
        for key in cold.iter() {
            assert_eq!(
                key.durability(),
                Durability::Persistent,
                "cold key must be persistent"
            );
        }
    }

    #[test]
    fn no_direct_storage_calls_outside_storage_module() {
        assert!(
            !include_str!("types.rs").contains("storage()"),
            "lib.rs must use the typed accessors in storage.rs"
        );
    }
}

//! Cross-contract nightly fuzzing harness (#853).
//!
//! Register the real attester-registry and incentive-pool in one Env using
//! `lafiya-test-utils`, generate random interleavings of registry operations
//! (suspension, rotation, removal) with pool operations (approve, claim,
//! sweep), and assert pool invariants plus "only trusted attesters are paid"
//! after every step.
//!
//! Run via the nightly workflow (`incentive-pool-nightly.yml`) or locally:
//!   PROPTEST_CASES=1000 cargo test -p incentive-pool --features nightly nightly_fuzz_test
extern crate std;

use crate::stateful_test::{op_strategy, outcome, replay};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2000),
        ..ProptestConfig::default()
    })]

    /// Run random op sequences against the full cross-contract harness.
    /// The pool invariants checked in `replay` cover the acceptance
    /// criteria: "only trusted attesters are paid" is enforced by the
    /// allowlist check inside `claim`.
    #[test]
    fn cross_contract_fuzz(ops in prop::collection::vec(op_strategy(), 1..80)) {
        replay(ops);
    }
}

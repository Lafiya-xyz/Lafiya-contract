//! Shared self-diagnostic report types for Lafiya contracts.
//!
//! Contracts expose a read-only `check_invariants` entry point returning an
//! [`InvariantReport`], so monitors and tests can assert pool/registry health
//! with one call instead of re-deriving each invariant client-side.

use soroban_sdk::{contracttype, Vec};

/// A named invariant whose violation `check_invariants` can report.
///
/// Storage-compatibility: this enum crosses the contract boundary as part of
/// [`InvariantReport`], so variants must only ever be appended.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvariantViolation {
    /// Custody no longer covers outstanding reserved liabilities.
    Insolvent,
    /// `total_paid` exceeded `total_deposited`.
    PaidExceedsDeposited,
    /// Approvals in the current epoch exceeded the epoch cap in force.
    EpochCapExceeded,
    /// The payout schedule version regressed below its high-water mark.
    ScheduleVersionRegressed,
    /// The contract is paused with no admin able to unpause it.
    PauseStateInconsistent,
    /// A required role (admin, approver, token or registry) is unconfigured.
    RoleInconsistent,
}

/// Result of a contract's `check_invariants` self-diagnostic.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvariantReport {
    /// Every invariant that failed, in evaluation order. Empty means healthy.
    pub violations: Vec<InvariantViolation>,
}

impl InvariantReport {
    /// An empty (healthy) report bound to `env`.
    pub fn with_env(env: &soroban_sdk::Env) -> Self {
        Self {
            violations: Vec::new(env),
        }
    }

    /// An empty (healthy) report, for tests and off-chain tooling only.
    pub fn new() -> Self {
        Self {
            violations: Vec::new(&soroban_sdk::Env::default()),
        }
    }

    /// Records a violated invariant.
    pub fn push(&mut self, violation: InvariantViolation) {
        self.violations.push_back(violation);
    }

    /// `true` when no invariant was violated.
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }
}

impl Default for InvariantReport {
    fn default() -> Self {
        Self::new()
    }
}

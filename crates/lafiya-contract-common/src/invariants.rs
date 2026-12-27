//! Shared self-diagnostic report returned by every contract's
//! `check_invariants()` entry point.
//!
//! The report is a value type: contracts never trap when an invariant is
//! violated, they record a violation and keep checking, so operators get the
//! full picture in a single off-chain call. The same type is consumed by the
//! watchdog (`POOL_INVARIANT_VIOLATION`) and the nightly invariant jobs.

use soroban_sdk::{contracttype, Env, Vec};

/// One violated invariant, identified by a stable name.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InvariantViolation {
    /// Custody (token balance) no longer covers reserved liabilities.
    Insolvent,
    /// `total_paid` exceeds `total_deposited`.
    PaidExceedsDeposited,
    /// Approvals in the current epoch exceed its budget cap.
    EpochCapExceeded,
    /// A monotonic version counter regressed below its high-water mark.
    ScheduleVersionRegressed,
    /// The contract is paused with no admin able to unpause it.
    PauseStateInconsistent,
    /// A required role (admin, approver, token, registry) is missing.
    RoleInconsistent,
}

/// The aggregate result of a `check_invariants()` call.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvariantReport {
    /// Every violation found, in check order. Empty means healthy.
    pub violations: Vec<InvariantViolation>,
}

impl InvariantReport {
    /// An empty (healthy) report.
    pub fn new() -> Self {
        InvariantReport {
            violations: Vec::new(&Env::default()),
        }
    }

    /// An empty report bound to `env`, for contracts that already hold one.
    pub fn for_env(env: &Env) -> Self {
        InvariantReport {
            violations: Vec::new(env),
        }
    }

    /// Record a violation.
    pub fn push(&mut self, violation: InvariantViolation) {
        self.violations.push_back(violation);
    }

    /// Whether no violation was recorded.
    pub fn is_empty(&self) -> bool {
        self.violations.is_empty()
    }
}

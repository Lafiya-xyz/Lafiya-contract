//! Model-based stateful test for `is_attester_at` (#827).
//!
//! Random add / remove / suspend / reinstate / rotate / schedule / cancel
//! sequences run against the contract while the reference model writes down,
//! second by second, whether each address was active. The past is therefore
//! fixed when it happens: if a later call changes the contract's answer for an
//! earlier timestamp, the two disagree.
//!
//! Runs 256 cases by default; the nightly job sets `PROPTEST_CASES=10000`.
//! Minimized findings are kept as plain tests at the bottom of this file.

extern crate std;

use super::*;
use proptest::prelude::*;
use soroban_sdk::testutils::{Address as _, EnvTestConfig, Ledger as _};
use std::vec::Vec as StdVec;

const POOL: usize = 4;
const START: u64 = 1_000;

#[derive(Clone, Copy, Debug)]
enum Op {
    Add(usize),
    Remove(usize),
    Suspend(usize),
    Reinstate(usize),
    Rotate(usize, usize),
    Schedule(usize, u64),
    CancelSchedule(usize),
}

/// What the reference model believes about one address.
#[derive(Clone, Default)]
struct Slot {
    /// The contract holds a record for the address (kept after removal).
    known: bool,
    enrolled: bool,
    suspended: bool,
    removal_at: Option<u64>,
    /// `active[i]` is the state at second `START + i`.
    active: StdVec<bool>,
}

impl Slot {
    fn departed(&self, now: u64) -> bool {
        self.removal_at.is_some_and(|at| now >= at)
    }

    fn active_at(&self, now: u64) -> bool {
        self.enrolled && !self.suspended && !self.departed(now)
    }

    /// Enrolled and not past a scheduled removal, so it can still be changed.
    fn mutable(&self, now: u64) -> bool {
        self.enrolled && !self.departed(now)
    }
}

struct Harness {
    env: Env,
    client: AttesterRegistryClient<'static>,
    admin: Address,
    addrs: StdVec<Address>,
    slots: StdVec<Slot>,
}

impl Harness {
    fn new() -> Self {
        // No snapshot files: thousands of environments are created per run.
        let env = Env::new_with_config(EnvTestConfig {
            capture_snapshot_at_drop: false,
        });
        env.mock_all_auths();
        env.ledger().set_timestamp(START);
        let admin = Address::generate(&env);
        let id = env.register(AttesterRegistry, (admin.clone(),));
        let client = AttesterRegistryClient::new(&env, &id);
        client.grant_role(&Role::Registrar, &admin);
        let addrs = (0..POOL).map(|_| Address::generate(&env)).collect();
        Self {
            env,
            client,
            admin,
            addrs,
            slots: std::vec![Slot::default(); POOL],
        }
    }

    fn now(&self) -> u64 {
        self.env.ledger().timestamp()
    }

    /// Commit the model's state for every elapsed second, then move the clock.
    fn advance(&mut self, seconds: u64) {
        let now = self.now();
        for slot in &mut self.slots {
            for t in now..now + seconds {
                let active = slot.active_at(t);
                slot.active.push(active);
            }
        }
        self.env.ledger().set_timestamp(now + seconds);
    }

    /// Apply `op` to both sides; they must agree on whether it succeeds.
    fn apply(&mut self, op: Op) {
        let now = self.now();
        let (client, admin, addrs) = (&self.client, &self.admin, &self.addrs);
        let (ok, expected) = match op {
            Op::Add(i) => {
                let ok = client.try_add_attester(admin, &addrs[i]).is_ok();
                let slot = &mut self.slots[i];
                if !slot.enrolled {
                    slot.known = true;
                    slot.enrolled = true;
                    slot.suspended = false;
                    slot.removal_at = None;
                }
                (ok, true)
            }
            Op::Remove(i) => {
                let ok = client.try_remove_attester(admin, &addrs[i]).is_ok();
                self.slots[i].enrolled = false;
                (ok, true)
            }
            Op::Suspend(i) => {
                let ok = client.try_suspend_attester(admin, &addrs[i]).is_ok();
                let slot = &mut self.slots[i];
                let expected = slot.mutable(now);
                slot.suspended |= expected;
                (ok, expected)
            }
            Op::Reinstate(i) => {
                let ok = client.try_reinstate_attester(admin, &addrs[i]).is_ok();
                let slot = &mut self.slots[i];
                let expected = slot.mutable(now);
                slot.suspended &= !expected;
                (ok, expected)
            }
            Op::Rotate(from, to) => {
                let ok = client.try_rotate_attester(&addrs[from], &addrs[to]).is_ok();
                let expected = from != to && self.slots[from].mutable(now) && !self.slots[to].known;
                if expected {
                    let old = self.slots[from].clone();
                    let new = &mut self.slots[to];
                    new.known = true;
                    new.enrolled = true;
                    new.suspended = old.suspended;
                    new.removal_at = old.removal_at;
                    let old = &mut self.slots[from];
                    old.known = false;
                    old.enrolled = false;
                    old.removal_at = None;
                }
                (ok, expected)
            }
            Op::Schedule(i, delay) => {
                let at = now + delay;
                let ok = client.try_schedule_removal(admin, &addrs[i], &at).is_ok();
                let slot = &mut self.slots[i];
                let expected = slot.mutable(now);
                if expected {
                    slot.removal_at = Some(at);
                }
                (ok, expected)
            }
            Op::CancelSchedule(i) => {
                let ok = client
                    .try_cancel_scheduled_removal(admin, &addrs[i])
                    .is_ok();
                let slot = &mut self.slots[i];
                if !slot.departed(now) {
                    slot.removal_at = None;
                }
                (ok, true)
            }
        };
        assert_eq!(ok, expected, "outcome of {op:?} at {now}");
    }

    /// `is_attester` and `is_attester_at(now)` agree with the model.
    fn check_now(&self) {
        let now = self.now();
        for (slot, addr) in self.slots.iter().zip(&self.addrs) {
            let expected = slot.active_at(now);
            assert_eq!(self.client.is_attester(addr), expected, "is_attester");
            assert_eq!(self.client.is_attester_at(addr, &now), expected, "at now");
        }
    }

    fn check_past(&self, timestamp: u64) {
        for (i, (slot, addr)) in self.slots.iter().zip(&self.addrs).enumerate() {
            let expected = slot.active[(timestamp - START) as usize];
            assert_eq!(
                self.client.is_attester_at(addr, &timestamp),
                expected,
                "address {i} at {timestamp}"
            );
        }
    }
}

fn op() -> impl Strategy<Value = Op> {
    let i = 0..POOL;
    prop_oneof![
        4 => i.clone().prop_map(Op::Add),
        2 => i.clone().prop_map(Op::Remove),
        3 => i.clone().prop_map(Op::Suspend),
        3 => i.clone().prop_map(Op::Reinstate),
        3 => (i.clone(), i.clone()).prop_map(|(a, b)| Op::Rotate(a, b)),
        3 => (i.clone(), 1..30u64).prop_map(|(a, d)| Op::Schedule(a, d)),
        1 => i.prop_map(Op::CancelSchedule),
    ]
}

proptest! {
    // `default()` honours PROPTEST_CASES and otherwise runs 256 cases.
    #![proptest_config(ProptestConfig::default())]

    #[test]
    fn is_attester_at_matches_recorded_timeline(
        steps in proptest::collection::vec((op(), 0..20u64), 1..24),
        probes in proptest::collection::vec(any::<proptest::sample::Index>(), 8),
    ) {
        let mut h = Harness::new();
        for (op, wait) in steps {
            h.apply(op);
            h.advance(wait);
        }
        h.check_now();
        h.advance(1);
        let elapsed = (h.now() - START) as usize;
        for probe in probes {
            h.check_past(START + probe.index(elapsed) as u64);
        }
    }
}

/// Run `steps` and check every elapsed second.
fn replay(steps: &[(Op, u64)]) {
    let mut h = Harness::new();
    for &(op, wait) in steps {
        h.apply(op);
        h.check_now();
        h.advance(wait);
    }
    h.advance(1);
    for t in START..h.now() {
        h.check_past(t);
    }
}

/// The example from #827: time between two suspensions stays trusted.
#[test]
fn attestation_between_two_suspensions_stays_trusted() {
    replay(&[
        (Op::Add(0), 10),
        (Op::Suspend(0), 10),
        (Op::Reinstate(0), 10),
        (Op::Suspend(0), 10),
    ]);
}

/// Regression: a key rotated away and later enrolled again was reported
/// inactive forever.
#[test]
fn rotated_away_key_can_be_enrolled_again() {
    replay(&[(Op::Add(0), 5), (Op::Rotate(0, 1), 5), (Op::Add(0), 5)]);
    replay(&[
        (Op::Add(0), 5),
        (Op::Rotate(0, 1), 5),
        (Op::Rotate(1, 0), 5),
    ]);
}

/// Regression: a schedule from an earlier enrollment ended the next one, and
/// removing after `effective_at` must not extend the first period.
#[test]
fn old_schedule_does_not_affect_reenrollment() {
    replay(&[
        (Op::Add(0), 5),
        (Op::Schedule(0, 5), 10),
        (Op::Remove(0), 5),
        (Op::Add(0), 10),
    ]);
    replay(&[
        (Op::Add(0), 5),
        (Op::Schedule(0, 20), 5),
        (Op::Remove(0), 5),
        (Op::Add(0), 30),
    ]);
}

/// Regression: scheduling again after `effective_at` revived the attester
/// retroactively.
#[test]
fn elapsed_schedule_cannot_be_replaced() {
    replay(&[
        (Op::Add(0), 5),
        (Op::Schedule(0, 5), 10),
        (Op::Schedule(0, 5), 10),
        (Op::Reinstate(0), 5),
        (Op::Rotate(0, 1), 5),
    ]);
}

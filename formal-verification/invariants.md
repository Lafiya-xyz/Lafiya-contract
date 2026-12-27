# Formal Verification Invariants

## Tool Decision: Kani (Rust Model Checker)

**Chosen:** Kani over Certora Sunbeam
- **Reason:** Kani works directly on Rust source; no need for separate spec language; better integration with Soroban SDK
- **Trade-off:** Certora Sunbeam would verify WASM directly, but Kani's source-level analysis catches more semantic issues

## Attester Registry Invariants

### Invariant 1: Attester Existence and Non-Suspension
```
∀ a : Address,
  is_attester(a) = true  ⟹  (Attester(a) ∈ storage ∧ ¬Suspended(a))
```

**Verification:** Kani model checker over `is_attester()` and `suspend_attester()` functions
**Property:** Once suspended, is_attester must return false until reinstated
**Test:** Verify across all state mutations (add, suspend, reinstate, remove)

### Invariant 2: Attester Count Integrity
```
AttesterCount = |{a : Attester(a) ∈ storage ∧ ¬Suspended(a)}|
```

**Verification:** Kani symbolic execution over batch operations
**Property:** Count never mismatches actual allowlist size
**Test:** Verify after add_attester, remove_attester, batch_add, suspend, reinstate

### Invariant 3: Admin-Only Mutation Control
```
∀ key ∈ {Attester, Suspended, Paused, MaxAttesters},
  can_mutate(key)  ⟹  caller = Admin
```

**Verification:** Kani access control analysis
**Property:** Only authorized calls modify critical state
**Test:** Verify unauthorized callers revert on all mutation attempts

## Attestation Registry Invariants

### Invariant 4: Successful Attestation Requires Active Attester
```
attest(a, h) = Ok(id)  ⟹  is_attester(a) @ invocation_start = true
```

**Verification:** Kani intra-procedural analysis of attest() → is_attester() call
**Property:** No stale attestations by non-attesters
**Test:** Verify with attester revoked mid-call, concurrent suspensions

### Invariant 5: Get Attestation Returns Highest Sequence
```
get_attestation(h) = max{id : (h, id) ∈ history ∧ id.revoked = false}
```

**Verification:** Kani value-range analysis on history iteration
**Property:** Never returns revoked or outdated entries
**Test:** Verify with interleaved revocations and new attestations

### Invariant 6: History Length Bounded
```
|history[h]| ≤ MAX_HISTORY for all h
```

**Verification:** Kani loop bound analysis
**Property:** Old entries pruned; no unbounded growth
**Test:** Verify with max-size history, then add new attestation

## Multisig Account Invariants

### Invariant 7: Threshold Signatures Required
```
__check_auth(payload, signers) = Ok  ⟹  |{s ∈ signers : verify(s, payload) = true}| ≥ threshold
```

**Verification:** Kani signature count verification
**Property:** Can't bypass threshold with partial signatures
**Test:** Test 5-of-5, 3-of-5, 1-of-1 scenarios; verify rejection at threshold-1

## On-Chain Runtime Checks (`check_invariants()`)

Both registries expose a read-only `check_invariants() -> InvariantReport`
(`ok`, `checked`, `violations`) so monitors can verify consistency without
trusting an indexer. The `lafiya-watchdog` calls it every poll and raises a
critical `invariant_violation` alert when `violations` is non-empty.

| Violation symbol | Contract | Checks | Related |
|---|---|---|---|
| `admin_missing` | both | an admin is set | Invariant 3 |
| `count_exceeds_cap` | attester-registry | `AttesterCount <= MaxAttesters` | Invariant 2 |
| `schema_version_stale` | both | stored schema version equals the build's | upgrade runbook |
| `pending_admin_inconsistent` | both | `PendingAdmin` and its expiry are set together | Invariant 3 |
| `registry_wiring_invalid` | attestation-registry | the configured attester registry exposes the allowlist interface | Invariant 4 |
| `rate_limit_window_zero` | attestation-registry | an enabled rate limit has a non-zero window | - |
| `bond_accounting_mismatch` | attester-registry | `sum(bonds) + slashed_unswept == token.balance(contract)` | Invariant 8 |
| `vesting_reservation_mismatch` | incentive-pool | reserved liabilities include unvested and unclaimed grant amounts | Invariant 9 |

Every check is O(1) storage reads (CPU is asserted below 250k and 400k
instructions in the contract tests). Corruption tests inject bad state
through test-only storage writes and assert the matching symbol is reported.

## Bond Accounting Invariants (attester-registry)

### Invariant 8: Bond Custody Reconciliation
```
sum(bonds[a] for a ∈ Attesters) + slashed_unswept = token.balance(contract)
```

**Verification:** `bond_reconcile()` view plus `check_invariants()`; stateful
proptest over bond, unbond, slash, and sweep sequences (including a
fee-charging token), ≥10k cases in nightly
**Property:** The contract never custodies tokens it cannot account for; no bond
can be paid out twice and slashed funds are never double-counted
**Test:** Token balance deltas are asserted on deposit, withdraw, and slash,
mirroring the incentive-pool `reconcile` / `is_drift_detected` pattern. The
slash destination (treasury / burn / incentive pool) and the sweep authority are
explicit and covered by tests; see the bond ADR.

## Incentive Pool Vesting Invariants (incentive-pool)

### Invariant 9: Vesting Liabilities Are Reserved
```
reserved_liabilities ≥ sum(unvested(g) + unclaimed_vested(g) for g ∈ grants)
```

**Verification:** Stateful proptest over create, claim, and forfeit sequences,
including rounding; TLA+ model extended with vesting (if present)
**Property:** `withdraw` cannot drain funds backing outstanding vesting grants;
`claim_vested(g)` pays exactly the vested-but-unclaimed amount and never more
than `total`; forfeiting an unvested remainder returns it to the pool
**Test:** Linear vesting after the cliff, with boundary cases at start, cliff,
and end of duration

## Incentive Pool Accounting Invariants (incentive-pool, Kani)

`contracts/incentive-pool/src/accounting.rs` holds the pure `i128` arithmetic
used for caps, epoch accrual and vesting. The functions take plain integers
(no `Env`), so Kani can reason about them symbolically. Harnesses live in the
same module behind `#[cfg(kani)]` and are run by the `kani` job in
`.github/workflows/formal-verification.yml`.

### Invariant 10: Accounting Arithmetic Never Overflows
```
∀ inputs within bounds,  result ∈ [i128::MIN, i128::MAX]
```

**Verification:** Kani harnesses `kani_epoch_accrual_no_overflow`,
`kani_vested_amount_no_overflow`, `kani_claimable_no_overflow`
**Property:** No checked arithmetic path can panic or wrap for any symbolic
input inside the documented bounds
**Test:** Symbolic `i128` inputs constrained by `kani::assume` to the bounds
below; the harness asserts the function returns `Some(_)` (never `None`)

### Invariant 11: Balances Are Never Negative
```
∀ state,  balance ≥ 0 ∧ unclaimed ≥ 0 ∧ reserved_liabilities ≥ 0
```

**Verification:** Kani harness `kani_balance_non_negative`
**Property:** Applying a claim or forfeit to a symbolic balance never yields a
negative remaining amount; underflow returns `None` instead of wrapping
**Test:** Symbolic balance and claim amount; assert `remaining >= 0` on every
`Some` result and that `None` is returned exactly when `claim > balance`

### Invariant 12: Claim Never Exceeds Cap
```
∀ g,  claim_vested(g) ≤ min(total(g), cap(g))
```

**Verification:** Kani harness `kani_claim_bounded_by_cap`
**Property:** The amount paid out for a grant is bounded by both the grant
total and the configured cap, at every point in the vesting schedule
**Test:** Symbolic `total`, `cap`, `now`, `start`, `cliff`, `duration`; assert
`claimed <= total && claimed <= cap`

### Invariant 13: Conservation of Parts
```
∀ g,  vested(g) + unvested(g) == total(g)
      claimed(g) + claimable(g) == vested(g)
```

**Verification:** Kani harness `kani_conservation_of_parts`
**Property:** Splitting a grant into vested/unvested and claimed/claimable
parts never creates or destroys value (no rounding drift beyond the documented
1-unit truncation, which is asserted explicitly)
**Test:** Symbolic grant parameters; assert both equalities hold exactly, and
that the truncation remainder is at most 1 unit

### Harness Summary

| Harness | Property | Bounds assumed | Status |
|---|---|---|---|
| `kani_epoch_accrual_no_overflow` | no overflow | `0 ≤ rate, elapsed ≤ 10^18`; `rate * elapsed ≤ i128::MAX` | verified |
| `kani_vested_amount_no_overflow` | no overflow | `0 ≤ total ≤ 10^24`; `0 ≤ now - start ≤ duration ≤ 10^12` | verified |
| `kani_claimable_no_overflow` | no overflow | `0 ≤ claimed ≤ vested ≤ total ≤ 10^24` | verified |
| `kani_balance_non_negative` | no negative balances | `0 ≤ balance ≤ 10^24`; `0 ≤ claim ≤ 10^24` | verified |
| `kani_claim_bounded_by_cap` | claim ≤ cap | `0 ≤ cap ≤ total ≤ 10^24`; schedule params as above | verified |
| `kani_conservation_of_parts` | sum of parts == whole | `0 ≤ total ≤ 10^24`; schedule params as above | verified |

**Status:** 6 harnesses verified with `cargo kani` (unwind 4) on the nightly
toolchain. The bounds above are the same limits enforced by the contract's
input validation, so the proofs cover every input the contract can accept.
These harnesses complement (do not replace) the stateful proptest for
Invariant 9, which exercises the `Env`-dependent storage paths.

## Gaps Not Covered by Formal Verification

1. **Cross-contract calls:** Attestation registry calling attester registry (is_attester)
   - **Mitigation:** Proptest differential harness (#373)

2. **Concurrency under Soroban ledger:** Multiple transactions at same ledger height
   - **Mitigation:** State machine testing with concurrent operation sequences

3. **Rent/TTL behavior:** Storage expiration under archival
   - **Mitigation:** Integration test with TTL simulation

## Implementation Path

### Phase 1: Extract Pure Functions (Week 1)
Pull verification-friendly functions into `contracts/formal-verification/src/lib.rs`:
- `check_attester_consistency(storage)` → bool
- `check_count_integrity(storage)` → bool
- `check_auth_required(caller, key)` → bool

### Phase 2: Kani Specs (Week 2)
Write .rs model checker harnesses:
- `test_attester_existence_invariant` (Kani)
- `test_count_integrity` (Kani)
- `test_admin_only_mutation` (Kani)

### Phase 3: CI Integration (Week 3)
Add `.github/workflows/formal-verification.yml`:
```yaml
name: Formal Verification
on: [push, pull_request]
jobs:
  kani:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: cargo kani --harness test_attester_existence_invariant --unwind 5
      - run: cargo kani --harness test_count_integrity --unwind 10
```

## References

- Kani model checker: https://model-checking.github.io/kani/
- Invariant-driven testing: https://en.wikipedia.org/wiki/Invariant_(mathematics)
- Multisig threshold: https://en.wikipedia.org/wiki/M-of-n_code

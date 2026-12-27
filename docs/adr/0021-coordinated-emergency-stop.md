# ADR-0021: Coordinated Emergency Stop across Registries

- **Status:** Accepted
- **Date:** 2026-09-26
- **Deciders:** Maintainers and relevant reviewers

## Context

The `attester-registry` and `attestation-registry` contracts have independent pause mechanisms. When paused:
- `attester-registry` blocks allowlist modifications but does not prevent `is_attester` reads or ongoing attestations by allowlisted attesters
- `attestation-registry` blocks `attest` calls but does not prevent allowlist changes in the attester registry

In incident scenarios such as "allowlist tampering" or "batch of fraudulent CHW keys added", responders naturally pause the attester registry first. However, this does nothing to stop fraudulent attestations from existing allowlisted attesters. A separate pause on the attestation registry is required to fully contain the incident. This two-step coordination across contracts (potentially behind different quorums) delays incident response and increases operational complexity.

The system needs a fail-safe mechanism where pausing either registry effectively halts all attestation activity.

## Decision

Implement **Option A: Pause Propagation** with a combined read pattern, and layer a coordinated single-transaction stop on top of it so that all four contracts (attester-registry, attestation-registry, pool, and the remaining pausable contract) can be halted atomically by one guardian call.

### Shared `Guardian` role

Every pausable contract recognizes a `Guardian` role through `crates/lafiya-contract-common/src/pausable.rs`. The role is defined once in contract-common and re-exported so that each contract's `pause` / `unpause` entry points accept the same authorization check. `attester-registry::pause` keeps its explicit `guardian` argument for backwards compatibility, but the argument is validated against the shared role definition rather than a contract-local admin list. This keeps the storage layout compatible: no new keys are introduced, the guardian address is stored under the existing pause-metadata key, and existing deployments can adopt the role without a migration.

### Single-transaction `lafiya emergency-stop`

`crates/lafiya-cli/src/main.rs` exposes `lafiya emergency-stop`, which:

1. Builds one transaction containing the `pause` invocation for each of the four contracts.
2. Simulates the transaction against the target network and aborts if any invocation would fail (for example, a missing guardian authorization or an already-paused contract reported as an error).
3. Submits the simulated transaction as a single atomic unit, so either all four contracts pause in the same ledger or none do.

Because the invocations share one transaction, there is no window in which the registry is paused while the pool is still accepting deposits.

### Sandbox chaos verification

`sandbox/chaos/` contains a chaos scenario that runs `lafiya emergency-stop` against a local sandbox, then queries `is_paused` on all four contracts and asserts that every one reports `true` in the same ledger sequence number. The scenario fails if any contract reports `false` or if the pause flags land in different ledgers.

### Pause propagation details

The `attester-registry` contract will expose a public `is_paused()` query. The `attestation-registry::attest` function will check both:
1. Its own pause state (existing behavior)
2. The attester registry's pause state (new cross-contract read)

The check will be optimized by introducing a new helper `is_attester_active(attester: Address) -> bool` that combines both the `is_attester` authorization check and the pause state check into a single operation, reducing gas costs and ensuring atomicity of the decision.

### Facility registry (issue #838)

`facility-registry` has the same `pause` / `unpause` / `is_paused` surface, but its pause
is admin-only (it has no Guardian role). Pausing it freezes enrolment, reactivation and
new affiliations; it does **not** stop attestations under existing affiliations. To stop
attestations, pause `attester-registry` or `attestation-registry`. A full stop covers all
three: see the [emergency stop runbook](../runbooks/emergency-stop.md).

### Implementation requirements:
- `attester-registry::is_paused() -> bool`: Public query, no authorization required
- `attestation-registry::is_attester_active(attester)`: Combines `is_attester(attester)` + "both pause flags are not set"
- Update `attest` to use `is_attester_active` and refuse with `PausedError` if it returns false
- Document that operators should pause `attester-registry` first in incident runbooks; the cross-contract read ensures containment even if the second pause fails
- `Guardian` role defined in `lafiya-contract-common::pausable` and recognized by all four pausable contracts
- `lafiya emergency-stop` builds, simulates and submits the four pause invocations in one transaction
- Sandbox chaos scenario asserts all four contracts report `is_paused == true` in the same ledger

## Alternatives considered

### Option B: Global circuit-breaker contract

A new `lafiya-guardian` contract holds a single `halted` flag queried by both registries. One transaction by the guardian role stops the entire system.

**Rejected because:**
- Adds a new contract and deployment complexity
- Introduces a third authorization/quorum path, potentially increasing time-to-decision
- The cross-contract read in Option A (one extra SOROBAN_COST_LOAD_DATA call) has minimal gas cost
- Option B does not reduce total pause targets; responders still need to be drilled on the guardian role

### Option C: Operational only

Document in the incident runbook that both registries must be paused, with a CLI `emergency-stop` command that submits both pauses atomically.

**Rejected because:**
- Relies on human coordination and CLI invocation; no technical guarantee of containment
- If the second pause fails or is forgotten, fraudulent attestations continue
- Does not improve mean-time-to-containment

**Note:** The CLI `emergency-stop` command from this option was retained as a *complement* to Option A, not as a replacement. Option A guarantees containment from a single pause; the CLI command removes the remaining multi-transaction gap for operators who want to halt every contract at once. The command is backed by the shared `Guardian` role and verified by the sandbox chaos scenario described above.

## Consequences

### Positive

- Single action (pause attester-registry) is now sufficient to halt all attestation activity
- No new contract required; minimal code changes
- Gas cost of one cross-contract read is negligible compared to security benefit
- Responders see immediate effect; no coordination required

### Trade-offs and risks

- Attestation-registry now depends on attester-registry availability; a network issue affecting attester-registry could prevent attestations even if the attestation registry itself is healthy
- Off-chain systems monitoring pause state must now query two contracts to determine if attestations are accepting
- Cross-contract call introduces a small latency increase per attest (typically <5ms on live networks)

## Incident drill checklist

Operators should rehearse the coordinated stop on a sandbox at least once per quarter. The drill is complete only when every box is ticked.

- [ ] **Confirm guardian key custody.** Identify who holds the `Guardian` key for the target environment and confirm the key is reachable from the responder's workstation or hardware wallet. Record the holder and backup holder in the incident channel before starting.
- [ ] **Confirm the target set.** List the four contract IDs (attester-registry, attestation-registry, pool, and the remaining pausable contract) and verify they match the environment being drilled.
- [ ] **Run the stop.** Execute `lafiya emergency-stop --network <env> --contracts <ids...>`. The command builds one transaction with all four `pause` invocations, simulates it, and submits only if the simulation succeeds. Do not fall back to individual `pause` calls during the drill; if the command fails, treat that as a drill failure and investigate.
- [ ] **Verify atomicity.** Query `is_paused` on all four contracts and confirm every one returns `true` and that the pause flags were written in the same ledger sequence number. Any contract reporting `false`, or flags spread across ledgers, fails the drill.
- [ ] **Verify containment.** Attempt an `attest` call and confirm it is rejected with `PausedError`, and confirm the pool rejects deposits.
- [ ] **Unpause.** Run `lafiya emergency-stop --unpause` (or the per-contract `unpause` invocations) to restore normal operation, then re-query `is_paused` on all four contracts and confirm every one returns `false`.
- [ ] **Record the drill.** Note the ledger numbers for the pause and unpause transactions, the responder, and any deviations in the incident log.

## Follow-up

1. Implement `is_paused()` in `attester-registry` and expose it in the contract spec
2. Implement `is_attester_active()` in `attestation-registry` and refactor `attest` to use it
3. Add integration test verifying that pausing attester-registry halts attest calls
4. Update incident runbooks to document "pause attester-registry to halt all attestations"
5. Measure and document the gas cost of the added cross-contract read
6. Keep the sandbox chaos scenario in `sandbox/chaos/` green in CI so the single-transaction stop path is continuously verified

## References

- Issue #365: Design a coordinated emergency stop across both registries
- Issue #866: Cross-contract coordinated emergency stop — single guardian call pauses all four contracts atomically
- Related: ADR-0003 (single admin initial model) — pausing is currently an admin-only action
- Related: ADR-0007 (unscoped multisig authorization) — applies to pause authorization

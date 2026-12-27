# Pause Policy Matrix

**Principle:** Pause stops the spread of harm but never blocks remediation.

When a contract is paused, core write operations are blocked to prevent new attestations or allowlist changes during an incident. However, revocation/remediation operations and administrative actions are allowed to enable rapid incident response.

## attester-registry

| Operation | Status | Reason |
|-----------|--------|--------|
| `add_attester` | **Blocked** | Core write; prevents new fraudulent attesters during incident |
| `revoke_attester` | **Allowed** | Remediation; must remain available to remove compromised attesters |
| `is_attester` | **Allowed** | Read-only; essential for authorization checks |
| `schedule_removal` | **Blocked** | Core write; `revoke_attester` remains available for immediate self-revocation |
| `cancel_scheduled_removal` | **Blocked** | Would restore trust during an incident |
| Scheduled removal reaching `effective_at` | **Takes effect** | Remediation, announced before the pause; see below |
| `is_paused` | **Allowed** | Read-only; needed for cross-contract pause coordination (ADR-0021) |
| `set_max_attesters` | **Allowed** | Administrative; emergency configuration changes are critical |
| `pause` | **Allowed** | Remediation; must work even when already paused |
| `unpause` | **Allowed** | Remediation; essential for recovering from incident |
| `propose_admin` | **Allowed** | Administrative; may be needed for incident response chain-of-command |
| `accept_admin` | **Allowed** | Administrative; completes remediation authorization flow |
| `upgrade` | **Allowed** | Administrative; emergency hotfix deployment may be required while paused |

### Scheduled removals

A scheduled removal is evaluated lazily: no transaction runs at `effective_at`.
`is_attester`, `is_attester_at` and `resolve_session` compare the ledger
timestamp with `effective_at`, and **never consult the pause flag**.

| | Not due (`t < effective_at`) | Due (`t >= effective_at`) |
|---|---|---|
| **Not paused** | active; can be cancelled or rescheduled | inactive |
| **Paused** | active; cannot be cancelled or rescheduled | inactive |

So `is_attester` can change from true to false while paused. This is intended:
the removal was authorized before the pause, it only reduces trust, and pause
never blocks remediation. Pausing neither delays a removal nor brings it
forward, and unpausing never restores an attester.

Once due, a removal is final. It cannot be cancelled or postponed, and rotating,
suspending, reinstating or updating the attester fails with `AttesterNotFound`.
`remove_attester` (or `revoke_attester`, also while paused) then releases the
enrollment slot, quota and licence. It records the removal at `effective_at`, so
`is_attester_at` returns the same answers before and after.

## attestation-registry

| Operation | Status | Reason |
|-----------|--------|--------|
| `attest` | **Blocked** | Core write; primary target of pause during attestation incidents |
| `revoke_attestation` | **Allowed** | Remediation; must remove fraudulent attestations immediately |
| `set_attester_registry` | **Allowed** | Administrative; switching to a safe allowlist may be needed in incident |
| `is_paused` | **Allowed** | Read-only; monitoring and operational queries |
| `get_attestation` | **Allowed** | Read-only; emergency patient data access depends on this |
| `pause` | **Allowed** | Remediation; enables rapid containment |
| `unpause` | **Allowed** | Remediation; essential for recovery |
| `propose_admin` | **Allowed** | Administrative; emergency authorization changes |
| `accept_admin` | **Allowed** | Administrative; completes emergency transfers |
| `upgrade` | **Allowed** | Administrative; critical for deploying incident fixes |

## facility-registry

| Operation | Status | Reason |
|-----------|--------|--------|
| `enroll_facility` | **Blocked** | Core write; prevents new facility enrolments during incident |
| `reactivate_facility` | **Blocked** | Core write; prevents a removed facility from being restored during incident |
| `affiliate_attester` | **Blocked** | Core write; prevents new affiliations during incident |
| `disaffiliate_attester` | **Allowed** | Remediation; must remain available to detach compromised attesters |
| `set_attester_registry` | **Allowed** | Administrative; switching to a safe allowlist may be needed in incident |
| `cancel_admin_proposal` | **Allowed** | Remediation; must be able to stop a hostile admin transfer |
| `touch` | **Allowed** | Keep-alive only; changes no registry data |
| `deactivate_facility` | **Allowed** | Remediation; must remain available to remove compromised facilities |
| `get_facility` | **Allowed** | Read-only; essential for authorization and operational queries |
| `is_paused` | **Allowed** | Read-only; needed for cross-contract pause coordination (ADR-0021) |
| `get_admin` | **Allowed** | Read-only; monitoring and operational queries |
| `get_schema_version` | **Allowed** | Read-only; monitoring and operational queries |
| `pause` | **Allowed** | Remediation; must work even when already paused |
| `unpause` | **Allowed** | Remediation; essential for recovering from incident |
| `propose_admin` | **Allowed** | Administrative; may be needed for incident response chain-of-command |
| `accept_admin` | **Allowed** | Administrative; completes remediation authorization flow |
| `upgrade` | **Allowed** | Administrative; emergency hotfix deployment may be required while paused |
| `migrate` | **Allowed** | Administrative; schema migration may be required during recovery |

## multisig-account
=======

No pause mechanism; all operations are always available. This ensures that treasury and authorization infrastructure remain operational during incidents.

## Implementation

Each contract will include a table-driven test that:
1. Iterates over all public mutating entry points
2. Pauses the contract
3. Invokes each entry point with valid inputs
4. Asserts the documented outcome (blocked vs. allowed)

The test must **fail** if a new entry point is added without a corresponding matrix entry. This can be enforced by comparing against:
- The contract specification's function list (via `scripts/conformance/extract_interface.py`)
- Or a const list in the test that must be manually updated

Blocked operations should revert with `PausedError`; allowed operations should succeed.

## Watchdog auto-response proposals (ADR-0012, #533)

The watchdog (`crates/lafiya-watchdog`) never pauses anything itself. On a critical
alert it builds an **unsigned** pause proposal (transaction + auth entries) and
attaches it to the alert for guardians to review and sign through the multisig
tooling. Keys never live in the watchdog.

### Which paths a proposal may target

A proposed pause is scoped to the contract(s) named by the triggering rule. For each
target contract, the watchdog consults this matrix:

- **Included:** only operations marked **Blocked** in the matrix above (e.g.
  `add_attester`, `attest`). These are the paths the pause is meant to stop.
- **Excluded:** every operation marked **Allowed** — remediation (`revoke_attester`,
  `revoke_attestation`, `pause`, `unpause`), read-only (`is_attester`, `is_paused`,
  `get_attestation`), and administrative (`set_max_attesters`,
  `set_attester_registry`, `propose_admin`, `accept_admin`, `upgrade`) paths.
  A proposal that would block any of these is rejected before emission.
- **No pause mechanism:** `multisig-account` is never a pause target; proposals
  referencing it are rejected.

### Validation before a proposal is emitted

The proposal builder refuses to emit a proposal unless all of the following hold:

1. **Matrix coverage:** every public mutating entry point of each target contract has
   a matrix entry (same invariant enforced by the table-driven test above). An
   unlisted entry point aborts proposal generation rather than defaulting to blocked.
2. **Policy conformance:** the set of blocked paths implied by the proposal equals the
   matrix's **Blocked** set for that contract; any divergence (extra or missing paths)
   aborts emission.
3. **Authenticity:** the alert carries a valid guardian signature; unsigned or
   unverifiable alerts produce no proposal.
4. **Replay/rate limits:** alerts are deduplicated by nonce and bounded by the
   watchdog rate limit, so a spoofed or replayed alert cannot induce a proposal storm.

See `docs/adr/0021-coordinated-emergency-stop.md` for the spoofing and replay threat
analysis and the end-to-end sandbox demo.

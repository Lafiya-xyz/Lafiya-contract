# Incentive pool: tiered payout schedule (#510)

Payout amounts are derived from an on-chain schedule keyed by
`(work_type: u32, region_class: u32)` so approvers cannot choose arbitrary
amounts. `region_class` follows the programme's classification of
`AttesterInfo.region` in `attester-registry` (e.g. `0` urban, `1` peri-urban,
`2` rural); work-type codes are programme-defined.

## Changes are timelocked and evented

- `propose_payout_rate(work_type, region_class, amount)` — admin auth; stores a
  pending change with `eta = now + SCHEDULE_TIMELOCK_SECS` (2 days); emits
  `PayoutRateProposed`. Re-proposing replaces the pending change.
- `apply_payout_rate(work_type, region_class)` — permissionless once `eta` has
  passed; bumps the global schedule version and emits `PayoutRateApplied`.
- Version history is reconstructed from `PayoutRateApplied` events; the
  current entry (`get_payout_rate`) carries the version it was applied at.

## Approvals

- `approve_scheduled_work_item(id, attester, work_type, region_class)` —
  approver auth; amount computed from the schedule; records the version
  (`get_work_item_schedule_version`).
- `approve_work_item(id, attester, amount)` — override path for exceptional
  cases; now requires approver **and** admin auth; records version `0`.

## Migration plan for already-approved items

- `WorkItem` is unchanged, so existing approvals decode and remain claimable
  at their originally approved amount.
- The schedule version lives in a separate key; legacy items have none and
  report version `0` ("pre-schedule / override").
- Rollout: upgrade the contract, propose rates for every active
  `(work_type, region_class)`, wait out the timelock, apply, then switch the
  approver tooling to `approve_scheduled_work_item`. Callers of
  `approve_work_item` must add the admin signature from the upgrade onward.

## Epoch budgets change only at epoch boundaries (#846)

Epoch-config changes are doubly timelocked: `propose_epoch_config` starts a
48-hour admin delay, and an applied change governs only epochs that *start*
at or after the next epoch boundary computed from the superseded config's
`epoch_length`. The epoch in flight keeps being measured and capped by the
superseded config for its entire length.

Consequences:

- No sequence of `propose_epoch_config` / `apply_epoch_config` / approval
  calls can push approvals past the per-epoch cap that was in force when the
  epoch began; raising the budget mid-epoch cannot unlock extra approvals for
  that epoch, and lowering it cannot retroactively block approvals already
  counted.
- Approvals are charged against `EpochApproved(epoch_start)` under the
  governing config's `epoch_length`, so counters never mix epoch grids.
- `get_epoch_config_effective_at(epoch_start)` returns the config governing
  the epoch that starts at `epoch_start`: the active config for epochs at or
  after the recorded boundary, the superseded config before that, and `None`
  when no epoch budget has ever been configured.
- `get_epoch_remaining()` reports the remaining budget of the current epoch
  under the config in force for that epoch.
- `EpochConfigApplied` carries `effective_from`, the first epoch boundary at
  which the applied config governs, so indexers can reconstruct the boundary
  history without replaying timestamps.
- When no prior config exists, the first applied config governs immediately:
  there is no epoch to interrupt, and the boundary is the application time.

## Attestation-linked approvals and claims (#849)

- `approve_attested_work_item(record_hash, attester, payout_amount)` derives
  and returns the work-item id
  (`sha256("LAFIYA-WORK-ITEM-v1" || record_hash || attester.to_xdr())`),
  requires the attester's attestation for `record_hash` to be `Active` and
  the record's verification state to be `Verified` when an attestation
  registry is configured, and stores the id-to-`record_hash` link.
- `approve_work_items` is the batch form of the same attested path.
- `claim` re-checks the linked attestation at payout time: `Revoked` or
  `Withdrawn` statuses fail with `AttestationNotActive`; a `Disputed` record
  parks the payout in a Held state (`WorkItemHeld`) and fails with
  `WorkItemHeld`; once the dispute clears the same claim succeeds and
  publishes `WorkItemHeldReleased`.
- The override path (`approve_work_item`, `approve_scheduled_work_item`) does
  not link an attestation and therefore skips the claim-time gate; see
  `docs/adr/0018-incentive-pool-work-item-lifecycle.md`.

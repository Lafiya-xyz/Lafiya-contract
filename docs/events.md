# Contract Event Schemas

**Generated file -- do not hand-edit.** Regenerate with:

```bash
make conformance-update
```

This reference is produced directly from the `contractspecv0` section of
each contract's built Wasm (`stellar contract info interface`), so it
reflects what the deployed artifact actually emits, not just what the Rust
source declares. See [`docs/architecture/event-indexing.md`](architecture/event-indexing.md)
for how these events are consumed.

## Generated decoders

The indexer does not hand-write event decoding. `crates/lafiya-events/build.rs`
reads the same event spec that produces the TypeScript bindings and emits the
Rust decoders used by `crates/lafiya-indexer/src/decode.rs`. Each decoder is
keyed by the `(contract, topic, schema_version)` triple and validates the
topic list and data map against the layout documented below.

`make conformance` checks that the event spec, the events emitted by the
contracts' built Wasm, and the generated decoders agree. A mismatch fails CI;
regenerate the reference and bindings with `make conformance-update`.

## Unknown events

Events whose `(contract, topic, schema_version)` triple is not present in the
spec are never dropped or best-effort parsed. They are quarantined in the
`raw_events_unknown` table with the raw topics, raw data, ledger, transaction
hash and event index, and the indexer increments the
`indexer_unknown_events_total` metric (labelled by contract and topic) so that
alerts fire on any unknown event version. Quarantined rows can be replayed
once a decoder for the new version has been generated.
=======

## `attestation-registry`

### `AdminTransferred`

- **Prefix topics:** `admin_transferred`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `previous_admin` | `Address` | topic_list |
| `new_admin` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttestationRecorded`

- **Prefix topics:** `attestation_recorded`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `attester` | `Address` | data |
| `timestamp` | `u64` | data |
| `sequence` | `u64` | data |
| `evicted_sequence` | `Option<u64>` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttestationTtlExtended`

- **Prefix topics:** `attestation_ttl_extended`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `extended_by` | `Address` | data |
| `previous_expiry` | `u64` | data |
| `new_expiry` | `u64` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `CoAttestationRecorded`

- **Prefix topics:** `co_attestation_recorded`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `attester` | `Address` | topic_list |
| `distinct_attester_count` | `u32` | data |
| `quorum_required` | `u32` | data |
| `quorum_satisfied` | `bool` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `DisputeRaised`

- **Prefix topics:** `dispute_raised`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `disputer` | `Address` | topic_list |
| `timestamp` | `u64` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `DisputeCleared`

- **Prefix topics:** `dispute_cleared`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `cleared_by` | `Address` | topic_list |
| `reason` | `Symbol` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttestationRevoked`

- **Prefix topics:** `attestation_revoked`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `by` | `Address` | data |
| `removed_count` | `u64` | data |
| `reason` | `Symbol` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttestationWithdrawn`

- **Prefix topics:** `attestation_withdrawn`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `record_hash` | `BytesN<32>` | topic_list |
| `attester` | `Address` | topic_list |

### `AttesterRegistryRepointed`

- **Prefix topics:** `attester_registry_repointed`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `previous` | `Address` | topic_list |
| `new` | `Address` | topic_list |
| `interface_version` | `u32` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `Paused`

- **Prefix topics:** `paused`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `by` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `RateLimitHit`

- **Prefix topics:** `rate_limit_hit`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `retry_after_ledger` | `u32` | data |

### `RateLimitSet`

- **Prefix topics:** `rate_limit_set`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `max_per_window` | `u32` | data |
| `window_ledgers` | `u32` | data |

### `Unpaused`

- **Prefix topics:** `unpaused`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `by` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### Event ordering

Events no longer carry a contract-global `seq` field. The previous design
incremented a single `DataKey::EventSeq` entry in instance storage on every
emission, which serialized all attestations under parallel execution and
rewrote the whole instance entry (admin, roles, rate-limit config) per event.

Ordering is now derived from the ledger itself. Consumers sort by:

1. `ledger` — the ledger sequence in which the event was emitted,
2. `tx_index` — the transaction's index within that ledger,
3. `event_index` — the event's index within that transaction.

All three are supplied by RPC (`getEvents` returns `ledger`, `txHash` and the
event's position); no on-chain counter is read or written. `packages/events`
gap detection compares the observed `(ledger, tx_index, event_index)` tuples
against the contiguous stream instead of looking for missing `seq` values.
Records that need a per-record ordering hint (for example to detect an
eviction) still carry `sequence` / `evicted_sequence`, which are per-record
and therefore not a shared write.

## `incentive-pool`

### `WorkItemApproved`
Topics: `work_item_id`. Data: `attester`, `payout_amount`, `asset`,
`approved_by`, `approved_at`. Emitted once per item by both
`approve_work_item` and `approve_work_items`. `approved_by`/`approved_at`
are the values checked by `void_approvals_since` (see below).

### `PayoutClaimed`
Topics: `work_item_id`, `attester`. Data: `recipient` (bound payout
address), `amount`, `asset`.

### `PayoutDisbursed`
Topics: `work_item_id`, `attester`. Data: `recipient` (bound payout
address), `amount`, `asset`, `disbursed_by` (approver). Emitted once per
item by `disburse`; carries the same fields as `PayoutClaimed` so indexers
can treat both identically.

### `PayoutAddressScheduled`
Topics: `attester`. Data: `recipient`, `effective_at`, `push_enabled`. The
new recipient is used for claims from `effective_at` (now + 48h).
`push_enabled` opts the attester into approver-initiated `disburse`; when
false, `disburse` rejects the item with `PushNotEnabled`.

### `AssetAdded`
Topics: `asset`. Data: `decimals`, `added_by`. Emitted by the admin-managed
asset allowlist after the interface probe (decimals + SAC check) succeeds.

### `AssetRemoved`
Topics: `asset`. Data: `removed_by`. New deposits/approvals for the asset
are rejected; existing reservations remain claimable.

### `AssetDeposited`
Topics: `asset`. Data: `depositor`, `amount`, `total_deposited`. All
accounting is keyed by asset (`TotalDeposited(asset)`, `TotalPaid(asset)`,
reservations, caps); there is no cross-asset conversion on-chain.

### `AssetCapSet`
Topics: `asset`. Data: `max_per_attester`, `max_per_identity`,
`epoch_budget`. Caps and drift detection are per asset.

### `ApprovalsVoided`
Topics: `approver`. Data: `since`, `voided_by`. Sets the O(1) watermark
`ApproverRevokedSince(approver) = since`; `claim`/`disburse` reject items
where `approved_by == approver && approved_at >= since` with
`ApprovalVoided`. Reservations are released lazily by permissionless
sweep-style cleanup.

### `IdentityCapEnforced`
Topics: `identity_key`. Data: `attester`, `asset`, `amount`,
`identity_claimed`. Emitted when a payout is charged against
`max_per_identity`; `identity_key` comes from
`attester-registry.get_identity_key(attester)` and follows rotations.

### `PayoutAddressMigrated`
Topics: `previous`, `new`. Data: `recipient`, `effective_at`. Emitted when an
attester rotates keys: the payout binding of `previous` is migrated to `new`
so that work items approved for the old key remain claimable by the new
identity. Claims for old-key work items are paid to the migrated recipient;
the old key can no longer claim after rotation.

### `AttestationRegistryRepointed`
Topics: `previous` (optional), `new`.

### Claim / disburse flow

`claim(work_item_id)` (attester-authorized) and
`disburse(work_item_ids)` (approver-only, bounded batch) share one guard
function: asset allowlist, per-asset caps, per-identity caps, eligibility,
approval watermark, replay protection, and push opt-in (disburse only).
Each item pays its current payout binding in the asset recorded on the
work item.

### `EpochConfigProposed`
Data: `epoch_length`, `epoch_budget`, `rollover`, `effective_at`.

### `EpochConfigApplied`
Data: `epoch_length`, `epoch_budget`, `rollover`.

### `VestingGrantCreated`
Topics: `grant_id`, `attester`. Data: `total`, `start`, `cliff`, `duration`.
The grant vests linearly after `cliff`; unvested amounts are reserved
liabilities of the pool.

### `VestingClaimed`
Topics: `grant_id`, `attester`. Data: `recipient` (bound payout address),
`amount`, `claimed_total`.

### `VestingForfeited`
Topics: `grant_id`, `attester`. Data: `forfeited_by`, `amount` (unvested
remainder returned to the pool), `forfeited_at`.

Epoch budget views: `get_epoch_config`, `get_pending_epoch_config`,
`get_epoch_approved(epoch_start)`, `get_epoch_remaining`. Epochs start at
multiples of `epoch_length`; with `rollover` the unused budget of the
immediately preceding epoch is added (no compounding).

### Work-item id derivation

`work_item_id = sha256("LAFIYA-WORK-ITEM-v1" || record_hash || attester.to_xdr())`,
where `attester.to_xdr()` is the `ScVal::Address` XDR. Test vectors (attester
`GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF`):

| record_hash | work_item_id |
|---|---|
| `00…00` (32 bytes) | `bd45e96a767a88270c215397386afe1b44d7c2e3665a5d237fd6cc91474172cd` |
| `01…01` (32 bytes) | `3558e08302cd12ec063b38813911118ec8710ffabaf02e520ddb9c0872c386ea` |

## `attester-registry`

### `AdminTransferred`

- **Prefix topics:** `admin_transferred`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `previous_admin` | `Address` | topic_list |
| `new_admin` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttesterStateChanged`

- **Prefix topics:** `attester_state_changed`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `status` | `Symbol` | data |
| `tier` | `Symbol` | data |
| `region` | `Symbol` | data |
| `probation` | `bool` | data |
| `info_hash` | `BytesN<32>` | data |
| `seq` | `u64` | data |

### `AttesterAdded`

- **Prefix topics:** `attester_added`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttesterInfoUpdated`

- **Prefix topics:** `attester_info_updated`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttesterReinstated`

- **Prefix topics:** `attester_reinstated`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttesterRemoved`

- **Prefix topics:** `attester_removed`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `AttesterRevoked`

- **Prefix topics:** `attester_revoked`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |

### `AttesterRotated`

- **Prefix topics:** `attester_rotated`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `previous` | `Address` | topic_list |
| `new` | `Address` | topic_list |
| `rotated_at` | `u64` | data |
| `migrated_scheduled_removal` | `bool` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `AttesterRemovalScheduled`

- **Prefix topics:** `attester_removal_scheduled`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `scheduled_at` | `u64` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `AttesterRemovalRescheduled`

- **Prefix topics:** `attester_removal_rescheduled`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `previous` | `Address` | topic_list |
| `new` | `Address` | topic_list |
| `scheduled_at` | `u64` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `AttesterRemovalCancelled`

- **Prefix topics:** `attester_removal_cancelled`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `reason` | `Symbol` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `RegistrarQuotaConsumed`

- **Prefix topics:** `registrar_quota_consumed`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `registrar` | `Address` | topic_list |
| `active_count` | `u32` | data |
| `active_cap` | `u32` | data |
| `lifetime_enrollments` | `u64` | data |
| `window_enrollments` | `u32` | data |
| `window_cap` | `u32` | data |
| `window_ledgers` | `u32` | data |
| `threshold_bps` | `u32` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `AttesterSuspended`

- **Prefix topics:** `attester_suspended`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `reason` | `Symbol` | data |
| `since` | `u64` | data |

### `ProbationCompleted`

- **Prefix topics:** `probation_completed`
- **Data format:** `map`

Emitted by the permissionless `try_promote(attester)` once every criterion of
the active (versioned) probation policy is satisfied. `policy_version`
identifies the criteria set that was evaluated.

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `policy_version` | `u32` | data |
| `attestation_count` | `u32` | data |
| `tenure_ledgers` | `u32` | data |
| `upheld_disputes` | `u32` | data |
| `revocations` | `u32` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `ProbationExtended`

- **Prefix topics:** `probation_extended`
- **Data format:** `map`

Admin-only; extends probation past the objective criteria.

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `extended_until` | `u64` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `BondReconciled`

- **Prefix topics:** `bond_reconciled`
- **Data format:** `map`

Emitted when `bond_reconcile()` observes a token balance delta that matches
the expected change for a deposit, withdraw, or slash.

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `operation` | `Symbol` | data |
| `expected_delta` | `i128` | data |
| `observed_delta` | `i128` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `BondSlashed`

- **Prefix topics:** `bond_slashed`
- **Data format:** `map`

`destination` records where the slashed amount was sent (treasury, burn, or
incentive pool) and `swept_by` the authority that performed the sweep.

| Field | Type | Location |
|---|---|---|
| `attester` | `Address` | topic_list |
| `amount` | `i128` | data |
| `destination` | `Symbol` | data |
| `swept_by` | `Address` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

### `Initialized`

- **Prefix topics:** `initialized`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `admin` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `Paused`

- **Prefix topics:** `paused`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `by` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `Unpaused`

- **Prefix topics:** `unpaused`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `by` | `Address` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `Upgraded`

- **Prefix topics:** `upgraded`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `new_wasm_hash` | `BytesN<32>` | topic_list |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

## `status-list`

### `SegmentPublished`

- **Prefix topics:** `segment_published`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `epoch` | `u64` | topic_list |
| `segment_index` | `u32` | topic_list |
| `segment_hash` | `BytesN<32>` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `StatusListRootSet`

- **Prefix topics:** `status_list_root_set`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `epoch` | `u64` | topic_list |
| `root` | `BytesN<32>` | data |
| `segment_count` | `u32` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

### `SegmentUpdated`

- **Prefix topics:** `segment_updated`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `epoch` | `u64` | topic_list |
| `segment_index` | `u32` | topic_list |
| `version` | `u64` | data |
| `root` | `BytesN<32>` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |

## `multisig-account`

### `SignerReplaced`

- **Prefix topics:** `signer_replaced`
- **Data format:** `map`

| Field | Type | Location |
|---|---|---|
| `old_fingerprint` | `BytesN<32>` | topic_list |
| `new_fingerprint` | `BytesN<32>` | topic_list |
| `config_version` | `u32` | data |
| `contract_kind` | `Symbol` | data |
| `schema_version` | `u32` | data |
| `seq` | `u64` | data |

Emitted by `replace_signer(old, new)`, which atomically swaps a single
signer while preserving its weight and roles unless explicitly overridden.
The operation rejects duplicate keys (including a `new` key that is already
present) and runs the policy satisfiability check before committing, so the
signer set never drops below threshold. See
[`admin-key-rotation.md`](admin-key-rotation.md) for the ceremony runbook.

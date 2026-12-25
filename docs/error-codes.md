# Lafiya Smart Contract Error Codes

This document enumerates the error codes defined in the Lafiya Soroban smart contracts.

> [!IMPORTANT]
> **Error codes are contract-scoped, not global.** Each contract defines its own `Error` enum starting from `1`. To correctly interpret an error code, you must know which contract produced the error.

For programmatic decoding, use the generated [`catalog/errors.json`](../catalog/errors.json) or `decodeContractError(contractKind, code)` from the bindings' `catalog` export instead of hard-coding this table.

## `attester-registry`

| Error Code (u32) | Variant Name | Description |
|---|---|---|
| `1` | `NotInitialized` | `initialize` has not been called yet; call `initialize(admin: Address)` before using the contract. |
| `2` | `AlreadyInitialized` | `initialize` was called more than once. |
| `3` | `NoPendingTransfer` | `accept_admin` was called with no pending admin transfer. Admin transfer is a two-step flow: the current admin must first call `propose_admin` to nominate a successor, then the nominated address must call `accept_admin` to complete the transfer. This error is returned when `accept_admin` is called before a corresponding `propose_admin` call has set a pending admin. |
| `4` | `ContractPaused` | The requested operation is blocked while the contract is paused. |
| `5` | `AllowlistFull` | The allowlist is at its configured maximum size. Raise the cap via `set_max_attesters`, or free a slot via `remove_attester`. |
| `6` | `MigrationNotRequired` | `migrate()` was called while the stored schema version is already `>= SCHEMA_VERSION`. Only call `migrate()` after `upgrade()` to a build that bumps `SCHEMA_VERSION`; this error is a safe no-op signal that there is nothing pending, not a failure to react to. |
| `7` | `AttesterNotFound` | The referenced attester is not currently allowlisted (never added, or since removed). |
| `8` | `BatchTooLarge` | The supplied batch exceeds `BATCH_LIMIT` addresses. |
| `9` | `InvalidAdminProposal` | The proposed admin address is not a valid successor. |
| `10` | `ProposalExpired` | The pending admin proposal has expired. |
| `11` | `RoleNotGranted` | The supplied address has not been granted the required role. |
| `12` | `InvalidValidityWindow` | The attester validity window is empty or reversed. |
| `13` | `RegionMismatch` | The requested attester region is outside the registrar's assigned region. |
| `14` | `RegionalQuotaExceeded` | The registrar's concurrent enrollment quota has been reached. |
| `15` | `RegionalAttestersRemain` | The registrar's region cannot change while its attesters remain enrolled. |
| `16` | `InvalidRegion` | The region is not a valid ISO 3166-2 style code such as `NG-LA`. |
| `17` | `UnknownIssuer` | The credential issuer is not in the issuer registry, or was revoked. |
| `18` | `InvalidCredential` | The credential is expired, not yet valid, or issued to another subject. |
| `19` | `InputTooLong` | A `String` or `Bytes` parameter exceeds its documented maximum length (see `docs/storage-cost.md`). |
| `20` | `InvalidInputCharset` | A `String` parameter contains characters outside its allowed set (e.g. a region code that is not `XX-XX` ASCII). |
| `21` | `EmptyInput` | A `String` or `Bytes` parameter that must be non-empty was supplied empty. |
| `22` | `BondNotFound` | No bond record exists for the referenced attester. |
| `23` | `InsufficientBond` | The attester's bond is below the amount required for the requested operation. |
| `24` | `BondReconciliationRequired` | The contract's token balance diverged from `sum(bonds) + slashed_unswept`; bond operations are blocked until the admin resolves the drift. |
| `25` | `BondTokenBalanceMismatch` | A token transfer moved a different amount than requested during deposit, withdraw, or slash. |
| `26` | `SlashExceedsBond` | The requested slash amount exceeds the attester's current bond. |
| `27` | `NothingToSweep` | `sweep_slashed` was called while no slashed funds are pending. |

## `attestation-registry`

| Error Code (u32) | Variant Name | Description |
|---|---|---|
| `1` | `NotInitialized` | Required registry configuration is missing from storage. |
| `2` | `AlreadyInitialized` | Reserved for compatibility with the removed public initializer. |
| `3` | `AttesterNotAllowlisted` | The caller is not allowlisted by the `attester-registry` contract. |
| `4` | `NoPendingTransfer` | `accept_admin` was called with no pending admin transfer. Admin transfer is a two-step flow: the current admin must first call `propose_admin` to nominate a successor, then the nominated address must call `accept_admin` to complete the transfer. This error is returned when `accept_admin` is called before a corresponding `propose_admin` call has set a pending admin. |
| `5` | `InvalidRegistryWiring` | The configured `attester-registry` address does not implement the expected interface. Re-run `set_attester_registry` with the correct address, or check your network configuration. |
| `6` | `AttestationNotFound` | No attestation exists for the given record hash / sequence. |
| `7` | `ContractPaused` | The requested operation is blocked while the contract is paused. |
| `8` | `InvalidAdminProposal` | The proposed admin address is not a valid successor. |
| `9` | `ProposalExpired` | The pending admin proposal has expired. |
| `10` | `RateLimited` | The attester has used up its rate-limit window. Call `get_rate_limit_retry_after` for the first ledger it may attest again. |
| `11` | `InvalidRateLimit` | `window_ledgers` was `0` or longer than 30 days of ledgers. |
| `12` | `RoleNotGranted` | The supplied address has not been granted the required role. |
| `13` | `MigrationNotRequired` | `migrate()` was called when no storage migration is pending. |
| `14` | `PatientConsentRequired` | No unexpired patient consent grant matches this attester, patient and record hash. |
| `15` | `PatientConsentExpired` | The patient's consent grant has expired. |
| `16` | `TimestampOverflow` | The current ledger timestamp cannot be safely advanced to calculate a time bound. |
| `17` | `InvalidAttestationExpiry` | The patient-selected attestation expiry is not in the future or exceeds `now + max_attestation_age`. |
| `18` | `AttesterRegistryUnavailable` | The configured attester-registry could not be called. |
| `19` | `EmptyBatch` | A Merkle batch must contain at least one record. |
| `20` | `BatchAlreadyAnchored` | The Merkle root has already been anchored. |
| `21` | `AttestationNotOwned` | The attester has no active attestation for the given record hash. |
| `22` | `InvalidRecordVersion` | The supplied previous hash or version relationship is invalid. |
| `23` | `BatchTooLarge` | The batch contains more requests than the supported maximum. |
| `24` | `InvalidCommitmentVersion` | The commitment scheme version does not fit in one byte. |
| `25` | `InvalidTtlExtension` | `extend_attestation_ttl` was called with an `extend_to` that is not strictly greater than the attestation's current expiry, or that exceeds the maximum TTL horizon. TTL can only be extended, never shortened. |
| `26` | `QuorumPolicyNotFound` | No quorum policy is configured for the record class of the referenced attestation. |
| `27` | `InvalidQuorumPolicy` | The quorum policy is invalid (e.g. required attester count is zero or exceeds the supported maximum). |
| `28` | `DuplicateAttester` | The same attester attempted to co-attest the same record twice; distinct attesters are required to satisfy a quorum. |
| `29` | `DisputeAlreadyExists` | A dispute is already recorded for this record hash and signer; the existing dispute must be cleared by an attester or admin before a new one can be filed. |
| `30` | `InvalidDisputeSignature` | The patient dispute signature failed verification against the commitment, or the signature domain separator is invalid (replay protection). |
| `31` | `DisputeLimitExceeded` | The per-record dispute spam bound has been reached; further disputes are rejected until existing ones are cleared. |
| `32` | `InvalidStatusListProof` | The supplied status-list inclusion proof does not validate against the signed segment root. |
| `33` | `StatusListSegmentNotFound` | No status-list segment exists for the requested version or index. |
| `34` | `InputTooLong` | A `String` or `Bytes` parameter exceeds its documented maximum length (see `docs/storage-cost.md`). |
| `35` | `InvalidInputCharset` | A `String` parameter contains characters outside its allowed set. |
| `36` | `EmptyInput` | A `String` or `Bytes` parameter that must be non-empty was supplied empty. |

## `multisig-account`

| Error Code (u32) | Variant Name | Description |
|---|---|---|
| `1` | `InvalidThreshold` | The configured threshold is zero or exceeds the signer count. |
| `2` | `DuplicateSigner` | The signer configuration contains duplicate public keys. |
| `3` | `NotEnoughSigners` | The supplied signature count is below the configured threshold. |
| `4` | `BadSignatureOrder` | Signatures are not strictly ordered by key type and public-key bytes. |
| `5` | `UnknownSigner` | A signature corresponds to a public key that is not a configured signer. |
| `6` | `NotInitialized` | The contract has not been initialized; threshold or signer count is unavailable. |
| `7` | `TooManySigners` | The supplied signature count exceeds the configured signer count. |
| `8` | `NotEnoughWeight` | The supplied signatures do not meet the configured weight threshold. |
| `9` | `RoleQuorumNotMet` | The supplied signatures do not meet one or more role requirements. |
| `10` | `InvalidPolicy` | A signer weight, role requirement, or policy threshold is invalid. |
| `11` | `UnsatisfiablePolicy` | The combined `weight_threshold`, `minimum_signers`, and `role_requirements` cannot be met by any subset of the configured signers (e.g. a role requires more signers than hold that role, or the weight threshold exceeds the total available weight). The policy would permanently lock the account, so `set_policy` rejects it. |
| `12` | `SinglePointOfFailure` | The policy is satisfiable only when one specific signer participates: removing that signer makes the policy unsatisfiable. Re-submit with `allow_single_point_of_failure = true` to accept this risk explicitly. |

## `incentive-pool`

| Error Code (u32) | Variant Name | Description |
|---|---|---|
| `1` | `NotInitialized` | The contract has not been initialized yet. |
| `2` | `AlreadyInitialized` | The contract is already initialized; double-initialization is rejected. |
| `3` | `NoPendingTransfer` | No admin transfer is pending. |
| `4` | `ContractPaused` | The contract is paused; state-changing calls are rejected until an admin calls `unpause`. |
| `5` | `InvalidRegistryWiring` | The configured attester-registry address is invalid or unreachable. |
| `6` | `InvalidToken` | The configured token address is invalid or unreachable. |
| `7` | `InsufficientPoolBalance` | The pool does not hold enough tokens to cover the requested payout. |
| `8` | `WorkItemAlreadyApproved` | This work item has already been approved. |
| `9` | `WorkItemNotApproved` | This work item has not been approved by the approver. |
| `10` | `WorkItemAlreadyClaimed` | This work item has already been claimed (replay protection). |
| `11` | `AttesterNotAllowlisted` | The claiming attester is not currently allowlisted. |
| `12` | `AttesterClaimCapExceeded` | The payout would exceed the per-attester cumulative claim cap. |
| `13` | `PayoutCapExceeded` | The payout would exceed the per-claim cap. |
| `14` | `TransferFailed` | The token transfer call returned an error. |
| `15` | `NonPositiveAmount` | A non-positive amount was provided where a positive amount is required. |
| `16` | `ArithmeticOverflow` | A cumulative counter update would overflow or underflow `i128`. |
| `17` | `WorkItemExpired` | The work item's approval has expired; it can only be swept. |
| `18` | `WorkItemNotExpired` | `sweep_expired` was called on a work item that has not expired yet. |
| `19` | `WorkItemCancelled` | The work item was cancelled; it cannot be claimed or re-approved. |
| `20` | `InvalidApprovalTtl` | The requested approval TTL is zero or exceeds the configured maximum. |
| `21` | `Unauthorized` | The caller is neither the approver nor the admin. |
| `22` | `ReconciliationRequired` | The pool's token balance diverged from internal accounting; `claim` is blocked until the admin calls `resolve_drift`. |
| `23` | `TokenBalanceMismatch` | A token transfer moved a different amount than requested. |
| `24` | `VestingGrantNotFound` | No vesting grant exists for the supplied grant id. |
| `26` | `NothingToClaim` | Nothing has vested yet, or the vested amount was already fully claimed (#848). |
| `27` | `VestingGrantForfeited` | The grant was forfeited (e.g. attester removed for cause) and its unvested remainder can no longer be claimed. |
| `28` | `InvalidVestingSchedule` | The vesting schedule is invalid: zero total, zero duration, a cliff longer than the duration, or a start in the past. |
| `30` | `InputTooLong` | A `String` or `Bytes` parameter exceeds its documented maximum length (`MAX_METADATA_BYTES`, see `docs/storage-cost.md`). |
| `31` | `InvalidInputCharset` | A `String` or `Bytes` parameter contains characters outside printable ASCII. |
| `33` | `RecipientCannotReceive` | The payout recipient cannot currently receive the pool token (revoked trustline authorization); see `can_receive` (#847). |
| `34` | `WorkItemHeld` | The payout is held pending dispute resolution over its backing attestation; it resumes once the dispute clears (#849). |
| `35` | `AttestationNotActive` | The attester has no active (unrevoked, unwithdrawn) attestation for the record hash backing the work item (#849). |
| `36` | `EpochBudgetExceeded` | The approval would exceed the epoch-budget cap in force for the current epoch (#846). |
| `37` | `InvalidEpochConfig` | Epoch length or budget is invalid (zero / negative). |
| `38` | `NoPendingEpochConfig` | No pending epoch configuration exists. |
| `39` | `DelayNotElapsed` | The admin delay for the pending epoch change has not elapsed. |
| `40` | `BatchSizeInvalid` | The batch is empty or larger than `MAX_BATCH_APPROVALS`. |
| `41` | `DuplicateWorkItemInBatch` | The same work item appears twice in one batch. |
| `42` | `ScheduleEntryNotFound` | No payout-rate entry exists for the requested schedule cell. |
| `43` | `NoPendingScheduleChange` | No pending payout-rate change exists for the schedule cell. |
| `44` | `TimelockNotElapsed` | The payout-rate timelock has not elapsed yet. |
| `45` | `PayoutNotEligible` | The attester is allowlisted but currently ineligible for payouts (probation). |
| `46` | `TouchTooSoon` | `touch` was called within `TOUCH_MIN_INTERVAL` of the previous call. |
| `47` | `DependencyError` | A cross-contract dependency trapped or returned an unexpected type. |
| `48` | `WorkItemAttesterRotated` | The work item was approved for a rotated-away key; re-approve it under the successor key via `reapprove_rotated_work_item` (#675). |

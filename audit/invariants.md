# Invariants

Each property the contracts must uphold, numbered so auditors, issues, and
tests can refer to it (for example "breaks INV-AR-3"). The **Checked by**
column maps each invariant to the unit tests (`test.rs`), property tests
(`fuzz_test.rs`, proptest), and integration tests that check it. No formal
proofs exist yet. A **gap** marks an invariant with no dedicated test;
auditors should give those extra attention.

Test paths are relative to `contracts/<crate>/src/`.

## Global (both registries)

| ID | Invariant | Checked by |
|---|---|---|
| INV-G-1 | `initialize` succeeds at most once; a second call returns `AlreadyInitialized`. | attester-registry `test.rs::initialize_twice_fails` |
| INV-G-2 | Every admin-only function requires the current admin's auth and fails with `NotInitialized` before `initialize`. | `test.rs::add_attester_without_admin_auth_fails`, `add_attester_before_initialize_fails`, `update_attester_info_without_admin_auth_fails`, attestation-registry `test.rs::set_attester_registry_by_non_admin_fails`, `revoke_attestation_without_admin_auth_fails`, `test_initialize_auth_matrix` |
| INV-G-3 | Admin transfer is two-step: only the proposed address can accept, and only while a proposal is pending. | both `test.rs::propose_admin_by_non_admin_fails`, `accept_admin_by_wrong_address_fails`, `accept_admin_with_no_pending_proposal_fails`, `successful_admin_transfer_flow`; attester-registry `second_propose_admin_call_overwrites_pending_proposal` |
| INV-G-4 | `upgrade` requires admin auth. | both `test.rs::upgrade_without_admin_auth_fails`, `upgrade_with_admin_auth_succeeds` |
| INV-G-5 | `migrate` requires admin auth, runs only when stored `SchemaVersion < SCHEMA_VERSION`, and is otherwise a no-op error. | both `test.rs::migrate_without_admin_auth_fails`, `migrate_is_noop_when_schema_current`, `migrate_runs_when_schema_behind` |
| INV-G-6 | `get_schema_version` returns the stored schema version, defaulting to 1 for pre-versioning deployments. | attester-registry `test.rs::get_schema_version_succeeds` |
| INV-G-7 | Every documented error code and event exists in the contract, and every contract error and event is documented. | attestation-registry `test.rs::test_error_codes_are_documented`, `test_contract_events_are_documented`; `make conformance` |
| INV-G-8 | `get_interface` reports the contract kind, `INTERFACE_VERSION`, feature list, schema version, and event version; `INTERFACE_VERSION` is bumped on every breaking interface change. | each contract's `test.rs::get_interface_reports_*`; `scripts/conformance/check_snapshot.py` |

## attester-registry (INV-AR)

| ID | Invariant | Checked by |
|---|---|---|
| INV-AR-1 | `is_attester(a)` is true if and only if `a` was added, has not been removed since, and is not suspended. | `fuzz_test.rs::is_attester_matches_model_after_any_op_sequence`; `test.rs::is_attester_false_before_allowlisting`, `remove_attester_revokes_allowlisting` |
| INV-AR-2 | Adding an existing attester is idempotent and does not consume cap. | `fuzz_test.rs::add_attester_is_idempotent_for_is_attester`; `test.rs::re_adding_an_existing_attester_does_not_consume_cap` |
| INV-AR-3 | The attester count never exceeds `max_attesters` through an add; lowering the cap never evicts. | `test.rs::add_attester_beyond_cap_fails`, `removing_an_attester_frees_cap_slot`, `lowering_max_attesters_below_current_count_does_not_evict`; `large_test.rs::large_attester_allowlist_load` |
| INV-AR-4 | Batch add and remove are bounded by `BATCH_LIMIT` and are all-or-nothing. | `test.rs::batch_add_rejects_over_limit`, `batch_remove_rejects_over_limit`, `batch_add_is_all_or_nothing`, `batch_remove_is_all_or_nothing` |
| INV-AR-5 | Metadata can only be updated for a current attester, by the admin, while not paused. | `test.rs::update_attester_info_on_unknown_attester_fails`, `update_attester_info_on_removed_attester_fails`, `update_attester_info_without_admin_auth_fails`, `update_attester_info_while_paused_fails` |
| INV-AR-6 | `get_attester_status` agrees with `is_attester` and `get_attester_info`. | `test.rs::get_attester_status_reports_metadata_and_suspension_consistently`, `get_attester_status_for_removed_attester_is_none`, `get_attester_status_for_unknown_attester_is_none` |
| INV-AR-7 | While paused, no allowlist mutation succeeds. | `test.rs::update_attester_info_while_paused_fails`, `add_attester_while_paused_fails`, `remove_attester_while_paused_fails`, `suspend_attester_while_paused_fails`, `batch_add_while_paused_fails`, `batch_remove_while_paused_fails` |
| INV-AR-8 | Persistent entries and the instance have their TTL extended on write, so live state is not archived under normal use. | `test.rs::add_attester_extends_instance_and_entry_ttl`, `update_attester_info_extends_entry_ttl`, `check_invariants_reports_ttl_below_threshold` |
| INV-AR-9 | Bond accounting reconciles: `sum(bonds) + slashed_unswept == token.balance(contract)`; `bond_reconcile()` reports this and `check_invariants()` covers it. | `bond_test.rs::bond_reconcile_matches_token_balance`, `check_invariants_covers_bond_accounting`; `bond_fuzz_test.rs::bond_accounting_invariant_holds_over_any_op_sequence` |
| INV-AR-10 | Deposit, withdraw, and slash each reconcile the token balance delta against the recorded bond/slashed amounts, including for fee-charging tokens. | `bond_test.rs::deposit_checks_balance_delta`, `withdraw_checks_balance_delta`, `slash_checks_balance_delta`, `fee_on_transfer_token_reconciles`; `bond_fuzz_test.rs::bond_accounting_invariant_holds_over_any_op_sequence` |
| INV-AR-11 | Slashed funds are held as `slashed_unswept` until swept by the authorized sweeper to the documented destination; only that authority can sweep. | `bond_test.rs::slash_destination_is_recorded`, `sweep_by_unauthorized_caller_fails`, `sweep_by_authorized_caller_succeeds` |
| INV-AR-12 | Probation exit is objective and permissionless: `try_promote(a)` succeeds only when the versioned policy criteria (attestations, tenure, zero upheld disputes, no revocations) are met, and emits `ProbationCompleted`. | `probation_test.rs::try_promote_succeeds_when_criteria_met`, `try_promote_fails_when_criteria_unmet`, `try_promote_is_permissionless`, `admin_can_extend_probation` |
| INV-AR-13 | Promotion criteria are versioned in a policy struct; changing the policy version does not retroactively alter already-promoted attesters. | `probation_test.rs::policy_version_is_reported`, `promotion_uses_policy_at_promotion_time` |
| INV-AR-14 | The probation promotion data flow is acyclic: counters are updated through narrow hooks or event-sourced receipts with no circular cross-contract calls. | documented call graph in `docs/specs/attester-probation.md`; `probation_test.rs::promotion_call_graph_has_no_cycles` |
=======

## attestation-registry (INV-AT)

| ID | Invariant | Checked by |
|---|---|---|
| INV-AT-1 | `attest` succeeds only with the attester's own auth and only if the configured attester-registry reports `is_attester(attester) == true` at call time. | `test.rs::attest_by_allowlisted_attester_succeeds`, `attest_by_non_allowlisted_attester_fails`, `attest_without_attester_auth_fails`, `test_attest_auth_matrix` |
| INV-AT-2 | A suspended or removed attester cannot create new attestations. | `test.rs::suspended_attester_cannot_attest_end_to_end`, `removed_attester_cannot_attest_end_to_end` |
| INV-AT-3 | `attest` never panics on any 32-byte `record_hash`, before or after `initialize`. | `fuzz_test.rs::attest_never_panics_on_arbitrary_record_hash`, `attest_before_initialize_never_panics`, `repeated_attest_on_same_hash_never_panics` |
| INV-AT-4 | `get_attestation` returns the latest attestation; history holds at most `MAX_HISTORY` entries in chronological order. | `test.rs::re_attest_overwrites_previous_attestation`, `get_attestation_history_returns_all_attestations`, `attestation_history_is_bounded`, `get_attestation_history_boundary_at_max_history` |
| INV-AT-5 | After `revoke_attestation(h)`, neither `get_attestation(h)` nor `get_attestation_history(h)` reports the revoked attestation. | `test.rs::revoke_attestation_happy_path`, `revoke_attestation_clears_get_attestation_history` |
| INV-AT-6 | `initialize` only accepts a contract address that implements `is_attester`. | `test.rs::initialize_rejects_non_contract_address`, `initialize_rejects_unrelated_contract_without_is_attester`, `initialize_accepts_real_attester_registry` |
| INV-AT-7 | `set_attester_registry` requires admin auth and emits `AttesterRegistryRepointed`. | `test.rs::set_attester_registry_by_admin_succeeds`, `set_attester_registry_by_non_admin_fails`, `set_attester_registry_before_initialize_fails` |
| INV-AT-8 | While paused, `attest` fails with `ContractPaused`. | `test.rs::attest_while_paused_fails_with_contract_paused` |
| INV-AT-9 | Every successful `attest` emits exactly one attestation event. | `test.rs::attest_emits_event` |
| INV-AT-10 | A patient can revoke an unconsumed consent grant at any time, including while paused; a later `attest` then fails with `PatientConsentRequired`. If `attest` and `revoke_consent` land in the same ledger, transaction order decides. | `test.rs::revoke_consent_blocks_subsequent_attest`, `revoke_consent_works_while_paused` |
| INV-AT-11 | A record's quorum requirement is snapshotted at its first attestation; later policy changes do not alter its verdict until an explicit, event-emitting `reevaluate_record`. | `test.rs::quorum_policy_change_does_not_flip_existing_verdict` |
| INV-AT-12 | `set_record_class` fails with `RecordClassLocked` once the record has any attestation or co-attestation. | `test.rs::set_record_class_rejected_once_attested` |
| INV-AT-13 | Version chains: (1) at most one successor per hash; (2) acyclic; (3) a predecessor must be attested, active (not withdrawn) and not revoked at link time; (4) revoking or withdrawing a middle node leaves its successors' links and attestations unchanged, and verifiers walk lineage via the bounded `get_record_lineage`. | `test.rs::version_chain_has_no_forks_or_cycles_and_lineage_is_bounded`, `version_link_rejects_withdrawn_predecessor` |

## incentive-pool (INV-IP)

| ID | Invariant | Checked by |
|---|---|---|
| INV-IP-1 | Vesting grants vest linearly after the cliff; `claim_vested` pays exactly the vested-but-unclaimed amount, with rounding never overpaying. | `vesting_test.rs::linear_vesting_after_cliff`, `claim_pays_vested_unclaimed_only`, `rounding_never_overpays`; `fuzz_test.rs::vesting_claim_never_exceeds_vested` |
| INV-IP-2 | On removal for cause, only the admin/guardian can `forfeit` the unvested remainder, which returns to the pool. | `vesting_test.rs::forfeit_returns_unvested_to_pool`, `forfeit_by_unauthorized_caller_fails` |
| INV-IP-3 | Reserved liabilities include unvested and unclaimed grant amounts, so `withdraw` cannot drain them and solvency holds. | `vesting_test.rs::withdraw_cannot_drain_reserved_vesting`, `solvency_holds_with_vesting_grants`; `fuzz_test.rs::solvency_holds_with_vesting_over_any_op_sequence` |
=======

## multisig-account (INV-MS)

| ID | Invariant | Checked by |
|---|---|---|
| INV-MS-1 | Construction rejects a zero threshold, a threshold above the signer count, and duplicate signers, and never panics outside `panic_with_error!`. | `test.rs::zero_threshold_is_rejected`, `zero_signers_and_zero_threshold_is_rejected`, `threshold_above_signer_count_is_rejected`, `duplicate_configured_signer_is_rejected`; `fuzz_test.rs::construction_never_panics_on_arbitrary_inputs` |
| INV-MS-2 | `__check_auth` succeeds only with at least `threshold` valid signatures from distinct registered signers over the exact payload. | `test.rs::one_of_one_signer_authorizes`, `two_of_three_signers_authorize`, `three_of_five_signers_authorize`, `fewer_than_threshold_is_rejected`, `unknown_signer_is_rejected`, `signature_for_another_payload_is_rejected`; `fuzz_test.rs::valid_signatures_authorize`, `insufficient_signatures_rejected` |
| INV-MS-3 | Signatures must be strictly ascending by public key, so a signer cannot be counted twice. | `test.rs::duplicate_signature_is_rejected`, `same_signer_appearing_twice_in_signatures_is_rejected`, `signatures_out_of_order_are_rejected`; `fuzz_test.rs::out_of_order_signatures_rejected` |
| INV-MS-4 | The number of signatures is bounded by the signer count (budget-exhaustion protection). | `test.rs::too_many_signatures_is_rejected` |
| INV-MS-5 | Successful auth extends the instance TTL, so the account is not archived while in use. | `test.rs::check_auth_extends_ttl_on_success` |
| INV-MS-6 | The multisig can administer both registries end to end. | `integration_test.rs::multisig_address_administers_both_registries` |
| INV-MS-7 | `set_policy` rejects any `SignerPolicy` whose combined `weight_threshold`, `minimum_signers`, and `role_requirements` cannot be satisfied by the configured signers, returning a typed error instead of bricking the account. | `test.rs::set_policy_rejects_unsatisfiable_weight_threshold`, `set_policy_rejects_unsatisfiable_role_requirements`, `set_policy_accepts_satisfiable_policy`; `fuzz_test.rs::policy_satisfiability_matches_brute_force_oracle` |
| INV-MS-8 | `set_policy` rejects a policy that hinges on a single signer (one signer whose absence makes it unsatisfiable) unless `allow_single_point_of_failure` is set. | `test.rs::set_policy_rejects_single_point_of_failure`, `set_policy_allows_single_point_of_failure_with_override` |

## incentive-pool (INV-IP)

| ID | Invariant | Checked by |
|---|---|---|
| INV-IP-1 | Solvency: the pool token balance is at least `total_reserved`. | `test.rs::check_invariants_reports_balance_below_reserved` |
| INV-IP-2 | Accounting: `total_paid <= total_deposited`. | `test.rs::check_invariants_reports_paid_above_deposited` |
| INV-IP-3 | Epoch approvals never exceed the epoch cap (`epoch_approved <= epoch_cap`). | `test.rs::check_invariants_reports_approved_above_cap` |
| INV-IP-4 | `schedule_version` is monotonically non-decreasing across schedule updates. | `test.rs::check_invariants_reports_schedule_version_regression` |
| INV-IP-5 | Pause and role consistency: pause state and role assignments are mutually consistent (no privileged action while paused, roles only held by configured addresses). | `test.rs::check_invariants_reports_pause_role_inconsistency` |
| INV-IP-6 | `check_invariants()` is read-only, stays within the read budget, and returns the shared `InvariantReport` shape from `lafiya-contract-common`. | `test.rs::check_invariants_is_read_only`, `check_invariants_within_read_budget`; `benches/` read-budget benchmark; watchdog and status probes consume it |

## Commitment scheme (optional scope)

| ID | Invariant | Checked by |
|---|---|---|
| INV-C-1 | The Rust and TypeScript LRC-1 implementations produce identical commitments for every published test vector. | `crates/lafiya-commitment` tests, `crates/lafiya-commitment/reference-ts/lrc1.test.ts`, `vectors/lrc1-test-vectors.json` |
| INV-B-1 | A batch is identified by `(attester, root)`; anchoring a root never changes the attester of another attester's batch. | `anchor_batch_same_root_by_second_attester_does_not_squat` |
| INV-B-2 | `anchor_batch` charges `leaf_count` rate-limit and probation units and rejects `leaf_count > MAX_BATCH_LEAVES`. | `anchor_batch_rejects_too_many_leaves` |
| INV-B-3 | A leaf is reported revoked iff its batch or its leaf bit was revoked by the attester or a Revoker. | `batch_leaf_and_whole_batch_revocation` |
| INV-C-2 | A consent token is accepted at most once, before `expires_at`, only for the attester, network and contract it was signed for; the patient address is never persisted. | `consent_token_is_single_use_and_bound` |

# Known-Issues Register

Security-relevant issues that are already known, so auditors do not spend
time re-reporting them. For each, we ask auditors to **confirm or deny**
the stated status rather than file it as a new finding. Anything that
shows impact beyond what is described here is a new finding.

The `issues/` directory holds the original write-ups from the internal
pre-audit review.

| ID | Issue | Status | Confirm or deny |
|---|---|---|---|
| KI-1 | SEC-03: `MultisigAccount::__check_auth` ignores `auth_contexts`, so a threshold of signatures authorizes any invocation ([issues/09](../issues/09-multisig-ignores-auth-contexts-unscoped-authorization.md)) | **Accepted risk** — [ADR 0007](../docs/adr/0007-unscoped-multisig-authorization.md) | Is the risk limited to what ADR 0007 describes, given the multisig only administers the two registries? |
| KI-2 | ARCH-02: a removed or suspended attester's past attestations still verify on-chain ([issues/05](../issues/05-attestation-revocation-semantics-undefined.md)) | **Accepted** — [ADR 0006](../docs/adr/0006-attestation-revocation-semantics.md); verifiers must check current status and revocation | Is ADR 0006's verifier-side check sufficient, and can it be bypassed? |
| KI-3 | SEC-01: unbounded signature list in `__check_auth` could exhaust the budget ([issues/07](../issues/07-multisig-unbounded-signature-list-budget-dos.md)) | **Fixed** — signatures above the signer count are rejected (`TooManySigners`) | Is the bound sufficient for the largest supported signer set? |
| KI-4 | SEC-02: multisig never extended its TTL ([issues/08](../issues/08-multisig-account-no-ttl-extension-bricking-risk.md)) | **Fixed** — `__check_auth` extends the instance TTL | Can the account still be archived if it is idle longer than the bump amount? |
| KI-5 | ARCH-01: attester-registry never called `extend_ttl` ([issues/04](../issues/04-attester-registry-missing-ttl-extension-policy.md)) | **Fixed** — writes extend persistent and instance TTLs | Are there read-only paths through which live state can expire? |
| KI-6 | ARCH-03: attestation-registry could not repoint its attester-registry ([issues/06](../issues/06-attestation-registry-no-registry-repoint-path.md)) | **Fixed** — `set_attester_registry` (admin-only) | Unlike `initialize`, `set_attester_registry` does not check that the new address implements `is_attester`. Is that exploitable beyond an admin error (which would make every `attest` fail)? |
| KI-7 | Single admin can upgrade to arbitrary Wasm before multisig handover | **Accepted risk** — [ADR 0003](../docs/adr/0003-single-admin-initial-model.md) | — |
| KI-8 | `revoke_attestation` on an unknown hash returns `NotInitialized` instead of `AttestationNotFound` | **Appears resolved** — `revoke_attestation` returns `AttestationNotFound` for an unknown hash (`attestation-registry/src/lib.rs`, `revoke_attestation`). The cited test `revoke_attestation_for_unknown_hash_returns_not_initialized` no longer exists in the tree. Remove from the register, or re-add with a test if the behaviour is still wrong | Confirm the current error code, and that no client relies on the old one |
| KI-9 | Several invariants have no dedicated test: INV-G-4, INV-G-5, INV-AR-4, INV-AR-8, INV-AT-2, INV-AT-8 are **gap**, and INV-AR-7 is partial (marked in [invariants.md](invariants.md)) | **Open** | — |
| KI-11 | Session-key rebinding: `delegate_session_key` overwrites the `SessionKey(session_pk)` record without checking its current owner, so an allowlisted attester can take over a key delegated by another attester. The original attester then cannot revoke it with `revoke_session_key` (`SessionNotFound`), and `revoke_all_sessions` on that attester does not invalidate it, because the record's generation is checked against the new owner's generation (`attester-registry/src/lib.rs`, `delegate_session_key`, `resolve_session`) | **Open — candidate finding, not triaged.** Not an accepted risk. Needs a decision: fix, or document as accepted | Does the session public key authorize anything on its own, and is the rebinding reachable by any allowlisted attester? |
| KI-12 | Bond accounting trusts the configured bond token. Slashed funds are held as `slashed_unswept` until `sweep_slashed` is called (`attester-registry/src/bond.rs`). Fee-on-transfer tokens are handled by balance-delta checks (INV-AR-10), but other non-standard token behaviour is not covered | **Proposed accepted risk** — needs maintainer acceptance and an [ADR 0018](../docs/adr/0018-attester-bond-and-slashing.md) confirmation | Does ADR 0018 cover the token-trust assumption, and can unswept slashed funds be stranded? |
| KI-13 | Consent revocation ordering: if `attest` and `revoke_consent` land in the same ledger, transaction order decides (INV-AT-10) | **Proposed accepted risk** — documented behaviour, needs maintainer acceptance | Is ordering-based outcome acceptable for consent revocation? |
| KI-14 | Invariant test mappings cite files that are not in the tree: `bond_test.rs`, `bond_fuzz_test.rs`, and `probation_test.rs` (attester-registry). The incentive-pool vesting invariants cited `vesting_test.rs` and functions that no longer exist, and were removed from [invariants.md](invariants.md) | **Open** — mappings must be re-verified against the tree before the freeze | — |
| KI-10 | QA-01: load tests, cost benchmarks, and docs drifted from contract behavior ([issues/10](../issues/10-docs-and-load-test-drifted-from-actual-contract-behavior.md)) | **Partially fixed** — error and event docs are now checked by `make conformance` | — |

Issues CI-01, BUILD-01, and PROC-01 in `issues/` concerned the build and
review process, not contract security, and are resolved on `main`.

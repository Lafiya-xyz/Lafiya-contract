# Audit Scope

## Commit

The audited commit is the commit hash recorded when the change freeze
starts (see [change-freeze.md](change-freeze.md)). Until then, scope is
described against `main`. Record the final value here:

| Field | Value |
|---|---|
| Repository | https://github.com/Lafiya-xyz/Lafiya-contract |
| Freeze commit | _to be filled at freeze_ |
| Final audited commit | _to be filled at audit close_ |
| Toolchain | Rust `stable` (see `rust-toolchain.toml`), target `wasm32v1-none`, `soroban-sdk` 27.0.0 |

## In scope

The on-chain contracts. Test files (`test.rs`, `*_test.rs`) are **not**
in scope for findings, but auditors should read them as specifications.

The table below was regenerated at the scoping commit (`5b3d687`). Line
counts are total lines (`wc -l`); code-line counts are regenerated at freeze.

| Crate | Files (total lines) | Total lines |
|---|---|---|
| `attester-registry` | `contracts/attester-registry/src/`: `lib.rs` (2763), `bond.rs` (793), `probation.rs` (624), `tiers.rs` (230), `storage.rs` (218), `enumeration_spike.rs` (216) | 4,844 |
| `attestation-registry` | `contracts/attestation-registry/src/`: `lib.rs` (3564), `storage.rs` (301) | 3,865 |
| `multisig-account` | `contracts/multisig-account/src/lib.rs` (1527) | 1,527 |
| `incentive-pool` ⚠ confirm in scope | `contracts/incentive-pool/src/`: `lib.rs` (2496), `accounting.rs` (356) | 2,852 |
| `facility-registry` ⚠ confirm in scope | `contracts/facility-registry/src/lib.rs` (886) | 886 |
| **Total** | | **13,974** |

⚠ `incentive-pool` and `facility-registry` are deployed contracts in this
tree but were absent from the earlier scope. Scope owners must confirm or
exclude them before the freeze; the table above assumes they are in scope.

`enumeration_spike.rs` is a spike module in the tree. Confirm whether it is
compiled into the audited Wasm before the freeze.

Regenerate code-line counts at freeze with:

```bash
tokei contracts/*/src            # or: cloc contracts/*/src
```

### `attestation-registry` layout

Logic lives in `contracts/attestation-registry/src/lib.rs` (which holds the
`#[contractimpl]` surface and the internal helpers) and `storage.rs`. Test
files (`test.rs`, `*_test.rs`, `fuzz_test.rs`) are out of scope for
findings. The interface, event, and storage snapshots under
`scripts/conformance/snapshots` must match the built contract; drift is a
finding.

### `attester-registry` session-key, bond, and consent surfaces

In scope within `contracts/attester-registry/src/`:

- Session keys (`lib.rs`): `delegate_session_key`, `revoke_session_key`,
  `revoke_all_sessions`, `list_sessions`, `SessionGeneration(attester)` and
  the generation check in `is_session_valid` / `resolve_session`,
  `MAX_SESSIONS_PER_ATTESTER` enforcement.
- Bonds (`bond.rs`, [ADR 0018](../docs/adr/0018-attester-bond-and-slashing.md)):
  `post_bond`, withdrawal, slashing, `sweep_slashed`, and `bond_reconcile`.
- Probation and tiers (`probation.rs`, `tiers.rs`).

In scope within `contracts/attestation-registry/src/lib.rs`:

- Consent-token attestation (`attest_with_consent_token`,
  `consent_token_digest`, `ConsentTokenUsed` replay marker, `consume_consent`).

### Source size budget

A CI check warns when any contract source file exceeds the configured
line budget (see `scripts/`). The budget is a review aid, not a security
property.

Also in scope, as configuration:

- `Cargo.toml` release profile (`overflow-checks = true`, `panic = "abort"`).
- `Cargo.lock` (dependency pinning of `soroban-sdk`).

## Optional (separate engagement or best-effort)

Off-chain components that affect whether a verdict is trusted, but that do
not hold or move on-chain state:

| Component | Path | Why it matters |
|---|---|---|
| Record commitment (LRC-1) | `crates/lafiya-commitment` | Canonicalization bugs could make two records share a commitment ([ADR 0008](../docs/adr/0008-record-commitment-canonicalization.md)) |
| Admin CLI | `crates/lafiya-cli` | Builds admin transactions |
| RPC resilience | `crates/lafiya-rpc-resilience` | Transaction retry and recovery ([ADR 0011](../docs/adr/0011-rpc-provider-failover-and-transaction-recovery.md)) |
| Release manifest and conformance tooling | `scripts/*.py`, `scripts/conformance/` | Decide whether a release is "compatible" |
| Deploy and upgrade scripts | `scripts/*.sh` | Operator-run upgrade flow |

## Out of scope

- `lafiya-web` and other sibling repositories.
- The Stellar network, Soroban host, `soroban-sdk`, and RPC providers.
- Generated TypeScript bindings in `bindings/` (generated from the Wasm;
  drift is checked by `make conformance`).
- Documentation, except where it states a security property.

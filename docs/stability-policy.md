# Interface Stability and Deprecation Policy

This policy covers what external consumers (`lafiya-web`, indexers, verifier
SDKs, operators) can rely on across Lafiya contract releases, and how
contributors make a breaking change. [ADR-0010](adr/0010-release-manifest-and-compatibility.md)
defines the release manifest and the machinery for checking compatibility.
This document defines the **rules** that machinery enforces.

Lafiya is **pre-alpha** (`0.x`). Under SemVer, a `0.MINOR` bump may break
things. We still follow the deprecation windows below from now on so
consumers can build habits and tooling around them. From `1.0.0` they are a
hard commitment.

## Surfaces

| Surface | Versioning | Breaking change examples | Deprecation window | How signalled |
| --- | --- | --- | --- | --- |
| **Contract functions** (`#[contractimpl]`) | Contract `workspace_version` (SemVer, ADR-0010). A per-contract `interface_version` is planned in [#443](https://github.com/Lafiya-xyz/Lafiya-contract/issues/443) | Removing or renaming a function; changing argument order or types, return type, error set, or `require_auth` semantics | At least **1 minor release** that ships both the old and new function | `CHANGELOG.md`, `get_interface().features` (once #443 lands), release manifest |
| **Contract storage** (`DataKey`, `#[contracttype]`) | `SCHEMA_VERSION` per contract | Reordering, removing, or renumbering any `DataKey` variant or struct field. **Never allowed**, because it corrupts reads of existing data | n/a. Any schema change needs a migration (`migrate()`) | `SCHEMA_VERSION` bump, `CHANGELOG.md`, and a `Schema-Impact:` trailer on the commit that changes storage |
| **Events** | Event name plus positional `#[topic]` fields (ADR-0010 §2). A per-event `event_version` is planned | Removing an event; adding, removing, or reordering `#[topic]` fields; removing or retyping a data field | At least **2 minor releases** emitting the old shape (or both shapes) | [`events.md`](events.md), the event catalog ([#442](https://github.com/Lafiya-xyz/Lafiya-contract/issues/442)), and `events[].compatibility` in the release manifest |
| **Error codes** (`#[contracterror]`) | Per-contract enum, `u32` codes | Renumbering, reusing, or changing the meaning of an existing code. **Never allowed**. Add new codes at the end | Never. Retired codes stay reserved forever | [`error-codes.md`](error-codes.md) and the error catalog (#442) |
| **TypeScript bindings / SDK** (`bindings/*`) | npm SemVer (`package.json` `version`) | Any generated type or method change that follows from a breaking contract change; removing exports | Same as the contract change that caused it. The old major keeps working against old deployments | `CHANGELOG.md`, `npm deprecate` on superseded versions once packages are published ([PUBLISHING.md](../PUBLISHING.md)) |
| **CLI** (`lafiya-cli`, `scripts/*.sh`) | SemVer of the `lafiya-cli` crate | Removing or renaming a subcommand or flag; changing output formats that scripts parse | At least **1 minor release** with the old spelling still working and printing a deprecation warning to stderr | `--help` text, stderr warnings, `CHANGELOG.md` |
| **Native library crates** (`lafiya-commitment`, `lafiya-config`, `lafiya-fraud-scoring`) | Each crate's own `Cargo.toml` version (SemVer, independent of the workspace) | Removing or changing a public item, trait impl, or function signature | None required pre-1.0, but a breaking change needs a `0.MINOR` bump ([CONTRIBUTING.md](../CONTRIBUTING.md#native-crates-miri-sanitizers-and-semver-checks)) | Crate version, `CHANGELOG.md` |
| **Commitment scheme** (LRC, [ADR-0008](adr/0008-record-commitment-canonicalization.md)) | Version byte inside the commitment preimage (`VERSION_V1`, ...) | Any change to canonicalization or encoding. This always produces a **new version**, never an edit to an existing one | Old versions remain verifiable by every verifier for at least **10 years** (the lifetime of an emergency health card) | ADR-0008 or its successor ADR, new test vectors, `CHANGELOG.md` |
| **Cryptographic algorithm ids** ([ADR-0034](adr/0034-cryptographic-agility.md), `lafiya-commitment::alg`) | One-byte ids per namespace (hash, signature, KDF) | Reusing, renumbering, or changing the algorithm or parameters behind an id. **Never allowed**. Retired ids stay reserved | Activating a successor opens a dual-hash or hybrid-signature window of at least **2 minor releases**. Old algorithms remain verifiable for the 10-year card lifetime unless actually broken | ADR-0034 registry and playbook, new test vectors, `CHANGELOG.md` |

Adding things is always allowed without a deprecation window: new functions,
new events, new trailing error codes, new appended `DataKey` variants, new
event data fields, new CLI subcommands, and new commitment versions. These
are minor releases under ADR-0010.

## Deprecation mechanics

**Decision: deprecation is documentation-only on-chain. Deprecated contract
functions do not emit a `Deprecated { fn_name }` event.**

- An event on every call to a deprecated function adds resource cost for
  every caller for the whole window, and the caller gets nothing from it. The
  people who need to know are the integrators, and they read the changelog,
  the manifest, and (once #443 lands) the interface view, not event streams.
- Deprecated functions keep working exactly as before until they are removed
  in the next allowed release.
- To deprecate a contract function, the PR must:
  1. add `/// **Deprecated since vX.Y:** use `new_fn` instead.` to its rustdoc, which flows into the contract spec and the generated bindings' JSDoc;
  2. add a `### Deprecated` entry to `CHANGELOG.md` naming the removal release;
  3. once #443 lands, remove its feature flag from `get_interface().features` in the release that removes it (not the one that deprecates it).
- CLI deprecations print `warning: <old> is deprecated and will be removed in vX.Y; use <new>` to stderr and keep a zero exit code.

### Deprecated surfaces

| Surface | Deprecated since | Replacement | Removal release | `get_interface().features` |
| --- | --- | --- | --- | --- |
| `multisig-account::set_signers(Vec<BytesN<32>>, threshold)` | `0.4.0` ([#708](https://github.com/Lafiya-xyz/Lafiya-contract/issues/708)) | `set_policy(SignerPolicy)` (or the policy-based constructor for new deployments) | `0.6.0` | `set_signers` stays listed until `0.6.0`; it is dropped from `features` in the release that removes the function, not in `0.4.0` |

`set_signers` is ed25519-only and unweighted, so it cannot express secp256r1
signers or roles. It is kept as a thin wrapper that builds a `SignerPolicy`
and runs the full `set_policy` validation, so both paths share one set of
checks; it rejects a call when the current policy holds non-ed25519 signers
or roles rather than silently dropping them. New deployments use the
policy-based constructor; the legacy `Vec<BytesN<32>>` constructor is
deprecated on the same schedule. The rustdoc, the generated bindings' JSDoc,
and `get_interface()` all mark the legacy surface deprecated.

### `multisig-account` upgrade decision

[ADR-0026](adr/0026-multisig-account-upgradeability.md) decides whether
`multisig-account` is immutable by design or upgradable under guards
([#709](https://github.com/Lafiya-xyz/Lafiya-contract/issues/709)). If the
account is upgradable, `upgrade(new_wasm)` is a contract function and follows
the rules above: the pending-upgrade state, the mandatory delay, the
announcement event, and the guardian cancellation path are part of its
interface, and the account is added to the upgrade-compatibility harness. The
watchdog alerts on pending account upgrades. If the account is immutable, the
ADR records the migration procedure and its rehearsal instead, and no
`upgrade` entry point is added.
=======

## Making a breaking change

1. Check the table above. If the change is "never allowed" (renumbering
   errors, reordering storage), redesign it as an addition instead.
2. Ship the new surface alongside the old one, and deprecate the old one as
   described above.
3. Tick **Breaking change?** in the PR template and describe the impact and
   migration path.
4. After the deprecation window, remove the old surface in a release whose
   version bump follows ADR-0010 (major from `1.0.0`, minor while `0.x`).

## Contract metadata (SEP-46)

Every contract wasm (`attestation-registry`, `attester-registry`,
`multisig-account`, `incentive-pool`) must embed these `contractmetav0` keys:

| Key | Meaning | Must equal |
| --- | --- | --- |
| `crate_version` | version | workspace `package.version` in `Cargo.toml` |
| `source_repo` | repo | `github:Lafiya-xyz/Lafiya-contract` |
| `source_rev` | commit | the commit being released (`--commit`) |
| `interface_version` | interface version | the crate's `INTERFACE_VERSION` const |
| `crate_name`, `home_domain` | identity | the `contracts/*` package name; `lafiya-xyz.github.io` |

`scripts/check_wasm_meta.py --require-all` fails if any key is missing or
empty, disagrees with Cargo or source, or a contract crate has no wasm. It runs
in `deployments-verify.yml` and `release-manifest.yml`. The release manifest
records each wasm's `meta_digest` (sha256 of the sorted `key=value` lines).
Bumping `INTERFACE_VERSION` also requires updating that contract's
`interface_version` `contractmeta!` entry (literal only; the check catches drift).

## MSRV

Reusable native library crates (`lafiya-commitment`, `lafiya-qr`, `lafiya-verification-model`,
`lafiya-rpc-resilience`) declare a minimum supported Rust version through `rust-version`,
inherited from `[workspace.package]` in the root `Cargo.toml` unless a crate overrides it.
Contract crates aren't covered: they follow the pinned Soroban toolchain in `rust-toolchain.toml`.

- Raising the MSRV of a published crate counts as a **minor** version bump (or a patch bump while
  the crate is `0.x`), never a patch release on a `1.x` line. Note it in the changelog.
- Raise the MSRV only when a dependency or language feature needs it, and keep it at least six
  months behind the latest stable Rust release.
- The `msrv` CI job checks the declared version. Update its toolchain in the same PR that changes
  `rust-version`.

## Enforcement

| Rule | Status |
| --- | --- |
| Function signature and error-set changes must update the golden spec snapshot | **Enforced locally** by `scripts/conformance/check_snapshot.py` (`make conformance`). **Not yet in CI:** [#448](https://github.com/Lafiya-xyz/Lafiya-contract/issues/448) |
| Error codes are never renumbered or reused | **Partly enforced**: `check_snapshot.py` flags any change to the error enum and `check_error_docs.py` flags code/doc mismatches (local, see #448). A strict "never reuse" check is part of the error catalog: [#442](https://github.com/Lafiya-xyz/Lafiya-contract/issues/442) |
| Event schema changes are documented and classified | **Enforced locally** by `gen_events_doc.py --check` (see #448). **Enforced on release** by the release manifest's `events[].compatibility` classification (`release-manifest.yml`, ADR-0010) |
| Events keep the old shape for 2 releases; `event_version` | **Not yet enforced**: [#442](https://github.com/Lafiya-xyz/Lafiya-contract/issues/442) |
| Function deprecation window; `interface_version` / `get_interface().features` | **Not yet enforced**: [#443](https://github.com/Lafiya-xyz/Lafiya-contract/issues/443) |
| Storage is append-only; `SCHEMA_VERSION` bump and `Schema-Impact` trailer | **Reviewer-enforced** (runbook and `DataKey` doc comments). Automated upgrade-from-every-release test: [#375](https://github.com/Lafiya-xyz/Lafiya-contract/issues/375) |
| Bindings match the contract spec | **Enforced locally** by `check_bindings_drift.py` (see #448). npm deprecation is not applicable until packages are published ([PUBLISHING.md](../PUBLISHING.md)) |
| CLI deprecation warnings and window | **Reviewer-enforced**. Consolidating the scripts into the CLI: [#402](https://github.com/Lafiya-xyz/Lafiya-contract/issues/402), full subcommand coverage: [#394](https://github.com/Lafiya-xyz/Lafiya-contract/issues/394) |
| Native crates' breaking API changes carry a version bump | **Enforced in CI** by the `Semver checks (native crates)` job (`cargo semver-checks` against the PR merge base) |
| Native library crates build on their declared `rust-version` | **Enforced in CI** by the `MSRV (library crates)` job |
| Native crates are free of undefined behaviour | **Nightly, non-blocking**: Miri and sanitizers in `native-crates-nightly.yml`; failures are tracked in an issue |
| Commitment encodings are only ever added as new versions | **Reviewer-enforced** under ADR-0008. Cross-implementation vectors in CI: [#387](https://github.com/Lafiya-xyz/Lafiya-contract/issues/387) |
| Consumers can check a release against their requirements | **Available** through `scripts/check_manifest_compatibility.py` (ADR-0010), which consumers run in their own CI |

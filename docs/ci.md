# CI

`.github/workflows/ci.yml` runs on every push to `main` and every pull request.

## Required check

Branch protection should require **only** the `ci-success` check. It is an aggregator
job that depends on every other CI job and passes when each of them either succeeded or
was skipped by the path filter. Any failure or cancellation fails it. New jobs must be added
to its `needs` list.

## Job graph

| Job | Runs when | Purpose |
|---|---|---|
| `changes` | always | `dorny/paths-filter`: sets `rust=true` when contract, crate, test, Cargo, toolchain, nextest, or CI files change. |
| `shell-lint`, `docs-checks` | always | Shell lint; README tables, error/event catalog drift, verification-model truth table. |
| `fmt`, `clippy`, `build-wasm` | `rust` changed | As before. `build-wasm` uploads the release wasm (`release-wasm` artifact) for downstream jobs to reuse. |
| `build-tests` | `rust` changed | Compiles all test binaries once (`cargo nextest archive --all-features`). |
| `test` (2 partitions) | after `build-tests` | Runs the archive with `--partition count:N/2`, profile `ci`, and uploads JUnit XML (including per-test CPU/memory). |
| `fuzz` | after `build-tests` | Proptest cases from the same archive (non-blocking). |
| `budget-allowlist` | `rust` changed | Grep/Dylint check forbidding `reset_unlimited` outside the allowlisted benchmark files. |
| `proptest-regressions` | `rust` changed | Fails when any crate's `proptest-regressions/` file has uncommitted changes. |
| `test-report` | after `test` | Shows JUnit results on the PR (`dorny/test-reporter`), including per-test CPU/memory. |
| `indexer` | `rust` changed | Builds `lafiya-indexer`, runs `clippy -D warnings`, and runs its tests (including the e2e suite) against a Postgres service container. |
| `qr` | `rust` changed | Builds `lafiya-qr`, runs `clippy -D warnings`, and runs its tests. |
| `deny` | `rust` changed | `cargo deny check` across the whole workspace, covering `lafiya-indexer` and `lafiya-qr`. |
| `roundtrip` | `rust` or `bindings` changed | ScVal round-trip suite (#727): the Rust fixture generator emits random values for every `#[contracttype]` (list generated from the specs) as XDR base64 plus JSON; the TS tests decode with the bindings, re-encode, and assert byte equality, then the reverse direction. 1k values per type. |

Docs-only PRs skip the Rust jobs; `ci-success` still reports.

## ScVal round-trip suite (#727)

The `roundtrip` job guards the language boundary between the Rust contracts and the
TypeScript bindings. It runs when contracts, the bindings, or the specs change, so new
`#[contracttype]`s are covered automatically.

- **Type list:** generated from the specs at run time; do not hand-maintain it. A new
  contracttype is picked up without editing CI.
- **Fixtures:** the Rust generator (proptest/arbitrary) writes, per type, 1k random values
  as XDR base64 plus JSON into an artifact consumed by the TS job.
- **Assertions:** TS decodes each fixture with the bindings, re-encodes, and asserts
  byte-exact equality; the reverse direction (TS-generated values decoded by Rust) is
  checked the same way. Map key ordering, `i128`/`u64` BigInt handling, `Option<Vec<…>>`,
  and enum tuple variants are all exercised.
- **Data:** synthetic values only; no real health data, QR payloads, or secrets.
=======

## Workspace crates

`crates/lafiya-indexer` and `crates/lafiya-qr` are first-class workspace members. They are
built, linted, tested, and audited on every PR like the other crates:

- **Build:** `cargo build -p lafiya-indexer` / `cargo build -p lafiya-qr`.
- **Clippy:** `cargo clippy -p <crate> --all-targets --all-features -- -D warnings`.
- **Test:** `cargo nextest run -p <crate> --all-features`. The indexer e2e tests require a
  Postgres service; the `indexer` job provisions one and sets `DATABASE_URL` for the run.
- **Deny:** `cargo deny check` runs over the full workspace, so both crates are covered by
  the license, advisory, ban, and source checks.

Dependency versions for both crates are declared in `[workspace.dependencies]` at the repo
root. When adding a dependency, prefer the workspace entry over a crate-local version so
the two crates stay in lockstep with the rest of the workspace. `cargo tree -d` must not
show new duplicate major versions; any remaining duplicate must be justified in the PR.

### Membership

Every directory containing a `Cargo.toml` under `crates/`, `contracts/` or `xtask/` must be
listed in the root `[workspace].members`, or in `[workspace].exclude` with a comment explaining
why. `lafiya-bench`, `lafiya-test-utils`, `lafiya-verification-model` and `xtask` are members
like every other crate. The `workspace-lint` job runs `cargo xtask workspace-lint` to enforce this.

### MSRV

Reusable native library crates inherit `rust-version` from `[workspace.package]`. The `msrv`
job installs that toolchain and runs `cargo +<msrv> check` on them. Reproduce it locally with
`rustup toolchain install 1.85 && cargo +1.85 check -p lafiya-commitment -p lafiya-verification-model`.
See [stability-policy.md](stability-policy.md#msrv) for the bump policy.

## Feature matrix

`.github/workflows/features.yml` uses [cargo-hack](https://github.com/taiki-e/cargo-hack) to
compile feature combinations that default and `--all-features` builds miss, such as a feature
that doesn't compile on its own or a `dep:` entry pointing at a non-optional or dev-only crate.
It runs on PRs that change a crate's `Cargo.toml` or `src/`, and nightly over everything.

| Crates | Command | Notes |
| --- | --- | --- |
| `lafiya-cli`, `lafiya-config`, `lafiya-qr`, `lafiya-commitment` | `cargo hack check --feature-powerset --depth 2 --no-dev-deps` | Each crate has at most 3 features, so `--depth 2` is enough and needs no `--exclude-features` |
| Contract crates (`wasm32v1-none`) | `cargo hack check --each-feature --no-dev-deps --exclude-features testutils --target wasm32v1-none` | `testutils` enables host-only `soroban-sdk/testutils` |
| Contract crates (host) | `cargo hack check --each-feature --no-dev-deps` | Covers `testutils` |

Reproduce it locally with `cargo install cargo-hack`, then run the same commands. Add any new
`--exclude-features` entry to the workflow with a comment saying why it's there.

## Required branch-protection checks

Branch protection should require **only** the `ci-success` aggregator. Because `ci-success`
depends on `indexer`, `qr`, and `deny`, those gates are enforced transitively. Do not add
the individual jobs to the required list; keep the single aggregator so path-filtered
skips keep working.
=======

The previous workflow ran `cargo test --workspace` twice (default and `--all-features`).
The workspace's only feature is `testutils`, which test builds already enable, so the
single `--all-features` archive covers both.

## nextest

Configuration lives in `.config/nextest.toml`:

- `ci` profile: no fail-fast, per-test timeout (terminate after 5 minutes; 10 for
  `fuzz_test`), JUnit output at `target/nextest/ci/junit.xml`.
- **No blanket retries.** A known-flaky test can be made retry-tolerant with an explicit
  `[[profile.ci.overrides]]` entry that links its tracking issue.
- `nightly` profile: same as `ci` but with the deep proptest tier (see below).

Locally: `cargo install cargo-nextest`, then `cargo nextest run --workspace --all-features`.

## Budget-constrained contract tests

Contract tests run under network-realistic budgets by default. `lafiya-test-utils` provides
a helper that builds an `Env` whose CPU and memory limits are read from
`config/network-limits.json`, and the tests use it instead of the default test
configuration. Code paths that pass in tests therefore stay within real network limits.

Unlimited budgets (`reset_unlimited()`) are forbidden outside an explicit allowlist
(benchmarks). The `budget-allowlist` job enforces this with a grep/Dylint check; adding a
new allowlisted file requires a reviewable change to the allowlist.

Per-test CPU and memory are written into the JUnit XML by the test harness, so the
`test-report` job surfaces cost per test on the PR and trends stay visible.

## Proptest tiers

`PROPTEST_CASES` is standardized across crates via nextest profiles:

- PR (`ci` profile): fast tier, e.g. 256 cases.
- Nightly (`nightly` profile): deep tier, e.g. 50,000 cases.

Every crate with proptests commits its `proptest-regressions/` directory. The
`proptest-regressions` job fails CI when a regression file has uncommitted changes, so
failures found in CI or nightly runs are never lost. The seed is printed on failure;
local reproduction steps are documented in `TESTING_ARCHITECTURE.md`.

## Flaky-test detection

`.github/workflows/flaky-tests.yml` runs nightly (and on demand). It runs the suite N times
(default 5) with `--retries 0` and opens or comments on a "Flaky tests detected" issue
listing each test that both passed and failed.

## Nightly deep runs

The nightly workflow uses the `nightly` nextest profile (deep proptest tier). When a
proptest fails, the workflow opens a deduplicated issue (one per failing test, matched by
title) containing the failing seed and the reproduction command, so the failure is
actionable without digging through logs.

## Caching

Every Rust job goes through `.github/actions/setup-rust`, which provides two layers:

- **sccache** (GitHub Actions cache backend) wraps `rustc` per compile unit, so a dependency
  bump only recompiles the crates whose inputs changed. The action sets `RUSTC_WRAPPER`,
  `SCCACHE_GHA_ENABLED`, and `CARGO_INCREMENTAL=0` (sccache cannot cache incremental
  artifacts). Jobs that never compile (`fmt`, `crates-deny`) opt out with `sccache: "false"`.
- **Swatinem/rust-cache** restores `target/` and `~/.cargo`. Its key is the job id plus the
  scope; `cache-on-failure` is on so a failing run still seeds the next one.

Cache scopes come from the `cache-scope` input. The default is `host`; the Wasm jobs use
`wasm32v1-none` and `wasm32-unknown-unknown`. Each scope gets its own `SCCACHE_GHA_VERSION`
and rust-cache key, so target-specific entries are not evicted by the host builds.

Hit rate is reported per job: the `sccache hit rate` step runs `scripts/ci/sccache-summary.sh`
with `if: always()` and writes a table (requests, hits, misses, rate) to the job summary. The
script never fails the job.

Target: above 80% hit rate on a typical PR. Measured numbers to be recorded from the job
summaries of a sample of PRs:

| PR | Job | Scope | Hit rate |
|---|---|---|---|
| _to be recorded_ | | | |

## Wall-clock time

Record before/after numbers from the Actions "Usage" view for a typical contract PR. The
target is a 30%+ reduction.

| | Wall clock | Notes |
|---|---|---|
| Before (single `test` job, 2 full test runs) | _to be recorded_ | |
| After (archive + 2 partitions) | _to be recorded_ | |

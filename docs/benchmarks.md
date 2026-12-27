# Benchmark history and regression bisect

`budgets/baseline.json` holds only the latest allowed state. Each PR is
compared with it, so a footprint that grows a little with every PR never
trips a per-PR threshold. The benchmark history records every commit on
`main` so that kind of drift shows up.

## Pieces

| Piece | What it does |
|---|---|
| `crates/lafiya-bench` | Harness. It loads each contract from its built `.wasm` (not from the crate), runs a fixed set of scenarios, and prints a flat JSON object. Keys look like `contract/scenario/metric`, for example `attester-registry/add_attester_loaded/cpu_instructions`. Metrics: CPU instructions, memory, ledger read/write entries and bytes, event size, and wasm size. |
| `scripts/bench_measure.sh` | Builds the contract wasm of the checkout in the current directory and runs the harness on it. |
| `scripts/bench_history.py` | `record`, `backfill`, `alerts` and `render` over the history. |
| `scripts/bench_bisect.py` | Re-runs the measurement across a commit range to find the commit that introduced a regression. |
| `budgets/trend.json` | Alert tolerances, the metrics tracked, and acknowledged increases. |
| `.github/workflows/bench-history.yml` | Runs on every push to `main`. |

The harness reads wasm, not crates, so the copy built from today's tree can
measure any older commit. A scenario whose entry point did not exist yet, or
had a different signature, is listed under `errors` and leaves a gap in that
series. It does not fail the run.

Every commit is built the same way: plain `cargo build --release`, not the
reproducible release build. Absolute numbers can differ from release
artifacts, but the series stays comparable.

## Where the data lives

Each commit gets one file, `commits/<sha>.json`, on the `bench-history` data
branch. The file holds the commit, its first-parent position on `main`, the
date, the subject, the metrics and any scenario errors. `index.html` on the
same branch is the rendered trend page. Each workflow run also uploads it as
the `bench-trend` artifact.

On its first run the workflow backfills the last 50 first-parent commits of
`main`. After that it measures only commits that are missing, normally just
the one that was pushed. To backfill further, run the workflow by hand and
set `backfill` to the number of commits. Commits that do not build are
skipped.

## Trend page

The page shows one small chart per scenario for the selected metric, a
tooltip per commit, and a table view. A scenario with an active drift alert
gets a ⚠ badge.

## Drift alerts and hysteresis

Contract metrics are deterministic, but a single PR can still bump a number
and the next one can bring it back. To keep alerts from flapping:

- **Raise:** a metric raises once it is more than `tolerance` (5%) above the
  median of its previous `lookback` (20) points for `sustain` (3)
  consecutive commits. One spike never raises. A slow drift, like +1% per
  commit, raises once it adds up.
- **Hold:** while raised, the alert keeps the reference value it raised
  against. It does not fade as the moving median catches up.
- **Clear:** the alert clears only after `sustain` consecutive commits are
  back within `clear_tolerance` (2%) of that reference. A value between 2%
  and 5% keeps the alert raised.
- **Acknowledge:** if the increase is intended, add
  `"<metric key>": "<sha>"` to `acknowledged` in `budgets/trend.json` in a
  reviewed PR. That metric's series then restarts at that commit.

The workflow keeps a single `bench-drift` issue in sync with the alerts. It
opens the issue when an alert raises, updates its body while alerts are
active, and closes it when they clear. Because of the hysteresis, the issue
changes state only when the drift itself does.

## Bisecting a regression

```bash
cargo build -p lafiya-bench
scripts/bench_bisect.py --good <sha before drift> --bad main \
  --metric attester-registry/add_attester_loaded/cpu_instructions --threshold 0.05
```

The script walks the first-parent commits of `GOOD..BAD`. Each probe gets
its own temporary worktree. The script binary-searches for the first commit
whose metric is more than `--threshold` above GOOD's value. Commits that fail
to build, or lack the metric, are skipped the way `git bisect skip` skips
them: the nearest measurable commit is probed instead, and any skipped
commit that could be the culprit is listed. Results are cached per commit.

`--measure-cmd` swaps out the build-and-measure step. The tests use it to
bisect a synthetic regression planted at a known commit, with and without
unbuildable commits around it (`scripts/tests/test_bench.py`).

To measure the current checkout without the history:

```bash
cargo build -p lafiya-bench
scripts/bench_measure.sh | jq .metrics
```

## Pull-request budget gate

`.github/workflows/bench-pr.yml` runs on pull requests that touch contracts,
crates, or the bench scripts. It measures the PR base and head with the same
harness and compares them exactly. The budgets are deterministic, so there is
no tolerance here, unlike the drift alerts above.

- The PR gets a comment with a diff table of every tracked metric that
  changed (`scripts/bench_history.py diff`).
- A metric that increases fails the check unless the PR has the
  `budget-change-approved` label. Decreases, and metrics that are added or
  removed, never fail.
- Adding the label re-runs the check. Apply it only when the increase is
  intended, and say why in the PR description.
- Fork PRs get a read-only token, so they are gated but get no comment.

Drift alerts still catch growth that is spread across many approved PRs.

## Incentive-pool disbursement batch size

`incentive-pool` has two payout paths: `claim`, which the attester signs
themselves, and `disburse`, an approver-only push that pays each work item to
its bound payout address. `disburse` is bounded by
`MAX_DISBURSE_BATCH` (see `incentive-pool/src/lib.rs`), and that number is
derived from measurement, not picked by hand.

The harness runs `incentive-pool/disburse_max_batch` at the maximum batch
size. It reports the per-call totals for CPU instructions, memory, ledger
read/write entries and bytes, and event size. The limit is the largest batch
whose per-call footprint stays inside the Soroban per-transaction budget with
headroom for the transaction envelope and the caller's own logic. The
scenario also runs at smaller sizes so the per-item cost can be read off the
series and the headroom re-checked if the guard logic changes.

Because `disburse` shares the guard function with `claim`, a change to the
caps, eligibility or replay protection moves both scenarios. If
`incentive-pool/disburse_max_batch` grows past the budget, either lower
`MAX_DISBURSE_BATCH` or acknowledge the increase in `budgets/trend.json` with
a note explaining why the larger batch still fits.

To re-measure after changing the guard logic or the batch limit:

```bash
cargo build -p lafiya-bench
scripts/bench_measure.sh | jq '.metrics | with_entries(select(.key | startswith("incentive-pool/disburse")))'
```

Compare the result with the previous commit's `commits/<sha>.json` on the
`bench-history` branch. If the per-item cost changed, recompute the largest
batch that fits and update `MAX_DISBURSE_BATCH` and this section together.

## Attestation batch size

`batch_attest` accepts at most `MAX_BATCH_SIZE` = 8 requests. That is the
largest batch whose worst case stays below 70% of every mainnet
per-transaction limit. The worst case is distinct attesters, a rate limit in
force, and every record linked to a previous version:

| Resource | Cost of `n` requests | 70% of limit | Largest `n` |
|---|---|---|---|
| Ledger entries (reads + writes) | `33n + 4` | 280 of 400 | **8** |
| Write entries | `13n` | 140 of 200 | 10 |
| Event bytes | `576n` | 11,468 of 16,384 | 19 |
| CPU instructions | 39.9M at 8, 111M at 16, 348M at 32 | 280M of 400M | 16 measured |
| Memory | 10.0 MB at 8, 26.6 MB at 16, 86.7 MB at 32 | 29.4 MB of 41.9 MB | 16 measured |

The entry and event costs are exact linear fits. CPU and memory grow faster
than linearly, so the table gives the largest measured size that fits. Records
with a full attestation history touch more entries per request and use part of
the remaining 30%.

All measurements, and how they were taken, are in
`budgets/attestation-registry-batch-attest.json`. The unit test
`batch_attest_at_max_size_stays_within_budget` ties the constant to that file
and enforces the 70% ceiling on entries and event bytes. `lafiya-bench` tracks
`attestation-registry/batch_attest_*` on every commit.

### Attester lookups

`batch_attest` calls `is_attester` once per distinct attester and remembers
the answer for the rest of the call. For a single attester that saves:

| Requests | One lookup per request | Memoized | Saved |
|---|---|---|---|
| 8 | 21.4M instructions | 16.8M | 22% |
| 32 (above the limit, for reference) | 122.1M | 101.4M | 17% |

This is below the 40% that #815 aimed for, because storage writes and the
per-request `record_attestation_receipt` call make up most of the cost. A
`Map<Address, bool>` memo measured the same as the `Vec` in use (within 0.1%).

## Worst-case cross-contract scenarios

The per-entry-point budgets in `budgets/baseline.json` are measured on
minimal state. They do not cover the fully featured attestation paths, where
`attest_with_scope` and `co_attest` call into attester-registry (allowlist,
session, probation), facility-registry (affiliation), and then do consent,
rate-limit, and quorum bookkeeping. The harness therefore also runs a set of
worst-case scenarios, all on synthetic data:

| Scenario | State it sets up |
|---|---|
| `attest_with_scope_worst_case` | Maximum co-attesters, maximum attestation history, a populated rate window, facility scope, a session key, and probation active. |
| `co_attest_worst_case` | Same populated state, driven through `co_attest` with the maximum co-attester set. |
| `attest_with_scope_loaded` / `co_attest_loaded` | The same paths with realistic (not maximum) history, as a mid-point reference. |

Each scenario measures every hot entry point: CPU instructions, memory,
ledger read/write entries and bytes, event size, and wasm size. The keys
follow the usual `contract/scenario/metric` shape, so they flow through the
history, trend page, and bisect tooling unchanged.

### Headroom target

Network limits are the ceiling, not the goal. Every worst-case scenario must
stay **at least 30% below** the network limits for CPU instructions, memory,
and ledger footprint. The regression gate in `budgets/baseline.json` enforces
this: a worst-case metric that comes within 30% of its limit fails CI, even
if it did not grow relative to the previous commit. The 30% figure leaves
room for the variance between plain `cargo build --release` and the
reproducible release build, and for future feature work on the same paths.

### Results

Worst-case results are published on the trend page alongside the minimal
scenarios, and the latest run is attached to the `bench-trend` artifact of
each workflow run. Absolute numbers are build-dependent (see above); compare
them within a series, not across builds.

### Follow-ups

Any worst-case path that exceeds the 30% headroom target gets a follow-up
issue with the profiled hot spots. Follow-ups are linked from this section
as they are filed:

- _None open at the time of writing._ When a path crosses the target, add a
  bullet here with the issue link, the scenario key, and the hot spot that
  the profile points at.

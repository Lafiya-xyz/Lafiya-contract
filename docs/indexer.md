# Event Indexer: Deployment Guide

`crates/lafiya-indexer` is the reference indexer for the Lafiya contracts. It
keeps a durable, queryable copy of contract history that contract storage
does not hold and Soroban RPC only retains for a short window (about 7 days
by default). The design rationale is in
[`architecture/event-indexing.md`](architecture/event-indexing.md); event
schemas are in [`events.md`](events.md).

## What it does

| Component | Behaviour |
|---|---|
| **Ingestion** | Polls `getEvents` for the two registry contract IDs and the incentive-pool contract ID. Each page is applied in one Postgres transaction together with the new cursor, so a crash either keeps or discards the whole page, and events already stored are never applied twice. |
| **Finality** | Records the ledger hash of every ingested ledger. On each page the hash of the resume ledger is compared with the RPC's view; on a mismatch (provider failover or restart serving a divergent tip) derived tables are rolled back to the common ancestor inside one transaction and the range is re-ingested. `finalized_ledger` is exposed in API responses. |
| **Retention guard** | Before every page, compares the resume ledger with the RPC's `oldestLedger` (`getHealth`). If history has been pruned past the checkpoint, the process **exits non-zero** with a `retention gap` error naming the missing ledger range. It never skips ahead. |
| **Backfill** | `lafiya-indexer backfill` loads archived events for ranges RPC no longer serves (see below). |
| **Storage** | `raw_events` (append-only audit copy with ledger and tx hash; UPDATE/DELETE are rejected by a trigger), `attesters`, `attestations`, `revocations`, `admin_events`, `pool_work_items`, `pool_payouts`, `pool_events`, `ledger_hashes`, `checkpoints`. Migrations run automatically on start (sqlx) and are forward-only. |
| **Reconciler** | Every `LAFIYA_RECONCILE_INTERVAL_SECS`, samples attesters and records and compares derived state with `get_attester_status` / `get_attestation` (via `simulateTransaction`). Mismatches are logged and counted in metrics. It also fills in region and license hash after `AttesterInfoUpdated`, which carries no data. Every run also verifies the attester-set commitment (ADR 0017); a mismatch has `kind="attester_set"`. |
| **API** | Read-only HTTP/JSON, keyset-paginated. Spec: `crates/lafiya-indexer/openapi.yaml`, also served at `/openapi.yaml`. |

### Attester lifecycle

The attester registry stores allowlist membership and suspension
independently, and the indexer mirrors that:

| Event | `allowlisted` | `suspended` | Region / license |
|---|---|---|---|
| `attester_added` | true | unchanged | cleared |
| `attester_suspended` | unchanged | true | unchanged |
| `attester_reinstated` | unchanged | false | unchanged |
| `attester_removed` | false | false | unchanged |
| `attester_info_updated` | unchanged | unchanged | re-read from chain |

`status` is `removed` when not allowlisted, else `suspended` when suspended,
else `active`. Re-adding a suspended attester therefore leaves it
`suspended`, matching the contract.

### Attestations

Each `attestation_recorded` is one row. The record's current attestation is
the latest one not revoked; `attestation_revoked` marks all earlier rows
revoked, because `revoke_attestation` deletes the record's whole on-chain
history.

### Incentive pool

Pool events are decoded alongside registry events and stored in three tables:

| Table | Contents |
|---|---|
| `pool_work_items` | One row per work item: submitter, attester, amount, status (`pending` / `approved` / `claimed` / `withdrawn`), and the ledger of the last state change. |
| `pool_payouts` | One row per claim or withdrawal, with the attester, amount, ledger and tx hash. |
| `pool_events` | Append-only log of every decoded pool event (approvals, claims, withdrawals, pauses, funding), used by the watchdog rules. |

An approve-claim cycle therefore produces a `pending` work item, an
`approved` work item plus an approval event, and finally a `claimed` work
item plus a payout row.

## API

| Endpoint | Query parameters |
|---|---|
| `GET /attesters` | `region`, `status` (`active` / `suspended` / `removed`), `limit`, `cursor` |
| `GET /attestations` | `attester`, `record_hash`, `limit`, `cursor` |
| `GET /records/{hash}/history` | `limit`, `cursor` |
| `GET /pool/work-items` | `attester`, `status` (`pending` / `approved` / `claimed` / `withdrawn`), `limit`, `cursor` |
| `GET /pool/payouts` | `attester`, `limit`, `cursor` |
| `GET /health` | Returns 200 with checkpoint, lag and `finalized_ledger`, 503 if Postgres is unreachable. |
| `GET /metrics` | Prometheus text format. |
| `GET /openapi.yaml` | OpenAPI 3 spec. |

List responses are `{ "items": [...], "next_cursor": "..." | null, "finalized_ledger": N }`;
pass `next_cursor` as `cursor` to get the next page. `limit` defaults to 50
(max 500). `finalized_ledger` is the highest ledger the indexer considers
final; data at or below it will not be rolled back by a reorg.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | required | Postgres connection string. |
| `LAFIYA_RPC_URL` | required | Soroban RPC endpoint. |
| `LAFIYA_ATTESTER_REGISTRY` | required | `C...` contract ID. |
| `LAFIYA_ATTESTATION_REGISTRY` | required | `C...` contract ID. |
| `LAFIYA_INCENTIVE_POOL` | none | `C...` contract ID of the incentive pool. Pool events are indexed only when set. |
| `LAFIYA_START_LEDGER` | none | First ledger to ingest on an empty database: the ledger the contracts were deployed in. Ignored once a checkpoint exists. |
| `LAFIYA_ARCHIVE_URL` | none | Galexie data lake root (`s3://...` or `gs://...`). Enables the archive source for backfill. |
| `LAFIYA_ARCHIVE_CONCURRENCY` | `4` | Ledger ranges fetched and decoded in parallel by the archive source. |
| `LAFIYA_ARCHIVE_RANGE_LEDGERS` | `100000` | Ledgers per parallel range. |
| `LAFIYA_ARCHIVE_BATCH_LEDGERS` | `64` | Ledgers per ordered commit batch. |
| `LAFIYA_ARCHIVE_MAX_IN_FLIGHT` | `8` | Decoded batches buffered ahead of the ordered committer. |
| `LAFIYA_LISTEN` | `0.0.0.0:8080` | API listen address. |
| `LAFIYA_POLL_INTERVAL_SECS` | `5` | Delay between polls once caught up. |
| `LAFIYA_PAGE_LIMIT` | `200` | `getEvents` page size. |
| `LAFIYA_RECONCILE_INTERVAL_SECS` | `300` | Reconciliation period. |
| `LAFIYA_RECONCILE_SAMPLE` | `50` | Attesters and records sampled per cycle. |
| `LAFIYA_RECONCILE_MAX_LAG` | `2` | Skip the sample while ingestion lags more ledgers than this, so in-flight changes are not reported as mismatches. |
| `LAFIYA_RETENTION_OPERATIONAL_DAYS` | `30` | Prune derived/operational rows (delivery attempts, dead letters, request logs) older than this. `0` disables pruning. |
| `LAFIYA_RETENTION_PRUNE_INTERVAL_SECS` | `3600` | How often the pruning job runs. |
| `LAFIYA_WEBHOOK_SECRET` | none | HMAC-SHA256 key for webhook signatures. Required to enable webhook delivery. |
| `LAFIYA_WEBHOOK_MAX_ATTEMPTS` | `8` | Delivery attempts before a webhook is moved to the dead-letter table. |
| `RUST_LOG` | `info` | Log filter. |

## Running

The published image is built from `crates/lafiya-indexer/Dockerfile` on a
distroless runtime, runs as a non-root user (UID 65532), and expects a
read-only root filesystem. It writes nothing to disk: all state lives in
Postgres, so the only writable mounts needed are a `tmpfs` at `/tmp`.

```sh
docker build -f crates/lafiya-indexer/Dockerfile -t lafiya-indexer .

docker run -d --name lafiya-indexer -p 8080:8080 \
  --read-only --tmpfs /tmp:rw,noexec,nosuid,size=16m \
  --user 65532:65532 \
  -e DATABASE_URL=postgres://indexer:...@db:5432/lafiya \
  -e LAFIYA_RPC_URL=https://soroban-testnet.stellar.org \
  -e LAFIYA_ATTESTER_REGISTRY=C... \
  -e LAFIYA_ATTESTATION_REGISTRY=C... \
  -e LAFIYA_START_LEDGER=<deployment ledger> \
  lafiya-indexer
```

### Docker Compose

```yaml
services:
  indexer:
    image: ghcr.io/<org>/lafiya-indexer:<version>
    read_only: true
    user: "65532:65532"
    tmpfs:
      - /tmp:rw,noexec,nosuid,size=16m
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    environment:
      DATABASE_URL: postgres://indexer:...@db:5432/lafiya
      LAFIYA_RPC_URL: https://soroban-testnet.stellar.org
      LAFIYA_ATTESTER_REGISTRY: C...
      LAFIYA_ATTESTATION_REGISTRY: C...
    ports: ["8080:8080"]
```

### Kubernetes / Helm

```yaml
spec:
  securityContext:
    runAsNonRoot: true
    runAsUser: 65532
    runAsGroup: 65532
    fsGroup: 65532
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: indexer
      image: ghcr.io/<org>/lafiya-indexer:<version>
      securityContext:
        readOnlyRootFilesystem: true
        allowPrivilegeEscalation: false
        capabilities: { drop: ["ALL"] }
      volumeMounts:
        - { name: tmp, mountPath: /tmp }
  volumes:
    - name: tmp
      emptyDir: { medium: Memory, sizeLimit: 16Mi }
```

The image contains no shell, so `kubectl exec` debugging is not available;
use logs and `/metrics` instead.

### Verifying the published image

Every release image is signed with cosign keyless (Sigstore Fulcio/Rekor),
and ships a CycloneDX SBOM and SLSA provenance attestations. Verification
is exercised in CI against the published image on each release.

```sh
IMAGE=ghcr.io/<org>/lafiya-indexer@sha256:<digest>

# Signature, pinned to this repository's workflow identity
cosign verify "$IMAGE" \
  --certificate-identity-regexp '^https://github.com/<org>/<repo>/\.github/workflows/.*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com

# CycloneDX SBOM
cosign download attestation "$IMAGE" \
  --predicate-type https://cyclonedx.org/bom | jq -r '.payload' | base64 -d | jq .

# SLSA provenance
cosign download attestation "$IMAGE" \
  --predicate-type https://slsa.dev/provenance/v1 | jq -r '.payload' | base64 -d | jq .

# Vulnerability scan gate (exceptions require justification in
# .github/trivy-exceptions.yaml)
trivy image --exit-code 1 --severity HIGH,CRITICAL "$IMAGE"
```

Always deploy by digest, not tag. Image size and CVE counts are reported on
each release.

Run one replica. Two replicas would not corrupt state, because pages and
checkpoints are transactional and idempotent, but they duplicate RPC load.
Use a restart policy (`--restart on-failure` or a Kubernetes Deployment), but
**alert on a retention-gap exit rather than letting it crash-loop silently**:
restarts cannot fix it, only a backfill can.

### Operations checklist

- Keep downtime well under the RPC retention window. The indexer resumes
  from its checkpoint after any restart shorter than that.
- Use a Postgres backup policy that matches your audit needs. `raw_events`
  is the authoritative audit copy.
- Point `/health` at your liveness probe.

### Metrics and alerts

| Metric | Suggested alert |
|---|---|
| `lafiya_indexer_lag_ledgers` | > 60 for 5 minutes (about 5 minutes behind). |
| `rate(lafiya_indexer_events_total[1m])` | Events per second, for dashboards. |
| `lafiya_indexer_event_gaps_total` | Gaps in a contract's event ordering key (see below). Any increase means the RPC dropped events. |
| `lafiya_indexer_ingest_errors_total` | Increasing steadily (RPC or database problems; retried with backoff). |
| `lafiya_indexer_reconcile_mismatches_total{kind}` | Any sustained increase: derived state disagrees with chain. |
| `lafiya_indexer_checkpoint_ledger` | Not advancing. |
| `lafiya_indexer_reorg_detected_total` | Any increase: a provider served a divergent tip; confirm the rollback completed. |
| `lafiya_indexer_reorg_last_depth_ledgers` | Rollback depth; a large or repeated value warrants investigation. |
| process exit with `retention gap` | Page immediately: backfill needed. |

### Reorg runbook

A reorg is handled automatically: the indexer rolls back to the common
ancestor and re-ingests. Manual intervention is only needed if
`reorg_detected_total` keeps increasing without `checkpoint_ledger`
advancing, which means the configured RPC providers disagree persistently.
In that case pin `LAFIYA_RPC_URL` to a single trusted provider, restart, and
verify `/health` reports a `finalized_ledger` that advances.

## Backfill from archived history

RPC `getEvents` only serves roughly the last 7 days. A cold start after a
longer outage, or a brand-new deployment that must index from the deployment
ledger, therefore needs an **archive source**: a copy of ledger history that
predates the RPC retention window. The indexer models this as an
`EventSource` implementation (`crates/lafiya-indexer/src/rpc.rs`) that yields
the same event objects as `getEvents`, so the archive and live RPC paths share
one ingestion pipeline.

### Archive source: Galexie data lake

`ArchiveSource` (`crates/lafiya-indexer/src/ingest.rs`) reads
`LedgerCloseMeta` records from a Galexie data lake on S3 or GCS and extracts
the contract events for the configured contract IDs. It is selected with
`LAFIYA_ARCHIVE_URL` (for example `s3://my-bucket/galexie/` or
`gs://my-bucket/galexie/`); credentials come from the standard cloud SDK
environment (`AWS_*` / `GOOGLE_APPLICATION_CREDENTIALS`), never from indexer
configuration. Each object is streamed, not downloaded whole, and the
extracted events are shaped exactly like `getEvents` results so they flow
through the same decoding and storage path.

| Variable | Default | Meaning |
|---|---|---|
| `LAFIYA_ARCHIVE_URL` | none | Data lake root (`s3://...` or `gs://...`). Enables `ArchiveSource`. |
| `LAFIYA_ARCHIVE_CONCURRENCY` | `4` | Number of ledger ranges fetched and decoded in parallel. |
| `LAFIYA_ARCHIVE_RANGE_LEDGERS` | `100000` | Size of each parallel ledger range. |
| `LAFIYA_ARCHIVE_BATCH_LEDGERS` | `64` | Ledgers per commit batch (one checkpoint interval). |
| `LAFIYA_ARCHIVE_MAX_IN_FLIGHT` | `8` | Maximum decoded batches buffered ahead of the ordered committer. |

Throughput is bounded by `LAFIYA_ARCHIVE_CONCURRENCY` and
`LAFIYA_ARCHIVE_MAX_IN_FLIGHT`; raise them until the database write path
saturates. Decoding is parallel, but **commits are ordered**: batches are
applied to Postgres strictly in ledger order, and a batch is only committed
once every earlier ledger has been committed. A slow or failed range therefore
stalls the committer rather than letting later ledgers overtake it, and a
crash leaves the database at the last contiguous committed ledger.

### Choosing and trusting a data source

An archive is only usable if its data can be **verified against checkpoint
hashes**. Ledger history is committed to by the Stellar network's history
archive checkpoints (every 64 ledgers, hashed into a Merkle tree). A source
that cannot be checked against those hashes is refused: the backfill aborts
with an `unverifiable archive` error rather than importing unproven data.

| Source | How to verify | Notes |
|---|---|---|
| **Galexie data lake** (your own or a provider's) | Checkpoint hashes are part of the lake; `stellar-etl` exports carry ledger sequence and close time. | Preferred: full history, self-hostable, verifiable end to end. |
| **Stellar Hubble** ([BigQuery](https://developers.stellar.org/docs/data/analytics/hubble)) | Cross-check exported ledger ranges against published checkpoint hashes for the same ledgers. | Convenient, but you are trusting a third party's ETL; spot-check hashes. |
| **Captive-core history source** | Native checkpoint verification. | Heaviest to operate; use when you must not trust any third party. |

Rules of thumb:

- Prefer a source whose checkpoint hashes you can verify yourself. If you
  must use a third-party export, verify at least the first and last ledger of
  every exported range, plus a random sample in between.
- Pin the archive to the **same network passphrase** as the RPC endpoint. A
  testnet export verified against mainnet checkpoints will fail verification.
- Record the archive's provenance (provider, export date, ledger range) next
  to the database so a rebuild can be reproduced.

### Export format

The `backfill` command reads **newline-delimited JSON** where each line is a
`getEvents` event object:

```json
{"id":"0000000429496733696-0000000000","ledger":100,"ledgerClosedAt":"2026-01-01T00:00:00Z","contractId":"C...","txHash":"...","topic":["<base64 ScVal>", "..."],"value":"<base64 ScVal>","inSuccessfulContractCall":true}
```

`id` must be the RPC event id (`<19-digit TOID>-<10-digit event index>`),
which sorts in chain order. When exporting from Hubble, filter on the two
contract IDs and on successful contract events, then map the table's ledger,
transaction and operation columns into this shape. Check the column names
against the current Hubble schema.

### Procedure

1. Export all events for the two contracts from the deployment ledger up to
   a ledger `N` that RPC still retains (`oldestLedger` from `getHealth`).
2. On an empty database (or one whose checkpoint is before the export's
   first ledger), run:

   ```sh
   lafiya-indexer backfill --file events.ndjson --through-ledger N
   ```

   `--through-ledger` declares the export complete through ledger `N`, so
   live ingestion resumes at `N + 1`. Without it, ingestion resumes right
   after the last exported event.
3. Start `lafiya-indexer run`. If `N + 1` has already been pruned by RPC, it
   exits with a retention-gap error: export a later `N` and repeat.

The backfill refuses to run behind an existing checkpoint, because derived
state must be built in chain order. To rebuild from scratch, drop the
database and backfill again.

### Resumable and parallel range backfill

Backfill is **resumable**: progress is recorded per ledger range, so an
interrupted backfill continues from the last committed range instead of
restarting. It is also **parallelizable by ledger range**: split the export
into contiguous ranges (for example 100k ledgers each, or
`LAFIYA_ARCHIVE_RANGE_LEDGERS` for the archive source) and backfill them
concurrently. Ranges are applied in chain order per range; the checkpoint is
only advanced across a range once every earlier range is complete, so a
partially backfilled database is never treated as caught up.

### Verified handoff to live RPC

The switch from archive to live RPC happens at a **verified ledger boundary**:
the backfill's `--through-ledger N` must be at or before the RPC's current
`oldestLedger`, and the first live page starts at `N + 1`. The indexer
verifies that the archive's last ledger and the RPC's first served ledger are
contiguous (no gap, no overlap) before it begins live ingestion. If the
boundary cannot be verified, it refuses to hand off and exits non-zero.

The handoff is recorded as a checkpoint, so a restart after the switch resumes
from RPC without re-reading the archive. Verification compares the ledger hash
of the last archived ledger (from the archive's checkpoint metadata) with the
hash the RPC reports for the same ledger; a mismatch aborts the handoff with a
`handoff hash mismatch` error naming the ledger, and nothing is committed past
the last verified ledger. The archive's checkpoint hashes are also checked
against the network's published history-archive checkpoints (every 64 ledgers)
as ranges are committed, so an archive that disagrees with the network is
refused with an `unverifiable archive` error.

### Cost of a full backfill

These are order-of-magnitude figures for a full backfill from the deployment
ledger; measure against your own archive before committing to a plan.

| Resource | Rough cost | Notes |
|---|---|---|
| **Bandwidth** | Tens of GB for a full-history export of two contracts; dominated by the archive download, not the indexer. | Stream the export; do not materialise the whole lake locally. |
| **Storage** | The Postgres database is small (events for two contracts); the archive copy is the large item. | `raw_events` is the authoritative audit copy; size backups accordingly. |
| **Time** | Hours to a day for a full history, depending on archive throughput and parallelism. | Parallel ranges cut wall-clock time roughly linearly until the database write path saturates. |

## High-availability deployment

Multiple replicas are supported: one replica is the **leader** (the only
active ingester) and the rest are **followers** that serve reads. Leadership
is coordinated with a Postgres advisory lock / lease table, and checkpoint
updates carry a **fencing token** so a stale writer is rejected rather than
interleaving writes. `/health` reports `leader` or `follower` and the current
lag.

- **Failover time:** a follower takes over within one lease period after the
  leader stops renewing (measure and record the observed value for your
  deployment; it is bounded by the lease TTL, not by RPC latency).
- **Exactly-once:** killing the leader mid-page is safe because each page and
  its checkpoint commit in one transaction; the new leader resumes from the
  last committed checkpoint.

### Kubernetes example

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: lafiya-indexer
spec:
  replicas: 2            # one leader, one follower
  selector:
    matchLabels: { app: lafiya-indexer }
  template:
    metadata:
      labels: { app: lafiya-indexer }
    spec:
      containers:
        - name: indexer
          image: lafiya-indexer:latest
          args: ["run"]
          env:
            - name: DATABASE_URL
              valueFrom: { secretKeyRef: { name: lafiya-indexer, key: database-url } }
            - name: LAFIYA_RPC_URL
              value: https://soroban-testnet.stellar.org
            - name: LAFIYA_ATTESTER_REGISTRY
              value: C...
            - name: LAFIYA_ATTESTATION_REGISTRY
              value: C...
          ports:
            - containerPort: 8080
          livenessProbe:
            httpGet: { path: /health, port: 8080 }
          readinessProbe:
            httpGet: { path: /health, port: 8080 }
```

## Performance

API latency is bounded by keyset pagination and covering/partial indexes
added in migrations (online-safe, `CONCURRENTLY`). The supported filter sets
are covered by indexes; no supported query performs a sequential scan on the
large tables.

- **p99 latency budget:** propose and record the agreed budget in the PR that
  changes query plans or indexes; the CI performance smoke test asserts it on
  a smaller synthetic dataset.
- **Synthetic dataset:** 10M attestations across 50k attesters with realistic
  skew, used to capture `EXPLAIN (ANALYZE, BUFFERS)` for every endpoint
  filter set.
=======

## Tests

```sh
# Unit tests (no database needed)
cargo test -p lafiya-indexer

# Database tests: restart/resume, retention-gap, backfill, API, reorg rollback
DATABASE_URL=postgres://postgres:pg@localhost:5432/postgres cargo test -p lafiya-indexer

# End to end against a local quickstart (deploys contracts, drives a scenario,
# indexes it, and asserts the API equals contract state)
docker run -d -p 8000:8000 stellar/quickstart:testing --local --enable rpc
DATABASE_URL=postgres://postgres:pg@localhost:5432/postgres crates/lafiya-indexer/tests/e2e.sh
```

Database tests create an isolated schema per test and are skipped when
`DATABASE_URL` is unset.

## Schema migrations

Migrations live in `crates/lafiya-indexer/migrations/` and are embedded in the
binary (`sqlx::migrate!`). They run automatically on start and via
`lafiya-indexer migrate`. The discipline is **forward-only and zero-downtime**:

- **Forward-only.** A migration that has shipped is never edited or deleted;
  sqlx records a checksum and refuses to run a changed file. Fix a mistake with
  a new migration. There are no `down` migrations: recovery is restore-from-
  backup, not rollback.
- **Zero-downtime.** The old binary keeps serving while the new one starts, so
  every migration must be compatible with the previous release:
  1. *Expand* — add nullable columns, new tables, new indexes. Never rename or
     drop in the same release that stops using them.
  2. *Migrate* — backfill in bounded batches outside the migration transaction
     (a separate `lafiya-indexer` command or a one-off SQL script), never a
     single `UPDATE` over a large table.
  3. *Contract* — drop the old column/table in a later release, after no
     deployed binary reads it.
- **Locking.** Migrations run inside a transaction, so `CREATE INDEX
  CONCURRENTLY` is not allowed there. Add indexes on large tables as a separate
  non-transactional step (`-- no-transaction` header) or accept the brief
  `SHARE` lock on small tables only. Never take `ACCESS EXCLUSIVE` on
  `raw_events` or `attestations` for longer than a metadata change.
- **Defaults.** `ADD COLUMN ... NOT NULL DEFAULT` rewrites the table on
  Postgres < 11 and takes a lock; add the column nullable, backfill, then set
  `NOT NULL` with a validated constraint.
- **Lint.** `squawk` runs in CI on every migration file (see
  `.github/workflows/ci.yml`, job `migrations-lint`). It rejects blocking
  operations, unvalidated constraints, and unsafe type changes.
- **Test harness.** `crates/lafiya-indexer/tests/migrations.rs` applies the
  full migration set to a seeded Postgres (the CI `postgres:16` service) and
  then exercises the API, so a migration that breaks a query fails CI. Run it
  with `DATABASE_URL` set; it is skipped otherwise, like the other database
  tests.

## Event sequence numbers (gap detection)

Events are ordered by the RPC event id, `<19-digit TOID>-<10-digit event
index>`, which sorts in chain order. The contracts no longer keep a global
event counter in instance storage: a shared counter would serialize every
event-emitting call against every other one under parallel execution, and
each increment would rewrite the whole instance entry.

Gap detection therefore works on the ordering key rather than on a contract
counter:

- Within a page, event ids must be strictly increasing. A non-increasing id
  logs an error and increments `lafiya_indexer_event_gaps_total`.
- Across pages, the first id of a page must be greater than the last id of
  the previous page for the same contract. A jump that skips whole ledgers is
  reported as a gap; the indexer does not attempt to infer how many events
  were lost, only that the range is incomplete.
- The tracker is in-memory: after a restart the first event per contract only
  seeds it, so a gap that falls exactly across a restart is not reported.
- Events without a well-formed id (emitted before this schema, or by other
  contracts) are ignored.
- **Compatibility (stability policy):** event data no longer carries a
  trailing `seq` field. Consumers that decoded it should switch to the event
  id; consumers that decode the data map positionally or strictly by field
  count must accept the removal of the trailing `seq` field.
- **Cost:** no contract storage is read or written to order events.

## Status list epochs

`attestation-registry` publishes its bitstring status list as
`(epoch, index, bits, segment_hash)` segments plus a root per epoch. The
indexer stores `status_list_segments` and `status_list_roots` keyed by
`epoch`, and only serves a root together with the segments of the same epoch,
so a verifier never sees a segment set that is inconsistent with the root it
trusts.

- A root is only stored once the contract has activated it; segments for an
  epoch that never got a root are retained but not served as current.
- Revocation is monotonic across epochs: a bit, once set, stays set in later
  epochs unless an explicit `unrevoke` event clears it. The indexer applies
  `unrevoke` events in chain order and records them in `revocations`.
- Old epochs stay readable until their retention TTL passes, so in-flight
  verifications are not broken. Offline snapshots embed the epoch they were
  taken at.

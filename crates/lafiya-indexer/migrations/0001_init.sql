-- Ingestion checkpoint. `cursor` is the last RPC `getEvents` cursor; when it
-- is NULL, ingestion restarts from `ledger` via `startLedger` (set after a
-- backfill that is known to be complete through `ledger - 1`).
CREATE TABLE checkpoints (
    name       TEXT PRIMARY KEY,
    cursor     TEXT,
    ledger     BIGINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Immutable audit copy of every ingested contract event. `id` is the RPC
-- event id, whose zero-padded form sorts in chain order.
CREATE TABLE raw_events (
    id               TEXT PRIMARY KEY,
    contract_id      TEXT NOT NULL,
    ledger           BIGINT NOT NULL,
    ledger_closed_at TIMESTAMPTZ NOT NULL,
    tx_hash          TEXT NOT NULL,
    name             TEXT,
    topics           TEXT[] NOT NULL,
    value            TEXT NOT NULL,
    decoded          JSONB NOT NULL,
    ingested_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX raw_events_ledger_idx ON raw_events (ledger);

CREATE FUNCTION raw_events_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'raw_events is append-only';
END
$$;
CREATE TRIGGER raw_events_append_only
    BEFORE UPDATE OR DELETE ON raw_events
    FOR EACH ROW EXECUTE FUNCTION raw_events_append_only();

-- Attester lifecycle. The contract stores allowlist membership and the
-- suspension flag independently (`add_attester` does not clear a
-- suspension; `remove_attester` does), so both flags are tracked and the
-- status is derived from them.
--
-- The columns below mirror the full post-state carried by the
-- `AttesterStateChanged` event so the indexer can rebuild this table purely
-- from events (no storage reads):
--   * status      <- derived from allowlisted/suspended (see generated column)
--   * tier        <- `tier`
--   * region      <- `region`
--   * probation   <- `probation`
--   * info_hash   <- `info_hash` (metadata hash; supersedes `license_hash`)
--   * seq         <- `seq` (monotonic per-attester generation)
-- `license_hash` is retained for backward compatibility with the legacy
-- `AttesterInfoUpdated` path; `info_hash` is the canonical metadata hash.
CREATE TABLE attesters (
    address           TEXT PRIMARY KEY,
    allowlisted       BOOLEAN NOT NULL,
    suspended         BOOLEAN NOT NULL,
    status            TEXT GENERATED ALWAYS AS (
        CASE WHEN NOT allowlisted THEN 'removed'
             WHEN suspended THEN 'suspended'
             ELSE 'active' END
    ) STORED,
    tier              TEXT,
    region            TEXT,
    probation         BOOLEAN NOT NULL DEFAULT false,
    info_hash         TEXT,
    -- Monotonic per-attester generation from `AttesterStateChanged.seq`.
    -- Used to order/ignore stale events and to detect gaps during replay.
    seq               BIGINT NOT NULL DEFAULT 0,
    license_hash      TEXT,
    -- Set by `AttesterInfoUpdated` (which carries no data); cleared once the
    -- reconciler has read the new info from chain.
    info_stale        BOOLEAN NOT NULL DEFAULT false,
    first_seen_ledger BIGINT NOT NULL,
    updated_ledger    BIGINT NOT NULL,
    updated_event_id  TEXT NOT NULL
);
CREATE INDEX attesters_region_status_idx ON attesters (region, status);
CREATE INDEX attesters_status_idx ON attesters (status);
CREATE INDEX attesters_tier_idx ON attesters (tier);
CREATE INDEX attesters_info_hash_idx ON attesters (info_hash);

-- One row per `AttestationRecorded`. The current attestation for a record is
-- the latest row whose `revoked_event_id` is NULL.
CREATE TABLE attestations (
    event_id         TEXT PRIMARY KEY,
    record_hash      TEXT NOT NULL,
    attester         TEXT NOT NULL,
    attested_at      BIGINT NOT NULL,
    ledger           BIGINT NOT NULL,
    tx_hash          TEXT NOT NULL,
    revoked_event_id TEXT,
    -- Ledger at which the entry's TTL currently expires. Bumped by
    -- `extend_attestation_ttl`; never lowered (the contract rejects
    -- shortening), so the indexer can track the maximum observed horizon.
    expires_at_ledger BIGINT,
    -- Set by `AttestationTtlExtended`; the latest extension event for the
    -- record wins. NULL when no extension has been observed.
    ttl_extended_event_id TEXT
);
CREATE INDEX attestations_record_idx ON attestations (record_hash, event_id);
CREATE INDEX attestations_attester_idx ON attestations (attester, event_id);
-- Watchdog queries scan for entries approaching expiry.
CREATE INDEX attestations_expiry_idx ON attestations (expires_at_ledger)
    WHERE revoked_event_id IS NULL;

-- TTL extension events, one row per `AttestationTtlExtended`. Kept separate
-- from `attestations` so the full extension history is auditable.
CREATE TABLE attestation_ttl_extensions (
    event_id          TEXT PRIMARY KEY,
    record_hash       TEXT NOT NULL,
    caller            TEXT NOT NULL,
    previous_expiry   BIGINT,
    new_expiry        BIGINT NOT NULL,
    ledger            BIGINT NOT NULL,
    tx_hash           TEXT NOT NULL
);
CREATE INDEX attestation_ttl_extensions_record_idx
    ON attestation_ttl_extensions (record_hash, event_id);

-- Quorum policy per record class and the aggregated distinct-attester count
-- for each record. `attester_count` counts distinct attesters with a live
-- (non-revoked) attestation; the contract enforces the distinct-attester
-- rule, so a repeated attestation from the same attester is a no-op.
CREATE TABLE quorum_policies (
    record_class   TEXT PRIMARY KEY,
    required_count INTEGER NOT NULL CHECK (required_count >= 1),
    updated_ledger BIGINT NOT NULL,
    updated_event_id TEXT NOT NULL
);

CREATE TABLE record_quorum (
    record_hash    TEXT PRIMARY KEY,
    record_class   TEXT NOT NULL,
    attester_count INTEGER NOT NULL DEFAULT 0,
    -- Derived: attester_count >= policy.required_count at last update.
    satisfied      BOOLEAN NOT NULL DEFAULT false,
    updated_ledger BIGINT NOT NULL,
    updated_event_id TEXT NOT NULL
);
CREATE INDEX record_quorum_class_idx ON record_quorum (record_class, satisfied);

-- Patient-initiated dispute overlay. Keyed by record hash and the patient
-- signer; disputes never delete the underlying attestation. `cleared_*`
-- columns are set when an attester or admin clears the dispute.
CREATE TABLE disputes (
    record_hash       TEXT NOT NULL,
    signer            TEXT NOT NULL,
    raised_event_id   TEXT NOT NULL,
    raised_ledger     BIGINT NOT NULL,
    raised_tx_hash    TEXT NOT NULL,
    reason_hash       TEXT,
    cleared_event_id  TEXT,
    cleared_ledger    BIGINT,
    cleared_by        TEXT,
    PRIMARY KEY (record_hash, signer)
);
CREATE INDEX disputes_open_idx ON disputes (record_hash)
    WHERE cleared_event_id IS NULL;

-- Status-list segments (W3C Bitstring Status List style). Each segment is a
-- versioned bitstring with a signed root; `root` is the commitment verifiers
-- validate inclusion against.
CREATE TABLE status_list_segments (
    segment_id     BIGINT PRIMARY KEY,
    version        BIGINT NOT NULL,
    root           TEXT NOT NULL,
    bit_length     INTEGER NOT NULL CHECK (bit_length > 0),
    -- Encoded bitstring payload (gzip+base64) for verifier sync.
    payload        TEXT NOT NULL,
    published_ledger BIGINT NOT NULL,
    published_event_id TEXT NOT NULL
);
CREATE INDEX status_list_segments_version_idx
    ON status_list_segments (segment_id, version);

-- Signed roots over the full status-list state, so verifiers can validate a
-- cached segment set against a single signed commitment.
CREATE TABLE status_list_roots (
    event_id       TEXT PRIMARY KEY,
    root           TEXT NOT NULL,
    segment_count  INTEGER NOT NULL,
    ledger         BIGINT NOT NULL,
    tx_hash        TEXT NOT NULL
);
CREATE INDEX status_list_roots_ledger_idx ON status_list_roots (ledger);

-- Epoch-versioned status list. Segments are published per epoch and a root is
-- only activated once every segment it references is present for that epoch,
-- so verifiers always read an epoch-consistent (root, segments) pair.
ALTER TABLE status_list_segments ADD COLUMN epoch BIGINT NOT NULL DEFAULT 0;
ALTER TABLE status_list_segments ADD COLUMN segment_hash TEXT;
ALTER TABLE status_list_segments ADD COLUMN revoked_bits TEXT;
CREATE INDEX status_list_segments_epoch_idx
    ON status_list_segments (epoch, segment_id);

ALTER TABLE status_list_roots ADD COLUMN epoch BIGINT NOT NULL DEFAULT 0;
ALTER TABLE status_list_roots ADD COLUMN activated BOOLEAN NOT NULL DEFAULT false;
CREATE UNIQUE INDEX status_list_roots_epoch_idx
    ON status_list_roots (epoch) WHERE activated;

-- Explicit unrevoke path: a bit cleared across epochs is recorded here so the
-- monotonic revocation rule stays auditable.
CREATE TABLE status_list_unrevocations (
    event_id    TEXT PRIMARY KEY,
    epoch       BIGINT NOT NULL,
    segment_id  BIGINT NOT NULL,
    bit_index   INTEGER NOT NULL,
    ledger      BIGINT NOT NULL,
    tx_hash     TEXT NOT NULL
);
CREATE INDEX status_list_unrevocations_epoch_idx
    ON status_list_unrevocations (epoch, segment_id, bit_index);

-- Chain ordering keys for gap detection. `(ledger, tx_index, event_index)`
-- replaces the contract's global event sequence as the ordering key; the
-- columns are nullable until backfilled from RPC event ids.
ALTER TABLE raw_events ADD COLUMN tx_index BIGINT;
ALTER TABLE raw_events ADD COLUMN event_index BIGINT;
CREATE INDEX raw_events_order_idx
    ON raw_events (ledger, tx_index, event_index);

CREATE TABLE revocations (
    event_id    TEXT PRIMARY KEY,
    record_hash TEXT NOT NULL,
    ledger      BIGINT NOT NULL,
    tx_hash     TEXT NOT NULL
);
CREATE INDEX revocations_record_idx ON revocations (record_hash, event_id);
CREATE INDEX revocations_ledger_idx ON revocations (ledger, event_id);

-- Administration events (admin transfer, pause/unpause, upgrade, registry
-- repointing, initialization) with their decoded topic fields.
CREATE TABLE admin_events (
    event_id    TEXT PRIMARY KEY,
    contract_id TEXT NOT NULL,
    name        TEXT NOT NULL,
    fields      JSONB NOT NULL,
    ledger      BIGINT NOT NULL,
    tx_hash     TEXT NOT NULL
);

-- Incentive-pool work items. One row per `WorkItemCreated`; the mutable
-- columns are maintained from the pool's lifecycle events (approval,
-- claim, withdrawal, cancellation).
CREATE TABLE work_items (
    work_item_id      TEXT PRIMARY KEY,
    pool_id           TEXT NOT NULL,
    attester          TEXT NOT NULL,
    amount            NUMERIC(38, 0) NOT NULL,
    status            TEXT NOT NULL,
    created_ledger    BIGINT NOT NULL,
    created_event_id  TEXT NOT NULL,
    approved_ledger   BIGINT,
    approved_event_id TEXT,
    claimed_ledger    BIGINT,
    claimed_event_id  TEXT,
    updated_ledger    BIGINT NOT NULL,
    updated_event_id  TEXT NOT NULL
);
CREATE INDEX work_items_pool_status_idx ON work_items (pool_id, status);
CREATE INDEX work_items_attester_idx ON work_items (attester, work_item_id);

-- One row per pool payout (claim) with the ledger it was observed at.
CREATE TABLE payouts (
    event_id       TEXT PRIMARY KEY,
    pool_id        TEXT NOT NULL,
    work_item_id   TEXT NOT NULL,
    attester       TEXT NOT NULL,
    amount         NUMERIC(38, 0) NOT NULL,
    ledger         BIGINT NOT NULL,
    tx_hash        TEXT NOT NULL,
    ledger_closed_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX payouts_pool_idx ON payouts (pool_id, event_id);
CREATE INDEX payouts_attester_idx ON payouts (attester, event_id);
CREATE INDEX payouts_work_item_idx ON payouts (work_item_id);

-- Pool administration events (pause/unpause, funding, approvals and
-- withdrawals) with their decoded topic fields.
CREATE TABLE pool_events (
    event_id    TEXT PRIMARY KEY,
    contract_id TEXT NOT NULL,
    name        TEXT NOT NULL,
    fields      JSONB NOT NULL,
    ledger      BIGINT NOT NULL,
    tx_hash     TEXT NOT NULL
);
CREATE INDEX pool_events_name_ledger_idx ON pool_events (name, ledger);

-- Ledger hash tracking for reorg detection. Every ingested ledger records
-- the hash reported by the provider so continuity can be verified on each
-- page and derived state rolled back to a common ancestor on divergence.
CREATE TABLE ledger_hashes (
    ledger      BIGINT PRIMARY KEY,
    ledger_hash TEXT NOT NULL,
    ingested_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE raw_events ADD COLUMN ledger_hash TEXT;
ALTER TABLE checkpoints ADD COLUMN ledger_hash TEXT;
ALTER TABLE checkpoints ADD COLUMN finalized_ledger BIGINT;
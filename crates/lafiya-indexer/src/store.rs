//! Postgres storage: applying event pages atomically with the checkpoint.

use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

use crate::decode::{cursor_ledger, decode, DecodeError, LafiyaEvent, RawEvent};
use crate::metrics;

/// Default number of rows deleted per batch by [`prune`].
pub const PRUNE_BATCH_SIZE: i64 = 500;
/// Default maximum number of batches [`prune`] will run per table per call.
pub const PRUNE_MAX_BATCHES: i64 = 20;
/// Default retention window (in seconds) for operational tables.
pub const DEFAULT_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
/// Maximum delivery attempts before a delivery is dead-lettered.
pub const MAX_DELIVERY_ATTEMPTS: i32 = 8;
/// Base backoff (seconds) for the first retry; doubles per attempt.
pub const BACKOFF_BASE_SECS: i64 = 5;
/// Cap on the exponential backoff (seconds).
pub const BACKOFF_MAX_SECS: i64 = 60 * 60;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

const LIVE: &str = "live";

/// Advisory lock key identifying the single active ingester. Chosen as a
/// fixed, application-specific constant so replicas agree on it.
pub const LEADER_LOCK_KEY: i64 = 0x6c616669_7961_0001;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// Last RPC cursor, or `None` to resume from `ledger` via `startLedger`.
    pub cursor: Option<String>,
    pub ledger: u32,
    /// Hash of the ledger checkpoint covering `ledger`, when known. Used to
    /// verify archive data against the chain and to hand off archive -> live.
    pub checkpoint_hash: Option<String>,
    /// Monotonically increasing fencing token; stale writers are rejected.
    pub fencing_token: i64,
    /// Ledger hashes observed for this page, persisted atomically with the
    /// checkpoint by [`apply_page`].
    pub ledger_hashes: Vec<LedgerHash>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    /// The stored ledger hash for `ledger` differs from the one the provider
    /// served: the chain tip diverged and derived state must be rolled back.
    #[error("ledger {ledger} hash mismatch: stored {stored}, provider {observed}")]
    Reorg {
        ledger: u32,
        stored: String,
        observed: String,
    },
    /// An event carried a (contract, topic, version) triple that the generated
    /// schema does not recognize. It is quarantined in `raw_events_unknown`
    /// rather than dropped; this error is only returned when the quarantine
    /// write itself fails.
    #[error("failed to quarantine unknown event {event_id}: {source}")]
    Quarantine {
        event_id: String,
        #[source]
        source: sqlx::Error,
    },
}

/// A ledger hash recorded at ingest time, used to verify chain continuity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerHash {
    pub ledger: u32,
    pub hash: String,
    /// Hash of the preceding ledger, when the provider supplied it.
    pub prev_hash: Option<String>,
}

/// A status-list segment published for a specific epoch.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StatusListSegment {
    pub epoch: i64,
    pub segment_index: i64,
    pub bits: Vec<u8>,
    pub segment_hash: String,
    pub ledger: i64,
    pub event_id: String,
}

/// A status-list root activated for a specific epoch.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StatusListRoot {
    pub epoch: i64,
    pub root: String,
    pub segment_count: i64,
    pub ledger: i64,
    pub event_id: String,
}

/// A work item in the incentive pool.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct WorkItem {
    pub id: String,
    pub attester: String,
    pub amount: i64,
    pub status: String,
    pub created_ledger: i64,
    pub updated_ledger: i64,
}

/// A payout from the incentive pool.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Payout {
    pub id: String,
    pub work_item_id: String,
    pub attester: String,
    pub amount: i64,
    pub ledger: i64,
    pub tx_hash: String,
}

/// A push-delivery subscription. Filters are optional; `None` matches all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub id: i64,
    pub url: String,
    pub secret: String,
    pub contract_id: Option<String>,
    pub event_type: Option<String>,
    pub attester: Option<String>,
    pub active: bool,
}

/// A delivery claimed for sending.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Delivery {
    pub id: i64,
    pub subscription_id: i64,
    pub event_id: String,
    pub url: String,
    pub secret: String,
    pub attempts: i32,
}

/// Retention configuration for [`prune`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Delete deliveries/dead letters older than this many seconds.
    pub retention_secs: i64,
    /// Rows deleted per batch (bounded lock duration).
    pub batch_size: i64,
    /// Maximum batches per table per call.
    pub max_batches: i64,
}

impl Default for Retention {
    fn default() -> Self {
        Retention {
            retention_secs: DEFAULT_RETENTION_SECS,
            batch_size: PRUNE_BATCH_SIZE,
            max_batches: PRUNE_MAX_BATCHES,
        }
    }
}

/// Rows removed by a [`prune`] call, per table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pruned {
    pub deliveries: u64,
    pub dead_letters: u64,
}

/// Exponential backoff in seconds for a given attempt count (1-based).
pub fn backoff_secs(attempts: i32) -> i64 {
    let shift = attempts.saturating_sub(1).clamp(0, 20) as u32;
    BACKOFF_BASE_SECS
        .saturating_mul(1i64 << shift)
        .min(BACKOFF_MAX_SECS)
}

pub async fn checkpoint(pool: &PgPool) -> Result<Option<Checkpoint>, sqlx::Error> {
    let row: Option<(Option<String>, i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT cursor, ledger, checkpoint_hash, fencing_token
         FROM checkpoints WHERE name = $1",
    )
    .bind(LIVE)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(cursor, ledger, checkpoint_hash, fencing_token)| Checkpoint {
        cursor,
        ledger: ledger as u32,
        checkpoint_hash,
        fencing_token,
        ledger_hashes: Vec::new(),
    }))
}

/// Try to become the single active ingester. Returns `true` if this session
/// holds the leader advisory lock. The lock is session-scoped, so it is
/// released automatically if the connection drops (leader crash).
pub async fn try_acquire_leadership(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let (acquired,): (bool,) = sqlx::query_as("SELECT pg_try_advisory_lock($1)")
        .bind(LEADER_LOCK_KEY)
        .fetch_one(pool)
        .await?;
    Ok(acquired)
}

/// Release the leader advisory lock, if held by this session.
pub async fn release_leadership(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(LEADER_LOCK_KEY)
        .execute(pool)
        .await?;
    Ok(())
}

/// Bump the fencing token and return the new value. Called by the leader when
/// it takes over so that any in-flight writes from a previous leader are
/// rejected by `apply_page`.
pub async fn bump_fencing_token(pool: &PgPool) -> Result<i64, sqlx::Error> {
    let (token,): (i64,) = sqlx::query_as(
        "INSERT INTO checkpoints (name, cursor, ledger, fencing_token)
         VALUES ($1, NULL, 0, 1)
         ON CONFLICT (name) DO UPDATE
         SET fencing_token = checkpoints.fencing_token + 1, updated_at = now()
         RETURNING fencing_token",
    )
    .bind(LIVE)
    .fetch_one(pool)
    .await?;
    Ok(token)
}

/// Width of one `raw_events` partition, in ledgers.
pub const RAW_EVENTS_PARTITION_WIDTH: i64 = 100_000;

/// First ledger of the partition that holds `ledger`.
pub fn partition_start(ledger: u32) -> i64 {
    (i64::from(ledger) / RAW_EVENTS_PARTITION_WIDTH) * RAW_EVENTS_PARTITION_WIDTH
}

/// Name of the `raw_events` partition that holds `ledger`.
pub fn partition_name(ledger: u32) -> String {
    format!("raw_events_p{:012}", partition_start(ledger))
}

/// Create the `raw_events` partition covering `ledger` if it does not exist
/// yet, and record it in `raw_events_partitions`. Idempotent and safe to call
/// on every page.
pub async fn ensure_raw_events_partition(
    tx: &mut Transaction<'_, Postgres>,
    ledger: u32,
) -> Result<(), sqlx::Error> {
    let from = partition_start(ledger);
    let to = from + RAW_EVENTS_PARTITION_WIDTH;
    let name = partition_name(ledger);
    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS {name} PARTITION OF raw_events \
         FOR VALUES FROM ({from}) TO ({to})"
    ))
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO raw_events_partitions (partition_name, ledger_from, ledger_to)
         VALUES ($1, $2, $3)
         ON CONFLICT (partition_name) DO NOTHING",
    )
    .bind(&name)
    .bind(from)
    .bind(to)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Apply `events` (in chain order) and move the checkpoint to `next`, in one
/// transaction: a crash either keeps or discards the whole page, and events
/// already in `raw_events` are never applied twice. Returns the number of
/// newly applied events.
///
/// Any ledger hashes carried by `next` (see [`Checkpoint::ledger_hashes`]) are
/// verified against stored hashes and persisted in the same transaction, so a
/// crash can never checkpoint past unpersisted hashes.
pub async fn apply_page(
    pool: &PgPool,
    events: &[RawEvent],
    next: &Checkpoint,
) -> Result<usize, StoreError> {
    let mut tx = pool.begin().await?;
    // Reject stale writers: the stored fencing token must not exceed ours.
    let current: Option<(i64,)> =
        sqlx::query_as("SELECT fencing_token FROM checkpoints WHERE name = $1 FOR UPDATE")
            .bind(LIVE)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((current,)) = current {
        if next.fencing_token < current {
            return Err(StoreError::StaleWriter {
                attempted: next.fencing_token,
                current,
            });
        }
    }
    // Verify and record ledger hashes before touching derived state so a
    // divergence aborts the whole page.
    for lh in &next.ledger_hashes {
        record_ledger_hash_tx(&mut tx, lh.ledger, &lh.hash).await?;
    }
    let mut applied = 0;
    for raw in events.iter().filter(|e| e.in_successful_contract_call) {
        let event = match decode_versioned(raw) {
            Ok(event) => event,
            Err(DecodeError::UnknownEvent { .. }) => {
                // Unknown (contract, topic, version) triples are quarantined
                // instead of dropped, atomically with the page and checkpoint.
                quarantine_unknown_event(&mut tx, raw).await.map_err(|source| {
                    StoreError::Quarantine {
                        event_id: raw.id.clone(),
                        source,
                    }
                })?;
                metrics::record_unknown_event_quarantined(&raw.contract_id);
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        // `raw_events` is partitioned by ledger range; make sure the target
        // partition exists before inserting into it.
        ensure_raw_events_partition(&mut tx, raw.ledger).await?;
        let inserted = sqlx::query(
            "INSERT INTO raw_events
                 (id, contract_id, ledger, ledger_closed_at, tx_hash, name, topics, value, decoded)
             VALUES ($1, $2, $3, $4::text::timestamptz, $5, $6, $7, $8, $9)
             ON CONFLICT (id, ledger) DO NOTHING",
        )
        .bind(&raw.id)
        .bind(&raw.contract_id)
        .bind(i64::from(raw.ledger))
        .bind(&raw.ledger_closed_at)
        .bind(&raw.tx_hash)
        .bind(event.name())
        .bind(&raw.topic)
        .bind(&raw.value)
        .bind(serde_json::to_value(&event).unwrap_or(Value::Null))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 1 {
            apply_event(&mut tx, raw, &event).await?;
            enqueue_deliveries(&mut tx, raw, &event).await?;
            applied += 1;
        }
    }
    sqlx::query(
        "INSERT INTO checkpoints (name, cursor, ledger, checkpoint_hash, fencing_token)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (name) DO UPDATE
         SET cursor = EXCLUDED.cursor, ledger = EXCLUDED.ledger,
             checkpoint_hash = EXCLUDED.checkpoint_hash,
             fencing_token = EXCLUDED.fencing_token, updated_at = now()",
    )
    .bind(LIVE)
    .bind(&next.cursor)
    .bind(i64::from(next.ledger))
    .bind(&next.checkpoint_hash)
    .bind(next.fencing_token)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(applied)
}

/// Quarantine an event whose (contract, topic, version) triple is not in the
/// generated schema. Idempotent by `(id, ledger)` so page replays do not
/// duplicate rows.
async fn quarantine_unknown_event(
    tx: &mut Transaction<'_, Postgres>,
    raw: &RawEvent,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO raw_events_unknown
             (id, contract_id, ledger, ledger_closed_at, tx_hash, topics, value, reason)
         VALUES ($1, $2, $3, $4::text::timestamptz, $5, $6, $7, $8)
         ON CONFLICT (id, ledger) DO NOTHING",
    )
    .bind(&raw.id)
    .bind(&raw.contract_id)
    .bind(i64::from(raw.ledger))
    .bind(&raw.ledger_closed_at)
    .bind(&raw.tx_hash)
    .bind(&raw.topic)
    .bind(&raw.value)
    .bind("unknown_event_version")
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Record the hash of an ingested ledger. Returns `Err(StoreError::Reorg)` if a
/// different hash was already stored for the same ledger, so the caller can
/// roll back to the common ancestor before re-ingesting.
pub async fn record_ledger_hash(
    pool: &PgPool,
    ledger: u32,
    hash: &str,
) -> Result<(), StoreError> {
    let existing: Option<String> =
        sqlx::query_scalar("SELECT hash FROM ledger_hashes WHERE ledger = $1")
            .bind(i64::from(ledger))
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(stored) = existing {
        if stored != hash {
            return Err(StoreError::Reorg {
                ledger,
                stored,
                observed: hash.to_string(),
            });
        }
    } else {
        sqlx::query("INSERT INTO ledger_hashes (ledger, hash) VALUES ($1, $2)")
            .bind(i64::from(ledger))
            .bind(hash)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Record the hash of an ingested ledger. Returns `Err(StoreError::Reorg)` if a
/// different hash was already stored for the same ledger, so the caller can
/// roll back to the common ancestor before re-ingesting.
pub async fn record_ledger_hash(
    pool: &PgPool,
    ledger: u32,
    hash: &str,
) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    record_ledger_hash_tx(&mut tx, ledger, hash).await?;
    tx.commit().await?;
    Ok(())
}

/// Verify `prev_hash` continuity for a page of ledger hashes: each entry's
/// `prev_hash` must match the hash stored for `ledger - 1` (when known), and
/// the entries themselves must chain together. Returns the first mismatch as
/// `StoreError::Continuity`.
pub async fn verify_prev_hash_chain(
    pool: &PgPool,
    hashes: &[LedgerHash],
) -> Result<(), StoreError> {
    let mut previous: Option<(u32, String)> = None;
    for entry in hashes {
        if let Some((prev_ledger, prev_hash)) = &previous {
            if entry.ledger == prev_ledger + 1 {
                if let Some(expected) = &entry.prev_hash {
                    if expected != prev_hash {
                        return Err(StoreError::Continuity {
                            ledger: entry.ledger,
                            expected: prev_hash.clone(),
                            observed: expected.clone(),
                        });
                    }
                }
            }
        }
        if let Some(expected) = &entry.prev_hash {
            if entry.ledger > 0 {
                let stored: Option<String> =
                    sqlx::query_scalar("SELECT hash FROM ledger_hashes WHERE ledger = $1")
                        .bind(i64::from(entry.ledger - 1))
                        .fetch_optional(pool)
                        .await?;
                if let Some(stored) = stored {
                    if &stored != expected {
                        return Err(StoreError::Continuity {
                            ledger: entry.ledger,
                            expected: stored,
                            observed: expected.clone(),
                        });
                    }
                }
            }
        }
        previous = Some((entry.ledger, entry.hash.clone()));
    }
    Ok(())
}

/// Rows removed by a [`rewind_to_ledger`] call, per table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rewound {
    pub raw_events: u64,
    pub attestations: u64,
    pub revocations: u64,
    pub attesters: u64,
    pub pool_work_items: u64,
    pub pool_payouts: u64,
    pub status_list_segments: u64,
    pub status_list_roots: u64,
    pub status_list_unrevocations: u64,
    pub admin_events: u64,
    pub deliveries: u64,
    pub ledger_hashes: u64,
}

/// Roll derived state back to `ledger` in a single transaction: deletes every
/// row produced by ledgers strictly greater than `ledger`, drops the recorded
/// ledger hashes past `ledger`, and resets the checkpoint to the last known
/// ledger `<= ledger` (with its cursor and hash cleared so the indexer resumes
/// from `startLedger`).
pub async fn rewind_to_ledger(
    pool: &PgPool,
    ledger: u32,
) -> Result<Rewound, sqlx::Error> {
    let target = i64::from(ledger);
    let mut tx = pool.begin().await?;
    let mut rewound = Rewound::default();

    rewound.deliveries = sqlx::query(
        "DELETE FROM deliveries WHERE event_id IN (
             SELECT id FROM raw_events WHERE ledger > $1)",
    )
    .bind(target)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    rewound.raw_events = sqlx::query("DELETE FROM raw_events WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.attestations = sqlx::query("DELETE FROM attestations WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.revocations = sqlx::query("DELETE FROM revocations WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.attesters = sqlx::query("DELETE FROM attesters WHERE updated_ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.pool_work_items = sqlx::query("DELETE FROM pool_work_items WHERE updated_ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.pool_payouts = sqlx::query("DELETE FROM pool_payouts WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.status_list_segments =
        sqlx::query("DELETE FROM status_list_segments WHERE ledger > $1")
            .bind(target)
            .execute(&mut *tx)
            .await?
            .rows_affected();

    rewound.status_list_roots = sqlx::query("DELETE FROM status_list_roots WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.status_list_unrevocations =
        sqlx::query("DELETE FROM status_list_unrevocations WHERE ledger > $1")
            .bind(target)
            .execute(&mut *tx)
            .await?
            .rows_affected();

    rewound.admin_events = sqlx::query("DELETE FROM admin_events WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    rewound.ledger_hashes = sqlx::query("DELETE FROM ledger_hashes WHERE ledger > $1")
        .bind(target)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    // Reset the checkpoint to the last known-good ledger at or below `ledger`.
    let hash: Option<String> =
        sqlx::query_scalar("SELECT hash FROM ledger_hashes WHERE ledger = $1")
            .bind(target)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query(
        "UPDATE checkpoints
         SET ledger = $2, cursor = NULL, checkpoint_hash = $3, updated_at = now()
         WHERE name = $1",
    )
    .bind(LIVE)
    .bind(target)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(rewound)
}

/// Verify that every ledger in `hashes` matches what is stored, returning the
/// first mismatch (if any) as a `StoreError::Reorg`.
pub async fn verify_ledger_hashes(
    pool: &PgPool,
    hashes: &[LedgerHash],
) -> Result<(), StoreError> {
    for expected in hashes {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT hash FROM ledger_hashes WHERE ledger = $1")
                .bind(i64::from(expected.ledger))
                .fetch_optional(pool)
                .await?;
        if let Some(stored) = stored {
            if stored != expected.hash {
                return Err(StoreError::Reorg {
                    ledger: expected.ledger,
                    stored,
                    observed: expected.hash.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Highest ledger whose hash is recorded, i.e. the last known-good tip.
pub async fn last_hashed_ledger(pool: &PgPool) -> Result<Option<u32>, sqlx::Error> {
    let ledger: Option<i64> = sqlx::query_scalar("SELECT MAX(ledger) FROM ledger_hashes")
        .fetch_one(pool)
        .await?;
    Ok(ledger.map(|l| l as u32))
}

/// Insert a status-list segment for `(epoch, segment_index)`, ignoring
/// duplicates by that key. Segments are epoch-scoped so verifiers can read a
/// root and its segments consistently.
pub async fn insert_status_list_segment(
    pool: &PgPool,
    segment: &StatusListSegment,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO status_list_segments
             (epoch, segment_index, bits, segment_hash, ledger, event_id)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (epoch, segment_index) DO NOTHING",
    )
    .bind(segment.epoch)
    .bind(segment.segment_index)
    .bind(&segment.bits)
    .bind(&segment.segment_hash)
    .bind(segment.ledger)
    .bind(&segment.event_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Activate a status-list root for `epoch`, ignoring duplicates by epoch.
pub async fn insert_status_list_root(
    pool: &PgPool,
    root: &StatusListRoot,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO status_list_roots
             (epoch, root, segment_count, ledger, event_id)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (epoch) DO NOTHING",
    )
    .bind(root.epoch)
    .bind(&root.root)
    .bind(root.segment_count)
    .bind(root.ledger)
    .bind(&root.event_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch the active root for `epoch`.
pub async fn status_list_root(
    pool: &PgPool,
    epoch: i64,
) -> Result<Option<StatusListRoot>, sqlx::Error> {
    sqlx::query_as(
        "SELECT epoch, root, segment_count, ledger, event_id
         FROM status_list_roots WHERE epoch = $1",
    )
    .bind(epoch)
    .fetch_optional(pool)
    .await
}

/// Fetch all segments for `epoch`, ordered by segment index.
pub async fn status_list_segments(
    pool: &PgPool,
    epoch: i64,
) -> Result<Vec<StatusListSegment>, sqlx::Error> {
    sqlx::query_as(
        "SELECT epoch, segment_index, bits, segment_hash, ledger, event_id
         FROM status_list_segments
         WHERE epoch = $1
         ORDER BY segment_index ASC",
    )
    .bind(epoch)
    .fetch_all(pool)
    .await
}

/// Highest epoch for which a root has been activated, if any.
pub async fn latest_status_list_epoch(pool: &PgPool) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT MAX(epoch) FROM status_list_roots")
        .fetch_one(pool)
        .await
}

/// Insert a work item, or update its status/amount if it already exists.
pub async fn upsert_work_item(
    pool: &PgPool,
    item: &WorkItem,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO pool_work_items
             (id, attester, amount, status, created_ledger, updated_ledger)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (id) DO UPDATE SET
             amount = EXCLUDED.amount,
             status = EXCLUDED.status,
             updated_ledger = EXCLUDED.updated_ledger",
    )
    .bind(&item.id)
    .bind(&item.attester)
    .bind(item.amount)
    .bind(&item.status)
    .bind(item.created_ledger)
    .bind(item.updated_ledger)
    .execute(pool)
    .await?;
    Ok(())
}

/// Insert a payout, ignoring duplicates by `id`.
pub async fn insert_payout(pool: &PgPool, payout: &Payout) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO pool_payouts
             (id, work_item_id, attester, amount, ledger, tx_hash)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(&payout.id)
    .bind(&payout.work_item_id)
    .bind(&payout.attester)
    .bind(payout.amount)
    .bind(payout.ledger)
    .bind(&payout.tx_hash)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch a work item by id.
pub async fn work_item(pool: &PgPool, id: &str) -> Result<Option<WorkItem>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, attester, amount, status, created_ledger, updated_ledger
         FROM pool_work_items WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// List work items, optionally filtered by attester, newest first.
pub async fn work_items(
    pool: &PgPool,
    attester: Option<&str>,
    limit: i64,
) -> Result<Vec<WorkItem>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, attester, amount, status, created_ledger, updated_ledger
         FROM pool_work_items
         WHERE ($1::text IS NULL OR attester = $1)
         ORDER BY created_ledger DESC, id DESC
         LIMIT $2",
    )
    .bind(attester)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// List payouts, optionally filtered by attester, newest first.
pub async fn payouts(
    pool: &PgPool,
    attester: Option<&str>,
    limit: i64,
) -> Result<Vec<Payout>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, work_item_id, attester, amount, ledger, tx_hash
         FROM pool_payouts
         WHERE ($1::text IS NULL OR attester = $1)
         ORDER BY ledger DESC, id DESC
         LIMIT $2",
    )
    .bind(attester)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Checkpoint to store after a page ending at RPC `cursor`.
pub fn checkpoint_after(cursor: &str, events: &[RawEvent], previous_ledger: u32) -> Checkpoint {
    let ledger = cursor_ledger(cursor)
        .or_else(|| events.last().map(|e| e.ledger))
        .unwrap_or(previous_ledger);
    Checkpoint {
        cursor: Some(cursor.to_string()),
        ledger,
        checkpoint_hash: None,
        fencing_token: 0,
        ledger_hashes: Vec::new(),
    }
}

/// Flags of an attester row first created by a given event.
struct NewAttester {
    allowlisted: bool,
    suspended: bool,
    info_stale: bool,
}

/// Insert an attester row, or apply `set` to the existing one.
async fn upsert_attester(
    tx: &mut Transaction<'_, Postgres>,
    raw: &RawEvent,
    attester: &str,
    new: NewAttester,
    set: &str,
) -> Result<(), sqlx::Error> {
    // `set` is one of the fixed fragments in `apply_event`, never user input.
    let sql = format!(
        "INSERT INTO attesters (address, allowlisted, suspended, info_stale,
                                first_seen_ledger, updated_ledger, updated_event_id)
         VALUES ($1, $2, $3, $4, $5, $5, $6)
         ON CONFLICT (address) DO UPDATE SET {set},
             updated_ledger = EXCLUDED.updated_ledger,
             updated_event_id = EXCLUDED.updated_event_id"
    );
    sqlx::query(&sql)
        .bind(attester)
        .bind(new.allowlisted)
        .bind(new.suspended)
        .bind(new.info_stale)
        .bind(i64::from(raw.ledger))
        .bind(&raw.id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Full post-state of an attester, as carried by `AttesterStateChanged`.
///
/// This is the authoritative source for rebuilding the `attesters` table:
/// applying it is a single upsert that overwrites every derived column, so the
/// indexer never needs to read contract storage to reconstruct state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttesterState {
    pub attester: String,
    pub status: String,
    pub tier: i32,
    pub region: Option<String>,
    pub probation: bool,
    pub info_hash: Option<String>,
    /// Monotonic per-attester generation; used to ignore out-of-order events.
    pub seq: i64,
}

/// Apply a full attester post-state in one upsert.
///
/// The `seq` guard makes replay idempotent and order-independent: a state with
/// a lower generation than the stored one is ignored, so re-ingesting an older
/// page (or a reorg replay) cannot regress the row.
async fn apply_attester_state(
    tx: &mut Transaction<'_, Postgres>,
    raw: &RawEvent,
    state: &AttesterState,
) -> Result<(), sqlx::Error> {
    let ledger = i64::from(raw.ledger);
    sqlx::query(
        "INSERT INTO attesters
             (address, status, tier, region, probation, info_hash, seq,
              allowlisted, suspended, info_stale,
              first_seen_ledger, updated_ledger, updated_event_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, $12)
         ON CONFLICT (address) DO UPDATE SET
             status = EXCLUDED.status,
             tier = EXCLUDED.tier,
             region = EXCLUDED.region,
             probation = EXCLUDED.probation,
             info_hash = EXCLUDED.info_hash,
             seq = EXCLUDED.seq,
             allowlisted = EXCLUDED.allowlisted,
             suspended = EXCLUDED.suspended,
             info_stale = EXCLUDED.info_stale,
             updated_ledger = EXCLUDED.updated_ledger,
             updated_event_id = EXCLUDED.updated_event_id
         WHERE attesters.seq IS NULL OR attesters.seq <= EXCLUDED.seq",
    )
    .bind(&state.attester)
    .bind(&state.status)
    .bind(state.tier)
    .bind(&state.region)
    .bind(state.probation)
    .bind(&state.info_hash)
    .bind(state.seq)
    // Legacy columns are derived from the authoritative status so that
    // consumers still reading them stay consistent with the new event.
    .bind(state.status == "active")
    .bind(state.status == "suspended")
    .bind(state.info_hash.is_none())
    .bind(ledger)
    .bind(&raw.id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn apply_event(
    tx: &mut Transaction<'_, Postgres>,
    raw: &RawEvent,
    event: &LafiyaEvent,
) -> Result<(), sqlx::Error> {
    let ledger = i64::from(raw.ledger);
    match event {
        // Preferred path: the event carries the full post-state, so the row is
        // rebuilt without any storage read. Emitted from every mutation.
        LafiyaEvent::AttesterStateChanged {
            attester,
            status,
            tier,
            region,
            probation,
            info_hash,
            seq,
        } => {
            let state = AttesterState {
                attester: attester.clone(),
                status: status.clone(),
                tier: *tier,
                region: region.clone(),
                probation: *probation,
                info_hash: info_hash.clone(),
                seq: *seq,
            };
            apply_attester_state(tx, raw, &state).await?;
        }
        // Legacy delta handlers: kept as a fallback for historical events that
        // predate `AttesterStateChanged`. They only patch the columns they know
        // about and leave the full-state columns untouched.
        //
        // `add_attester` resets info but keeps an existing suspension;
        // `remove_attester` clears both.
        LafiyaEvent::AttesterAdded { attester } => {
            let new = NewAttester {
                allowlisted: true,
                suspended: false,
                info_stale: false,
            };
            let set = "allowlisted = true, region = NULL, license_hash = NULL, info_stale = false";
            upsert_attester(tx, raw, attester, new, set).await?;
        }
        LafiyaEvent::AttesterRemoved { attester } => {
            let new = NewAttester {
                allowlisted: false,
                suspended: false,
                info_stale: false,
            };
            let set = "allowlisted = false, suspended = false";
            upsert_attester(tx, raw, attester, new, set).await?;
        }
        LafiyaEvent::AttesterSuspended { attester } => {
            let new = NewAttester {
                allowlisted: true,
                suspended: true,
                info_stale: false,
            };
            upsert_attester(tx, raw, attester, new, "suspended = true").await?;
        }
        LafiyaEvent::AttesterReinstated { attester } => {
            let new = NewAttester {
                allowlisted: true,
                suspended: false,
                info_stale: false,
            };
            upsert_attester(tx, raw, attester, new, "suspended = false").await?;
        }
        LafiyaEvent::AttesterInfoUpdated { attester } => {
            let new = NewAttester {
                allowlisted: true,
                suspended: false,
                info_stale: true,
            };
            upsert_attester(tx, raw, attester, new, "info_stale = true").await?;
        }
        LafiyaEvent::AttestationRecorded {
            record_hash,
            attester,
            timestamp,
        } => {
            sqlx::query(
                "INSERT INTO attestations (event_id, record_hash, attester, attested_at, ledger, tx_hash)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&raw.id)
            .bind(record_hash)
            .bind(attester)
            .bind(*timestamp as i64)
            .bind(ledger)
            .bind(&raw.tx_hash)
            .execute(&mut **tx)
            .await?;
        }
        // `revoke_attestation` deletes the record's whole history on chain.
        LafiyaEvent::AttestationRevoked { record_hash } => {
            sqlx::query(
                "INSERT INTO revocations (event_id, record_hash, ledger, tx_hash)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(&raw.id)
            .bind(record_hash)
            .bind(ledger)
            .bind(&raw.tx_hash)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "UPDATE attestations SET revoked_event_id = $1
                 WHERE record_hash = $2 AND revoked_event_id IS NULL",
            )
            .bind(&raw.id)
            .bind(record_hash)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::PoolWorkItemCreated {
            work_item_id,
            attester,
            amount,
        } => {
            sqlx::query(
                "INSERT INTO pool_work_items
                     (id, attester, amount, status, created_ledger, updated_ledger)
                 VALUES ($1, $2, $3, 'pending', $4, $4)
                 ON CONFLICT (id) DO UPDATE SET
                     amount = EXCLUDED.amount,
                     updated_ledger = EXCLUDED.updated_ledger",
            )
            .bind(work_item_id)
            .bind(attester)
            .bind(*amount as i64)
            .bind(ledger)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::PoolWorkItemApproved { work_item_id } => {
            sqlx::query(
                "UPDATE pool_work_items SET status = 'approved', updated_ledger = $1
                 WHERE id = $2",
            )
            .bind(ledger)
            .bind(work_item_id)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::PoolClaimed {
            work_item_id,
            attester,
            amount,
        } => {
            sqlx::query(
                "UPDATE pool_work_items SET status = 'claimed', updated_ledger = $1
                 WHERE id = $2",
            )
            .bind(ledger)
            .bind(work_item_id)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "INSERT INTO pool_payouts
                     (id, work_item_id, attester, amount, ledger, tx_hash)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&raw.id)
            .bind(work_item_id)
            .bind(attester)
            .bind(*amount as i64)
            .bind(ledger)
            .bind(&raw.tx_hash)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::PoolWithdrawn {
            work_item_id,
            attester,
            amount,
        } => {
            sqlx::query(
                "UPDATE pool_work_items SET status = 'withdrawn', updated_ledger = $1
                 WHERE id = $2",
            )
            .bind(ledger)
            .bind(work_item_id)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "INSERT INTO pool_payouts
                     (id, work_item_id, attester, amount, ledger, tx_hash)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&raw.id)
            .bind(work_item_id)
            .bind(attester)
            .bind(*amount as i64)
            .bind(ledger)
            .bind(&raw.tx_hash)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::PoolPaused { paused } => {
            sqlx::query(
                "INSERT INTO pool_state (contract_id, paused, updated_ledger)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (contract_id) DO UPDATE SET
                     paused = EXCLUDED.paused,
                     updated_ledger = EXCLUDED.updated_ledger",
            )
            .bind(&raw.contract_id)
            .bind(*paused)
            .bind(ledger)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::StatusListSegmentPublished {
            epoch,
            segment_index,
            bits,
            segment_hash,
        } => {
            sqlx::query(
                "INSERT INTO status_list_segments
                     (epoch, segment_index, bits, segment_hash, ledger, event_id)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (epoch, segment_index) DO NOTHING",
            )
            .bind(*epoch as i64)
            .bind(*segment_index as i64)
            .bind(bits)
            .bind(segment_hash)
            .bind(ledger)
            .bind(&raw.id)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::StatusListRootSet {
            epoch,
            root,
            segment_count,
        } => {
            sqlx::query(
                "INSERT INTO status_list_roots
                     (epoch, root, segment_count, ledger, event_id)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (epoch) DO NOTHING",
            )
            .bind(*epoch as i64)
            .bind(root)
            .bind(*segment_count as i64)
            .bind(ledger)
            .bind(&raw.id)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::StatusListUnrevoked {
            epoch,
            segment_index,
            bit_index,
        } => {
            sqlx::query(
                "INSERT INTO status_list_unrevocations
                     (event_id, epoch, segment_index, bit_index, ledger, tx_hash)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&raw.id)
            .bind(*epoch as i64)
            .bind(*segment_index as i64)
            .bind(*bit_index as i64)
            .bind(ledger)
            .bind(&raw.tx_hash)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::Admin { name, fields } => {
            sqlx::query(
                "INSERT INTO admin_events (event_id, contract_id, name, fields, ledger, tx_hash)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&raw.id)
            .bind(&raw.contract_id)
            .bind(name)
            .bind(Value::Object(fields.clone()))
            .bind(ledger)
            .bind(&raw.tx_hash)
            .execute(&mut **tx)
            .await?;
        }
        LafiyaEvent::Unknown { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_secs(1), BACKOFF_BASE_SECS);
        assert_eq!(backoff_secs(2), BACKOFF_BASE_SECS * 2);
        assert_eq!(backoff_secs(3), BACKOFF_BASE_SECS * 4);
        assert_eq!(backoff_secs(100), BACKOFF_MAX_SECS);
    }

    #[test]
    fn retention_defaults_are_bounded() {
        let r = Retention::default();
        assert!(r.batch_size > 0);
        assert!(r.max_batches > 0);
        assert!(r.retention_secs > 0);
    }

    /// The full post-state upsert is idempotent and ignores stale generations,
    /// so replaying events (or a reorg) converges on the same row.
    #[sqlx::test]
    async fn attester_state_upsert_is_monotonic(pool: PgPool) -> sqlx::Result<()> {
        MIGRATOR.run(&pool).await.unwrap();
        let raw = |id: &str, ledger: u32| RawEvent {
            id: id.into(),
            contract_id: "C".into(),
            ledger,
            ledger_closed_at: "2024-01-01T00:00:00Z".into(),
            tx_hash: "tx".into(),
            topic: vec![],
            value: Value::Null,
            in_successful_contract_call: true,
        };
        let mut tx = pool.begin().await?;
        let newer = AttesterState {
            attester: "G".into(),
            status: "active".into(),
            tier: 2,
            region: Some("af-west".into()),
            probation: false,
            info_hash: Some("h2".into()),
            seq: 2,
        };
        apply_attester_state(&mut tx, &raw("evt-2", 2), &newer).await?;
        // A stale state (lower seq) must not regress the row.
        let older = AttesterState {
            status: "suspended".into(),
            tier: 1,
            region: None,
            probation: true,
            info_hash: None,
            seq: 1,
            ..newer.clone()
        };
        apply_attester_state(&mut tx, &raw("evt-1", 1), &older).await?;
        tx.commit().await?;

        let (status, tier, region, probation, info_hash, seq): (
            String,
            i32,
            Option<String>,
            bool,
            Option<String>,
            i64,
        ) = sqlx::query_as(
            "SELECT status, tier, region, probation, info_hash, seq
             FROM attesters WHERE address = $1",
        )
        .bind("G")
        .fetch_one(&pool)
        .await?;
        assert_eq!(status, "active");
        assert_eq!(tier, 2);
        assert_eq!(region.as_deref(), Some("af-west"));
        assert!(!probation);
        assert_eq!(info_hash.as_deref(), Some("h2"));
        assert_eq!(seq, 2);
        Ok(())
    }

    /// Pruning is idempotent and bounded: a second run over an already-pruned
    /// table deletes nothing, and each call issues at most `max_batches`
    /// statements (short locks).
    #[sqlx::test]
    async fn prune_is_idempotent_and_bounded(pool: PgPool) -> sqlx::Result<()> {
        MIGRATOR.run(&pool).await.unwrap();
        let sub = create_subscription(&pool, "https://example.test/hook", "s", None, None, None)
            .await?;
        for i in 0..10 {
            sqlx::query(
                "INSERT INTO deliveries (subscription_id, event_id, created_at)
                 VALUES ($1, $2, now() - interval '30 days')",
            )
            .bind(sub)
            .bind(format!("evt-{i}"))
            .execute(&pool)
            .await?;
        }
        let retention = Retention {
            retention_secs: 60,
            batch_size: 3,
            max_batches: 10,
        };
        let first = prune(&pool, retention).await?;
        assert_eq!(first.deliveries, 10);
        let second = prune(&pool, retention).await?;
        assert_eq!(second.deliveries, 0);
        Ok(())
    }

    /// Status-list segments and roots are epoch-scoped: re-inserting the same
    /// `(epoch, index)` or epoch is a no-op, and reads return only that epoch.
    #[sqlx::test]
    async fn status_list_is_epoch_scoped(pool: PgPool) -> sqlx::Result<()> {
        MIGRATOR.run(&pool).await.unwrap();
        let segment = StatusListSegment {
            epoch: 1,
            segment_index: 0,
            bits: vec![0u8; 16],
            segment_hash: "h0".into(),
            ledger: 10,
            event_id: "evt-seg".into(),
        };
        insert_status_list_segment(&pool, &segment).await?;
        insert_status_list_segment(&pool, &segment).await?;
        let root = StatusListRoot {
            epoch: 1,
            root: "root1".into(),
            segment_count: 1,
            ledger: 11,
            event_id: "evt-root".into(),
        };
        insert_status_list_root(&pool, &root).await?;
        insert_status_list_root(&pool, &root).await?;
        assert_eq!(status_list_segments(&pool, 1).await?.len(), 1);
        assert_eq!(status_list_segments(&pool, 2).await?.len(), 0);
        assert_eq!(
            status_list_root(&pool, 1).await?.map(|r| r.root),
            Some("root1".to_string())
        );
        assert_eq!(latest_status_list_epoch(&pool).await?, Some(1));
        Ok(())
    }

    /// An event with an unknown (contract, topic, version) triple is
    /// quarantined in `raw_events_unknown` instead of being dropped, and the
    /// page checkpoint still advances.
    #[sqlx::test]
    async fn unknown_event_version_is_quarantined(pool: PgPool) -> sqlx::Result<()> {
        MIGRATOR.run(&pool).await.unwrap();
        let raw = RawEvent {
            id: "evt-unknown".into(),
            contract_id: "C".into(),
            ledger: 7,
            ledger_closed_at: "2024-01-01T00:00:00Z".into(),
            tx_hash: "tx".into(),
            topic: vec!["lafiya".into(), "future_event".into(), "v99".into()],
            value: Value::String("opaque".into()),
            in_successful_contract_call: true,
        };
        let next = Checkpoint {
            cursor: Some("cursor-7".into()),
            ledger: 7,
            checkpoint_hash: None,
            fencing_token: 0,
        };
        let applied = apply_page(&pool, std::slice::from_ref(&raw), &next).await?;
        assert_eq!(applied, 0);

        let (contract_id, topics, value, reason): (String, Vec<String>, Value, String) =
            sqlx::query_as(
                "SELECT contract_id, topics, value, reason
                 FROM raw_events_unknown WHERE id = $1 AND ledger = $2",
            )
            .bind(&raw.id)
            .bind(i64::from(raw.ledger))
            .fetch_one(&pool)
            .await?;
        assert_eq!(contract_id, "C");
        assert_eq!(topics, raw.topic);
        assert_eq!(value, raw.value);
        assert_eq!(reason, "unknown_event_version");

        // Replaying the same page does not duplicate the quarantined row.
        apply_page(&pool, std::slice::from_ref(&raw), &next).await?;
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM raw_events_unknown WHERE id = $1 AND ledger = $2",
        )
        .bind(&raw.id)
        .bind(i64::from(raw.ledger))
        .fetch_one(&pool)
        .await?;
        assert_eq!(count, 1);

        // The checkpoint still advanced past the quarantined event.
        let stored = checkpoint(&pool).await?.expect("checkpoint stored");
        assert_eq!(stored.ledger, 7);
        assert_eq!(stored.cursor.as_deref(), Some("cursor-7"));
        Ok(())
    }

    /// Enqueueing the same event twice for the same subscription is a no-op.
    #[sqlx::test]
    async fn enqueue_is_idempotent(pool: PgPool) -> sqlx::Result<()> {
        MIGRATOR.run(&pool).await.unwrap();
        let sub = create_subscription(&pool, "https://example.test/hook", "s", None, None, None)
            .await?;
        let mut tx = pool.begin().await?;
        let raw = RawEvent {
            id: "evt-1".into(),
            contract_id: "C".into(),
            ledger: 1,
            ledger_closed_at: "2024-01-01T00:00:00Z".into(),
            tx_hash: "tx".into(),
            topic: vec![],
            value: Value::Null,
            in_successful_contract_call: true,
        };
        let event = LafiyaEvent::AttesterAdded {
            attester: "G".into(),
        };
        assert_eq!(enqueue_deliveries(&mut tx, &raw, &event).await?, 1);
        assert_eq!(enqueue_deliveries(&mut tx, &raw, &event).await?, 0);
        tx.commit().await?;
        let (count,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM deliveries WHERE subscription_id = $1")
                .bind(sub)
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 1);
        Ok(())
    }
}

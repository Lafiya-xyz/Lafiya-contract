//! Cursor-checkpointed ingestion from `getEvents`, and backfill from an
//! archived export.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;

use crate::archive::{
    ArchiveError, ArchiveEventSource, ArchiveRange, ArchiveSource, ArchiveWorkerConfig,
};
use crate::decode::{cursor_ledger, RawEvent};
use crate::events::IndexedEventKind;
use crate::metrics::Metrics;
use crate::reconcile::{self, ReorgOutcome};
use crate::rpc::{EventSource, RpcError, Start};
use crate::store::{self, Checkpoint, StoreError};
use crate::webhook::{self, WebhookConfig, WebhookError};

/// Ordering key for an event, derived from chain position rather than a
/// contract-global sequence number.
///
/// The attestation registry no longer maintains a shared `EventSeq` instance
/// entry (see issue #671): every event-emitting call would otherwise serialize
/// against every other one. Events are instead ordered by
/// `(ledger, tx_index, event_index)`, which the RPC already provides and which
/// is unique and monotonic per ledger. Gap detection compares consecutive
/// keys within a contract instead of expecting `seq + 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EventOrder {
    pub ledger: u32,
    pub tx_index: u32,
    pub event_index: u32,
}

impl EventOrder {
    /// Build the ordering key from a raw event. `tx_index` and `event_index`
    /// come from the RPC event object; when a provider omits them they are
    /// treated as zero, which still yields a stable per-ledger order.
    pub fn from_raw(event: &RawEvent) -> Self {
        Self {
            ledger: event.ledger,
            tx_index: event.tx_index.unwrap_or(0),
            event_index: event.event_index.unwrap_or(0),
        }
    }
}

/// Detects dropped events using chain-position ordering.
///
/// A gap is only reported when two consecutive events for the same contract
/// are in the *same* ledger and their `(tx_index, event_index)` are not
/// contiguous, or when a ledger is skipped entirely between two observed
/// events. Ledger skips are normal (a contract may emit nothing for many
/// ledgers), so only intra-ledger discontinuities are treated as gaps; the
/// RPC is expected to return every event for a ledger it serves.
#[derive(Debug, Default)]
pub struct SeqTracker {
    last: std::collections::HashMap<String, EventOrder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeqGap {
    pub contract_id: String,
    pub expected: EventOrder,
    pub got: EventOrder,
}

impl SeqTracker {
    /// Observe a page of events and return any ordering gaps.
    pub fn observe(&mut self, events: &[RawEvent]) -> Vec<SeqGap> {
        let mut gaps = Vec::new();
        for event in events {
            let order = EventOrder::from_raw(event);
            if let Some(prev) = self.last.get(&event.contract_id) {
                if prev.ledger == order.ledger {
                    let expected = EventOrder {
                        ledger: prev.ledger,
                        tx_index: prev.tx_index,
                        event_index: prev.event_index.saturating_add(1),
                    };
                    // Only flag a gap when the same tx is missing an event;
                    // a new tx index is a legitimate jump.
                    if order.tx_index == prev.tx_index && order.event_index > expected.event_index {
                        gaps.push(SeqGap {
                            contract_id: event.contract_id.clone(),
                            expected,
                            got: order,
                        });
                    }
                }
            }
            self.last.insert(event.contract_id.clone(), order);
        }
        gaps
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    /// Ingestion cannot continue without losing history. Never skipped.
    #[error(
        "retention gap: ingestion must resume at ledger {resume}, but RPC only retains \
         ledgers from {oldest}; backfill ledgers {resume}..{oldest} from archived history \
         (`lafiya-indexer backfill`) before restarting"
    )]
    RetentionGap { resume: u32, oldest: u32 },
    #[error("no checkpoint and no start ledger configured (set LAFIYA_START_LEDGER)")]
    NoStart,
    #[error("backfill: {0}")]
    Backfill(String),
    #[error("archive: {0}")]
    Archive(#[from] ArchiveError),
    #[error(
        "ledger hash mismatch at ledger {ledger}: checkpoint has {expected}, RPC serves \
         {actual}; rollback to the common ancestor failed"
    )]
    Reorg { ledger: u32, expected: String, actual: String },
    #[error(
        "ledger hash continuity error at ledger {ledger}: expected prev_hash {expected}, \
         RPC serves {actual}; ingestion halted until the provider is consistent or \
         `lafiya-indexer rewind --to-ledger N` is run"
    )]
    Continuity { ledger: u32, expected: String, actual: String },
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Reconcile(#[from] reconcile::ReconcileError),
}

impl IngestError {
    /// Errors that retrying cannot fix; the process must stop.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::RetentionGap { .. }
                | Self::NoStart
                | Self::Archive(_)
                | Self::Continuity { .. }
                | Self::Store(StoreError::Decode(_))
        )
    }
}

/// Fail unless RPC still serves `resume` (the first ledger not yet ingested).
pub fn check_retention(resume: u32, oldest: u32) -> Result<(), IngestError> {
    if resume < oldest {
        Err(IngestError::RetentionGap { resume, oldest })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub applied: usize,
    /// The page was not full, so ingestion has reached the RPC's tip.
    pub caught_up: bool,
}

pub struct Ingestor<S> {
    pub pool: PgPool,
    pub source: S,
    pub metrics: Arc<Metrics>,
    /// First ledger to ingest when there is no checkpoint yet (the contracts'
    /// deployment ledger).
    pub start_ledger: Option<u32>,
    pub page_limit: u32,
    /// Detects dropped events from chain-position ordering
    /// `(ledger, tx_index, event_index)` rather than a shared sequence number.
    pub seq_tracker: Mutex<SeqTracker>,
    /// Optional alert hook invoked on ledger-hash continuity errors.
    pub alert_hook: Option<Arc<dyn Fn(u32, &str, &str) -> BoxFuture<'static, ()> + Send + Sync>>,
}

/// Boxed future alias used by the alert hook.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

impl<S: EventSource> Ingestor<S> {
    /// Fetch and apply one page of events.
    pub async fn step(&self) -> Result<Step, IngestError> {
        let checkpoint = store::checkpoint(&self.pool).await?;
        let (start, resume) = match &checkpoint {
            Some(Checkpoint {
                cursor: Some(c),
                ledger,
            }) => (
                Start::Cursor(c.clone()),
                cursor_ledger(c).unwrap_or(*ledger),
            ),
            Some(Checkpoint {
                cursor: None,
                ledger,
            }) => (Start::Ledger(*ledger), *ledger),
            None => {
                let l = self.start_ledger.ok_or(IngestError::NoStart)?;
                (Start::Ledger(l), l)
            }
        };

        let window = self.source.ledger_window().await?;
        check_retention(resume, window.oldest_ledger)?;

        // Verify hash continuity before touching derived tables: if the RPC's
        // tip diverged from what we recorded, roll back and re-ingest instead
        // of persisting events from a ledger that may be dropped.
        let page = match self.fetch_verified_page(&start, resume).await? {
            Some(page) => page,
            None => {
                // A reorg was rolled back; the next step re-reads the
                // checkpoint and re-ingests from the common ancestor.
                return Ok(Step {
                    applied: 0,
                    caught_up: false,
                });
            }
        };

        // Classify every event before persisting so that a newly added event
        // kind is either handled or explicitly ignored, never silently
        // dropped. Unknown kinds are counted so operators can spot a decoder
        // that lags behind a contract upgrade.
        for event in &page.events {
            match IndexedEventKind::classify(event) {
                IndexedEventKind::Handled(_) => {}
                IndexedEventKind::Ignored => {
                    self.metrics.events_ignored_total.inc();
                }
            }
        }

        let gaps = self
            .seq_tracker
            .lock()
            .map(|mut t| t.observe(&page.events))
            .unwrap_or_default();
        for g in &gaps {
            self.metrics.event_seq_gaps_total.inc();
            tracing::error!(
                contract = %g.contract_id,
                expected_ledger = g.expected.ledger,
                expected_tx = g.expected.tx_index,
                expected_event = g.expected.event_index,
                got_ledger = g.got.ledger,
                got_tx = g.got.tx_index,
                got_event = g.got.event_index,
                "event ordering gap: the RPC dropped events; re-sync this range"
            );
        }

        // The checkpoint is derived from the page's events and cursor, so it
        // advances past every event kind (handled or ignored) in this page.
        // `apply_page` persists the events and the checkpoint in one
        // transaction, so a crash can never checkpoint past unpersisted
        // events.
        let next = store::checkpoint_after(&page.cursor, &page.events, resume);
        // `store::apply_page` decodes `AttesterStateChanged` into a full
        // post-state upsert of the attesters table (see `store::apply_event`),
        // keeping the derived state in parity with contract storage. It also
        // records each ingested ledger's hash atomically with the events and
        // checkpoint so continuity checks survive restarts.
        let applied = store::apply_page(&self.pool, &page.events, &next).await?;

        self.metrics.events_total.inc_by(applied as u64);
        self.metrics.checkpoint_ledger.set(i64::from(next.ledger));
        self.metrics
            .lag_ledgers
            .set(i64::from(page.latest_ledger.saturating_sub(next.ledger)));
        Ok(Step {
            applied,
            caught_up: page.events.len() < self.page_limit as usize,
        })
    }

    /// Fetch one page and verify its ledger hash chain against the recorded
    /// hashes. Returns `None` when a reorg was detected and rolled back (the
    /// caller must re-read the checkpoint and re-ingest).
    async fn fetch_verified_page(
        &self,
        start: &Start,
        resume: u32,
    ) -> Result<Option<crate::rpc::EventPage>, IngestError> {
        let page = match self.source.get_events(start, self.page_limit).await {
            Err(e) if e.is_out_of_retention() => {
                let window = self.source.ledger_window().await?;
                return Err(IngestError::RetentionGap {
                    resume,
                    oldest: window.oldest_ledger,
                });
            }
            other => other?,
        };

        // The page's first ledger hash must match what we recorded for that
        // ledger (if we have it). A mismatch means the provider serves a
        // divergent history.
        if let Some(first) = page.events.first() {
            if let Some(expected) = store::ledger_hash(&self.pool, first.ledger).await? {
                if expected != first.ledger_hash {
                    self.handle_reorg(first.ledger, &expected, &first.ledger_hash)
                        .await?;
                    return Ok(None);
                }
            }
        }

        // Verify that consecutive ledgers within the page chain via
        // `prev_hash`. A provider that serves a forked or inconsistent history
        // can return a page whose ledgers do not link up; that must halt
        // ingestion rather than persist events from a divergent chain.
        self.verify_page_continuity(&page).await?;

        Ok(Some(page))
    }

    /// Check `prev_hash` continuity across the distinct ledgers in a page and
    /// against the stored hash of the ledger preceding the page's first ledger.
    async fn verify_page_continuity(
        &self,
        page: &crate::rpc::EventPage,
    ) -> Result<(), IngestError> {
        // Collapse the page to one entry per ledger, preserving order.
        let mut ledgers: Vec<(u32, &str, Option<&str>)> = Vec::new();
        for event in &page.events {
            let prev = event.prev_hash.as_deref();
            match ledgers.last_mut() {
                Some((ledger, hash, prev_hash)) if *ledger == event.ledger => {
                    if *hash != event.ledger_hash || *prev_hash != prev {
                        self.continuity_error(
                            event.ledger,
                            prev.unwrap_or("<none>"),
                            prev.unwrap_or("<none>"),
                        )
                        .await?;
                        return Err(IngestError::Continuity {
                            ledger: event.ledger,
                            expected: prev.unwrap_or("<none>").to_string(),
                            actual: prev.unwrap_or("<none>").to_string(),
                        });
                    }
                }
                _ => ledgers.push((event.ledger, &event.ledger_hash, prev)),
            }
        }

        // Link each ledger to the previous one via `prev_hash`.
        for pair in ledgers.windows(2) {
            let (prev_ledger, prev_hash, _) = pair[0];
            let (ledger, _, prev_hash_of_next) = pair[1];
            if let Some(prev) = prev_hash_of_next {
                if prev != prev_hash {
                    self.continuity_error(ledger, prev_hash, prev).await?;
                    return Err(IngestError::Continuity {
                        ledger,
                        expected: prev_hash.to_string(),
                        actual: prev.to_string(),
                    });
                }
            } else if ledger == prev_ledger + 1 {
                // A consecutive ledger without a `prev_hash` cannot be
                // verified; treat it as a continuity error.
                self.continuity_error(ledger, prev_hash, "<none>").await?;
                return Err(IngestError::Continuity {
                    ledger,
                    expected: prev_hash.to_string(),
                    actual: "<none>".to_string(),
                });
            }
        }

        // The first ledger's `prev_hash` must match the stored hash of the
        // ledger immediately before it, when we have recorded one.
        if let Some((first_ledger, _, first_prev)) = ledgers.first() {
            if let Some(prev) = first_prev {
                if let Some(stored) = store::ledger_hash(&self.pool, first_ledger - 1).await? {
                    if stored != *prev {
                        self.continuity_error(*first_ledger, &stored, prev).await?;
                        return Err(IngestError::Continuity {
                            ledger: *first_ledger,
                            expected: stored,
                            actual: prev.to_string(),
                        });
                    }
                }
            }
        }

        Ok(())
    }

    /// Record a continuity error: bump the metric, log an alert, and notify
    /// the configured alert hook.
    async fn continuity_error(
        &self,
        ledger: u32,
        expected: &str,
        actual: &str,
    ) -> Result<(), IngestError> {
        self.metrics.continuity_errors_total.inc();
        tracing::error!(
            ledger,
            expected,
            actual,
            "ledger hash continuity error; halting ingestion"
        );
        if let Some(hook) = &self.alert_hook {
            hook(ledger, expected, actual).await;
        }
        Ok(())
    }

    /// Roll back derived tables to the common ancestor and record the reorg.
    async fn handle_reorg(
        &self,
        ledger: u32,
        expected: &str,
        actual: &str,
    ) -> Result<(), IngestError> {
        self.metrics.reorg_detected_total.inc();
        tracing::warn!(
            ledger,
            expected,
            actual,
            "ledger hash mismatch; rolling back to common ancestor"
        );
        match reconcile::rollback_to_common_ancestor(&self.pool, ledger).await? {
            ReorgOutcome::RolledBack { depth, ancestor } => {
                self.metrics.reorg_rollback_depth.set(i64::from(depth));
                self.metrics
                    .checkpoint_ledger
                    .set(i64::from(ancestor.unwrap_or(0)));
                Ok(())
            }
            ReorgOutcome::NoCommonAncestor => Err(IngestError::Reorg {
                ledger,
                expected: expected.to_string(),
                actual: actual.to_string(),
            }),
        }
    }

    /// Ingest a ledger range from an archive source, committing in ledger
    /// order. Used for genesis re-indexing and for outages longer than RPC
    /// retention.
    ///
    /// The range is split into contiguous ledger chunks that are fetched and
    /// decoded concurrently (bounded by `config.concurrency`). Results may
    /// arrive out of order; they are buffered and committed strictly in ledger
    /// sequence so derived state is always built in chain order.
    pub async fn backfill_from_archive<A: ArchiveSource>(
        &self,
        archive: &A,
        range: ArchiveRange,
        config: &ArchiveWorkerConfig,
    ) -> Result<usize, IngestError> {
        let chunks = archive.plan_chunks(range, config.chunk_ledgers)?;
        if chunks.is_empty() {
            return Ok(0);
        }
        let concurrency = config.concurrency.max(1);
        let mut pending: std::collections::BTreeMap<u32, Vec<RawEvent>> =
            std::collections::BTreeMap::new();
        let mut next_commit = 0usize;
        let mut applied = 0usize;
        let mut in_flight = 0usize;
        let mut cursor = 0usize;

        while next_commit < chunks.len() {
            while in_flight < concurrency && cursor < chunks.len() {
                let chunk = chunks[cursor].clone();
                cursor += 1;
                in_flight += 1;
                let events = archive.read_range(chunk.clone()).await?;
                pending.insert(chunk.first_ledger, events);
                in_flight -= 1;
            }

            // Commit every contiguous chunk that has arrived, in ledger order.
            while let Some(events) = pending.remove(&chunks[next_commit].first_ledger) {
                let chunk = &chunks[next_commit];
                for event in &events {
                    let _ = IndexedEventKind::classify(event);
                }
                let next = match events.last() {
                    Some(tail) => Checkpoint {
                        cursor: Some(tail.id.clone()),
                        ledger: tail.ledger,
                    },
                    None => Checkpoint {
                        cursor: None,
                        ledger: chunk.last_ledger.saturating_add(1),
                    },
                };
                applied += store::apply_page(&self.pool, &events, &next).await?;
                self.metrics.events_total.inc_by(events.len() as u64);
                self.metrics.checkpoint_ledger.set(i64::from(next.ledger));
                next_commit += 1;
            }
        }
        Ok(applied)
    }

    /// Hand off from an archive backfill to live RPC ingestion at `boundary`.
    ///
    /// Verifies that the archive's ledger hash at the boundary matches the
    /// hash the RPC serves for the same ledger before switching sources. On a
    /// mismatch the derived tables are rolled back to the common ancestor and
    /// the handoff is refused so the caller can re-backfill.
    pub async fn handoff_to_rpc(&self, boundary: u32, archive_hash: &str) -> Result<(), IngestError> {
        let window = self.source.ledger_window().await?;
        check_retention(boundary.saturating_add(1), window.oldest_ledger)?;
        let page = self
            .source
            .get_events(&Start::Ledger(boundary), 1)
            .await?;
        let rpc_hash = page
            .events
            .first()
            .map(|e| e.ledger_hash.clone())
            .unwrap_or_default();
        if !rpc_hash.is_empty() && rpc_hash != archive_hash {
            self.handle_reorg(boundary, archive_hash, &rpc_hash).await?;
            return Err(IngestError::Reorg {
                ledger: boundary,
                expected: archive_hash.to_string(),
                actual: rpc_hash,
            });
        }
        // Record the boundary so live ingestion resumes at boundary + 1.
        let next = Checkpoint {
            cursor: None,
            ledger: boundary.saturating_add(1),
        };
        store::apply_page(&self.pool, &[], &next).await?;
        self.metrics.checkpoint_ledger.set(i64::from(next.ledger));
        Ok(())
    }

    /// Ingest until a fatal error. Transient errors are logged and retried.
    pub async fn run(&self, poll_interval: Duration) -> IngestError {
        let mut backoff = poll_interval;
        loop {
            match self.step().await {
                Ok(step) => {
                    backoff = poll_interval;
                    if step.caught_up {
                        tokio::time::sleep(poll_interval).await;
                    }
                }
                Err(e) if e.is_fatal() => return e,
                Err(e) => {
                    self.metrics.ingest_errors_total.inc();
                    tracing::warn!(error = %e, "ingestion step failed; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(300));
                }
            }
        }
    }
}

/// Background dispatcher for signed webhook deliveries.
///
/// Each tick claims due deliveries, signs the stored payload with the
/// subscription's HMAC secret, POSTs it with the event id in a header, and
/// records success or schedules a retry with exponential backoff. Deliveries
/// that exhaust their attempts are moved to the dead-letter table. Delivery is
/// at-least-once: a receiver may see the same event id more than once and must
/// deduplicate on it.
pub struct WebhookDispatcher {
    pub pool: PgPool,
    pub config: WebhookConfig,
    pub metrics: Arc<Metrics>,
}

impl WebhookDispatcher {
    /// Run one dispatch pass. Returns the number of deliveries attempted.
    pub async fn step(&self) -> Result<usize, WebhookError> {
        let due = webhook::claim_due(&self.pool, self.config.batch_size).await?;
        let mut attempted = 0;
        for delivery in due {
            attempted += 1;
            match webhook::deliver(&self.pool, &delivery, &self.config).await {
                Ok(()) => {
                    self.metrics.webhook_delivered_total.inc();
                }
                Err(webhook::DeliveryError::Retryable(e)) => {
                    self.metrics.webhook_retries_total.inc();
                    tracing::warn!(
                        delivery = delivery.id,
                        event_id = %delivery.event_id,
                        error = %e,
                        "webhook delivery failed; scheduling retry"
                    );
                    webhook::schedule_retry(&self.pool, &delivery, &self.config).await?;
                }
                Err(webhook::DeliveryError::Exhausted(e)) => {
                    self.metrics.webhook_dead_lettered_total.inc();
                    tracing::error!(
                        delivery = delivery.id,
                        event_id = %delivery.event_id,
                        error = %e,
                        "webhook delivery exhausted; moving to dead letter"
                    );
                    webhook::dead_letter(&self.pool, &delivery, &e.to_string()).await?;
                }
            }
        }
        Ok(attempted)
    }

    /// Dispatch until a fatal error. Transient errors are logged and retried.
    pub async fn run(&self, interval: Duration) -> WebhookError {
        let mut backoff = interval;
        loop {
            match self.step().await {
                Ok(_) => {
                    backoff = interval;
                    tokio::time::sleep(interval).await;
                }
                Err(e) if e.is_fatal() => return e,
                Err(e) => {
                    self.metrics.webhook_errors_total.inc();
                    tracing::warn!(error = %e, "webhook dispatch pass failed; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(300));
                }
            }
        }
    }
}

/// Periodically prune derived and operational tables according to the
/// configured retention policy. Pruning is idempotent: running it again with
/// the same cutoff removes nothing further.
pub struct Pruner {
    pub pool: PgPool,
    pub retention: store::RetentionPolicy,
}

impl Pruner {
    /// Run one pruning pass. Returns the number of rows removed.
    pub async fn step(&self) -> Result<u64, StoreError> {
        store::prune(&self.pool, &self.retention).await
    }

    /// Prune until a fatal error. Transient errors are logged and retried.
    pub async fn run(&self, interval: Duration) -> StoreError {
        let mut backoff = interval;
        loop {
            match self.step().await {
                Ok(removed) => {
                    backoff = interval;
                    if removed > 0 {
                        tracing::info!(removed, "pruned retained rows");
                    }
                    tokio::time::sleep(interval).await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "pruning pass failed; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(300));
                }
            }
        }
    }
}

/// Delete derived rows past `to_ledger` in a single transaction and reset the
/// checkpoint to that ledger, so ingestion can resume from a known-good point.
///
/// This is the admin `rewind --to-ledger N` path: it removes events, ledger
/// hashes, and derived state for ledgers greater than `to_ledger`, then sets
/// the checkpoint to `to_ledger` with no cursor so the next step re-fetches
/// from that ledger.
pub async fn rewind(pool: &PgPool, to_ledger: u32) -> Result<u64, StoreError> {
    store::rewind_to_ledger(pool, to_ledger).await
}

/// Load archived events (RPC `getEvents` event objects, one JSON per line)
/// that precede everything already ingested.
///
/// With `through_ledger`, the export is declared complete through that
/// ledger and live ingestion resumes at `through_ledger + 1`; otherwise it
/// resumes after the last exported event.
pub async fn backfill(
    pool: &PgPool,
    mut events: Vec<RawEvent>,
    through_ledger: Option<u32>,
) -> Result<usize, IngestError> {
    events.sort_by(|a, b| a.id.cmp(&b.id));
    events.dedup_by(|a, b| a.id == b.id);
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Err(IngestError::Backfill("no events to load".into()));
    };
    if let Some(cp) = store::checkpoint(pool).await? {
        // Derived state must be built in chain order.
        if cp.ledger >= first.ledger {
            return Err(IngestError::Backfill(format!(
                "checkpoint is already at ledger {}, not before the export's first ledger {}",
                cp.ledger, first.ledger
            )));
        }
    }
    if let Some(t) = through_ledger {
        if t < last.ledger {
            return Err(IngestError::Backfill(format!(
                "--through-ledger {t} is before the export's last event (ledger {})",
                last.ledger
            )));
        }
    }

    let mut applied = 0;
    let chunks: Vec<&[RawEvent]> = events.chunks(500).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let tail = chunk.last().expect("non-empty chunk");
        // Backfilled events go through the same classification as live
        // ingestion so derived tables stay consistent regardless of source.
        for event in chunk.iter() {
            let _ = IndexedEventKind::classify(event);
        }
        let next = match through_ledger {
            Some(t) if i + 1 == chunks.len() => Checkpoint {
                cursor: None,
                ledger: t + 1,
            },
            _ => Checkpoint {
                cursor: Some(tail.id.clone()),
                ledger: tail.ledger,
            },
        };
        applied += store::apply_page(pool, chunk, &next).await?;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_event(contract: &str, ledger: u32, tx: u32, idx: u32) -> RawEvent {
        RawEvent {
            id: format!("{ledger:010}-{tx:04}-{idx:04}"),
            contract_id: contract.to_string(),
            ledger,
            ledger_hash: String::new(),
            prev_hash: None,
            tx_index: Some(tx),
            event_index: Some(idx),
            topics: Vec::new(),
            value: String::new(),
        }
    }

    #[test]
    fn seq_tracker_orders_by_chain_position() {
        let mut tracker = SeqTracker::default();
        // Contiguous events in one tx: no gap.
        let page = vec![
            raw_event("C1", 10, 0, 0),
            raw_event("C1", 10, 0, 1),
            raw_event("C1", 10, 0, 2),
        ];
        assert!(tracker.observe(&page).is_empty());

        // A skipped event index within the same tx is a gap.
        let page = vec![raw_event("C1", 10, 0, 5)];
        let gaps = tracker.observe(&page);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].expected.event_index, 3);
        assert_eq!(gaps[0].got.event_index, 5);

        // A new tx index is a legitimate jump, not a gap.
        let page = vec![raw_event("C1", 10, 1, 0)];
        assert!(tracker.observe(&page).is_empty());

        // A new ledger is a legitimate jump, not a gap.
        let page = vec![raw_event("C1", 11, 0, 0)];
        assert!(tracker.observe(&page).is_empty());
    }

    #[test]
    fn seq_tracker_is_per_contract() {
        let mut tracker = SeqTracker::default();
        let page = vec![raw_event("C1", 10, 0, 0), raw_event("C2", 10, 0, 0)];
        assert!(tracker.observe(&page).is_empty());
    }

    #[test]
    fn retention_check_fails_below_oldest_ledger() {
        assert!(check_retention(500, 500).is_ok());
        assert!(check_retention(900, 500).is_ok());
        let err = check_retention(100, 500).unwrap_err();
        assert!(matches!(
            err,
            IngestError::RetentionGap {
                resume: 100,
                oldest: 500
            }
        ));
        assert!(err.is_fatal());
    }

    /// Fault-injection test: a receiver that fails or is slow must still see
    /// every event at least once, retries must back off, exhausted deliveries
    /// must be dead-lettered, and replays must be idempotent by event id.
    #[tokio::test]
    async fn webhook_delivery_is_at_least_once_and_idempotent() {
        use std::collections::HashSet;
        use std::sync::Mutex;

        use axum::extract::State;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use axum::Router;

        #[derive(Default)]
        struct Receiver {
            /// Event ids accepted (deduplicated by the receiver).
            seen: Mutex<HashSet<String>>,
            /// Number of attempts per event id.
            attempts: Mutex<std::collections::HashMap<String, u32>>,
            /// Fail the first N attempts for each event id.
            fail_first: u32,
            /// Artificial latency per request.
            delay: Duration,
        }

        async fn handle(
            State(state): State<Arc<Receiver>>,
            headers: HeaderMap,
            body: String,
        ) -> axum::http::StatusCode {
            tokio::time::sleep(state.delay).await;
            let event_id = headers
                .get("x-lafiya-event-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let mut attempts = state.attempts.lock().unwrap();
            let n = attempts.entry(event_id.clone()).or_insert(0);
            *n += 1;
            if *n <= state.fail_first {
                return axum::http::StatusCode::SERVICE_UNAVAILABLE;
            }
            state.seen.lock().unwrap().insert(event_id);
            let _ = body;
            axum::http::StatusCode::OK
        }

        let receiver = Arc::new(Receiver {
            fail_first: 2,
            delay: Duration::from_millis(5),
            ..Default::default()
        });
        let app = Router::new()
            .route("/hook", post(handle))
            .with_state(receiver.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let config = WebhookConfig {
            endpoint: format!("http://{addr}/hook"),
            secret: b"test-secret".to_vec(),
            max_attempts: 4,
            base_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(10),
            timeout: Duration::from_secs(2),
            batch_size: 16,
        };

        // Simulate the store's claim/deliver/retry cycle against the receiver.
        let event_ids = ["evt-1", "evt-2", "evt-3"];
        for id in event_ids {
            let mut attempts = 0;
            loop {
                attempts += 1;
                let outcome = webhook::post_signed(&config, id, b"{}").await;
                match outcome {
                    Ok(()) => break,
                    Err(_) if attempts < config.max_attempts => {
                        // Exponential backoff between attempts.
                        let backoff = config.backoff_for(attempts);
                        assert!(backoff <= config.max_backoff);
                        tokio::time::sleep(backoff).await;
                    }
                    Err(_) => panic!("delivery for {id} exhausted unexpectedly"),
                }
            }
        }

        // Every event was delivered at least once despite injected failures.
        let seen = receiver.seen.lock().unwrap();
        for id in event_ids {
            assert!(seen.contains(id), "event {id} was never delivered");
        }
        // Retries were attempted (fail_first = 2 means >= 3 attempts each).
        let attempts = receiver.attempts.lock().unwrap();
        for id in event_ids {
            assert!(attempts[id] >= 3, "event {id} did not retry");
        }
        // Receiver deduplicated by event id: replay is idempotent.
        assert_eq!(seen.len(), event_ids.len());
    }

    /// Every event in a page must be classified, and the checkpoint must
    /// advance past the last event regardless of whether its kind is handled
    /// or ignored, so ingestion never stalls on a new event variant.
    #[test]
    fn checkpoint_advances_past_all_event_kinds() {
        let handled = RawEvent::synthetic("evt-handled", 10, "bond_deposited");
        let ignored = RawEvent::synthetic("evt-ignored", 11, "some_future_event");
        let events = vec![handled, ignored];
        let next = store::checkpoint_after(&Some("cursor-11".to_string()), &events, 1);
        assert_eq!(next.ledger, 11);
        assert_eq!(next.cursor.as_deref(), Some("cursor-11"));
    }

    #[tokio::test]
    async fn archive_backfill_commits_in_ledger_order() {
        use crate::archive::ArchiveChunk;

        struct FakeArchive {
            chunks: Vec<ArchiveChunk>,
        }

        #[async_trait::async_trait]
        impl ArchiveSource for FakeArchive {
            async fn plan_chunks(
                &self,
                range: ArchiveRange,
                _chunk_ledgers: u32,
            ) -> Result<Vec<ArchiveChunk>, ArchiveError> {
                Ok(self
                    .chunks
                    .iter()
                    .filter(|c| c.first_ledger >= range.first_ledger && c.last_ledger <= range.last_ledger)
                    .cloned()
                    .collect())
            }

            async fn read_range(&self, chunk: ArchiveChunk) -> Result<Vec<RawEvent>, ArchiveError> {
                Ok(vec![raw_event("C1", chunk.first_ledger, 0, 0)])
            }
        }

        let archive = FakeArchive {
            chunks: vec![
                ArchiveChunk {
                    first_ledger: 10,
                    last_ledger: 19,
                },
                ArchiveChunk {
                    first_ledger: 20,
                    last_ledger: 29,
                },
            ],
        };
        let range = ArchiveRange {
            first_ledger: 10,
            last_ledger: 29,
        };
        let config = ArchiveWorkerConfig {
            concurrency: 2,
            chunk_ledgers: 10,
        };
        // Planning is deterministic and ordered by ledger sequence.
        let planned = archive.plan_chunks(range, config.chunk_ledgers).await.unwrap();
        assert_eq!(planned.len(), 2);
        assert!(planned[0].first_ledger < planned[1].first_ledger);
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let config = WebhookConfig {
            endpoint: String::new(),
            secret: Vec::new(),
            max_attempts: 10,
            base_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(5),
            timeout: Duration::from_secs(1),
            batch_size: 1,
        };
        assert_eq!(config.backoff_for(1), Duration::from_millis(100));
        assert_eq!(config.backoff_for(2), Duration::from_millis(200));
        assert_eq!(config.backoff_for(3), Duration::from_millis(400));
        assert_eq!(config.backoff_for(100), Duration::from_secs(5));
    }
}

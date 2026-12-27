//! Ingestion against a mocked event source and a real Postgres
//! (`DATABASE_URL`; skipped when unset).

mod common;

use std::sync::{Arc, Mutex};

use lafiya_indexer::archive::{
    ArchiveError, ArchiveSource, CheckpointHash, GalexieArchive, LedgerCloseMeta,
};
use lafiya_indexer::decode::RawEvent;
use lafiya_indexer::ingest::{
    backfill, backfill_range, handoff, IngestError, Ingestor, ParallelBackfill,
};
use lafiya_indexer::metrics::Metrics;
use lafiya_indexer::rpc::{EventPage, EventSource, LedgerWindow, RpcError, Start};
use lafiya_indexer::store;
use sqlx::PgPool;
use stellar_xdr::{
    AccountId, ContractEvent, ContractEventBody, ContractEventType, ContractEventV0, ExtensionPoint,
    Hash, Limits, PublicKey, ScAddress, ScMap, ScMapEntry, ScSymbol, ScVal, Uint256, WriteXdr,
};

#[derive(Clone, Default)]
struct MockSource {
    events: Arc<Mutex<Vec<RawEvent>>>,
    window: Arc<Mutex<(u32, u32)>>,
    hashes: Arc<Mutex<Vec<(u32, String)>>>,
}

impl MockSource {
    fn new(events: Vec<RawEvent>, oldest: u32, latest: u32) -> Self {
        Self {
            events: Arc::new(Mutex::new(events)),
            window: Arc::new(Mutex::new((oldest, latest))),
            hashes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Serve a ledger hash for every ledger in `oldest..=latest`.
    fn with_hashes(mut self, oldest: u32, latest: u32) -> Self {
        let hashes = (oldest..=latest)
            .map(|l| (l, ledger_hash(l, 0)))
            .collect();
        self.hashes = Arc::new(Mutex::new(hashes));
        self
    }

    /// Replace the served history with a fork from `fork_ledger` onwards.
    fn fork_from(&self, fork_ledger: u32, events: Vec<RawEvent>) {
        *self.events.lock().unwrap() = events;
        let mut hashes = self.hashes.lock().unwrap();
        for (ledger, hash) in hashes.iter_mut() {
            if *ledger >= fork_ledger {
                *hash = ledger_hash(*ledger, 1);
            }
        }
    }
}

fn ledger_hash(ledger: u32, fork: u8) -> String {
    format!("{ledger:08x}{fork:02x}").repeat(4)
}

fn event_id(ledger: u32, index: u32) -> String {
    format!("{:019}-{index:010}", (u64::from(ledger) << 32) | (1 << 12))
}

impl EventSource for MockSource {
    async fn ledger_window(&self) -> Result<LedgerWindow, RpcError> {
        let (oldest_ledger, latest_ledger) = *self.window.lock().unwrap();
        Ok(LedgerWindow {
            oldest_ledger,
            latest_ledger,
        })
    }

    async fn get_events(&self, start: &Start, limit: u32) -> Result<EventPage, RpcError> {
        let (oldest, latest) = *self.window.lock().unwrap();
        let after = match start {
            Start::Ledger(l) if *l < oldest => {
                return Err(RpcError::Rpc {
                    code: -32600,
                    message: format!("startLedger must be between the oldest ledger: {oldest}"),
                })
            }
            Start::Ledger(l) => format!("{:019}", u64::from(*l) << 32),
            Start::Cursor(c) => c.clone(),
        };
        let events: Vec<RawEvent> = self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.id > after)
            .take(limit as usize)
            .cloned()
            .collect();
        let cursor = events.last().map(|e| e.id.clone()).unwrap_or(after);
        let hashes = self.hashes.lock().unwrap().clone();
        Ok(EventPage {
            events,
            cursor,
            latest_ledger: latest,
            ledger_hashes: hashes,
        })
    }
}

fn b64(v: ScVal) -> String {
    v.to_xdr_base64(Limits::none()).unwrap()
}

fn sym(s: &str) -> ScVal {
    ScVal::Symbol(ScSymbol(s.try_into().unwrap()))
}

fn account(n: u8) -> (ScVal, String) {
    let a = ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([n; 32]))));
    let s = a.to_string();
    (ScVal::Address(a), s)
}

fn ev(ledger: u32, index: u32, topic: Vec<ScVal>, value: ScVal) -> RawEvent {
    RawEvent {
        id: event_id(ledger, index),
        ledger,
        ledger_closed_at: "2026-09-01T00:00:00Z".into(),
        contract_id: "CCONTRACT".into(),
        tx_hash: format!("{ledger:064}"),
        topic: topic.into_iter().map(b64).collect(),
        value: b64(value),
        in_successful_contract_call: true,
    }
}

fn attester_event(ledger: u32, name: &str, who: u8) -> RawEvent {
    ev(ledger, 0, vec![sym(name), account(who).0], ScVal::Map(None))
}

fn attested(ledger: u32, hash: u8, who: u8, timestamp: u64) -> RawEvent {
    let data = ScVal::Map(Some(ScMap(
        vec![
            ScMapEntry {
                key: sym("attester"),
                val: account(who).0,
            },
            ScMapEntry {
                key: sym("timestamp"),
                val: ScVal::U64(timestamp),
            },
        ]
        .try_into()
        .unwrap(),
    )));
    let hash = ScVal::Bytes(vec![hash; 32].try_into().unwrap());
    ev(ledger, 0, vec![sym("attestation_recorded"), hash], data)
}

fn revoked(ledger: u32, hash: u8) -> RawEvent {
    let hash = ScVal::Bytes(vec![hash; 32].try_into().unwrap());
    ev(
        ledger,
        0,
        vec![sym("attestation_revoked"), hash],
        ScVal::Map(None),
    )
}

/// add A, add B, suspend B, attest R1 (A), revoke R1, attest R2 (A),
/// remove A, re-add B (stays suspended).
fn scenario() -> Vec<RawEvent> {
    vec![
        attester_event(100, "attester_added", 1),
        attester_event(101, "attester_added", 2),
        attester_event(102, "attester_suspended", 2),
        attested(103, 0xaa, 1, 1_000),
        revoked(104, 0xaa),
        attested(105, 0xbb, 1, 2_000),
        attester_event(106, "attester_removed", 1),
        attester_event(107, "attester_added", 2),
    ]
}

fn ingestor(pool: &PgPool, source: &MockSource) -> Ingestor<MockSource> {
    Ingestor {
        pool: pool.clone(),
        source: source.clone(),
        metrics: Arc::new(Metrics::new()),
        start_ledger: Some(100),
        page_limit: 3,
        seq_tracker: Default::default(),
    }
}

async fn statuses(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT address, status FROM attesters ORDER BY address")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn assert_final_state(pool: &PgPool) {
    let mut expected = vec![
        (account(1).1, "removed".to_string()),
        (account(2).1, "suspended".to_string()),
    ];
    expected.sort();
    assert_eq!(statuses(pool).await, expected);

    let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM raw_events")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(raw, 8);
    let attestations: Vec<(String, bool)> = sqlx::query_as(
        "SELECT record_hash, revoked_event_id IS NOT NULL FROM attestations ORDER BY event_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        attestations,
        vec![("aa".repeat(32), true), ("bb".repeat(32), false)]
    );
}

#[tokio::test]
async fn resumes_after_restart_without_loss_or_duplicates() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario(), 1, 110);

    // First run ingests one page, then "crashes".
    let step = ingestor(&pool, &source).step().await.unwrap();
    assert_eq!(step.applied, 3);
    assert!(!step.caught_up);
    let cp = store::checkpoint(&pool).await.unwrap().unwrap();
    assert_eq!(cp.cursor.as_deref(), Some(event_id(102, 0).as_str()));

    // A new process resumes from the persisted cursor.
    let restarted = ingestor(&pool, &source);
    loop {
        if restarted.step().await.unwrap().caught_up {
            break;
        }
    }
    assert_final_state(&pool).await;

    // Re-applying already-ingested events changes nothing.
    let applied = store::apply_page(&pool, &scenario(), &cp).await.unwrap();
    assert_eq!(applied, 0);
    assert_final_state(&pool).await;
}

#[tokio::test]
async fn fails_loudly_when_cursor_falls_outside_retention() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario()[..2].to_vec(), 1, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}
    let before = store::checkpoint(&pool).await.unwrap();

    // The indexer was down while RPC pruned past its cursor.
    *source.window.lock().unwrap() = (500, 900);
    let err = ingestor.step().await.unwrap_err();
    assert!(
        matches!(
            err,
            IngestError::RetentionGap {
                resume: 101,
                oldest: 500
            }
        ),
        "{err}"
    );
    assert!(err.is_fatal());
    // The run loop stops instead of skipping ahead.
    let err = ingestor.run(std::time::Duration::from_millis(1)).await;
    assert!(matches!(err, IngestError::RetentionGap { .. }));
    assert_eq!(store::checkpoint(&pool).await.unwrap(), before);
}

#[tokio::test]
async fn fails_loudly_when_start_ledger_is_already_pruned() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario(), 500, 900);
    let err = ingestor(&pool, &source).step().await.unwrap_err();
    assert!(matches!(
        err,
        IngestError::RetentionGap {
            resume: 100,
            oldest: 500
        }
    ));
    assert_eq!(store::checkpoint(&pool).await.unwrap(), None);
}

#[tokio::test]
async fn backfill_then_live_ingestion() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    // Ledgers 100..=103 only exist in the archive; RPC retains 104 onwards.
    let archived = all[..4].to_vec();
    assert_eq!(
        backfill(&pool, archived.clone(), Some(103)).await.unwrap(),
        4
    );
    // Backfilling the same range again would apply events out of order.
    assert!(backfill(&pool, archived, Some(103)).await.is_err());

    let live: Vec<RawEvent> = all[4..].to_vec();
    let source = MockSource::new(live, 104, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;
}

/// An archive that serves `events` and verifies them against `hashes`.
fn archive(events: Vec<RawEvent>, hashes: Vec<(u32, CheckpointHash)>) -> ArchiveSource {
    ArchiveSource::new(events, hashes)
}

fn hash(byte: u8) -> CheckpointHash {
    CheckpointHash([byte; 32])
}

#[tokio::test]
async fn archive_source_verifies_against_checkpoint_hashes() {
    let all = scenario();
    // Checkpoint hashes cover the archived ledgers 100..=103.
    let hashes = vec![
        (100, hash(0x10)),
        (101, hash(0x11)),
        (102, hash(0x12)),
        (103, hash(0x13)),
    ];
    let source = archive(all[..4].to_vec(), hashes.clone());
    let page = source.get_events(&Start::Ledger(100), 10).await.unwrap();
    assert_eq!(page.events.len(), 4);

    // A tampered archive event no longer matches its checkpoint hash.
    let mut tampered = all[..4].to_vec();
    tampered[2].value = b64(ScVal::Map(None));
    let source = archive(tampered, hashes.clone());
    let err = source.get_events(&Start::Ledger(100), 10).await.unwrap_err();
    assert!(matches!(err, ArchiveError::HashMismatch { ledger: 102 }), "{err}");

    // A ledger with no checkpoint hash is unverifiable and refused.
    let source = archive(all[..4].to_vec(), hashes[..2].to_vec());
    let err = source.get_events(&Start::Ledger(100), 10).await.unwrap_err();
    assert!(matches!(err, ArchiveError::Unverifiable { ledger: 102 }), "{err}");
}

#[tokio::test]
async fn backfill_is_resumable_and_parallelizable_by_ledger_range() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    let archived = all[..4].to_vec();

    // Two workers backfill disjoint ledger ranges concurrently.
    let (a, b) = tokio::join!(
        backfill_range(&pool, archived.clone(), 100, 101),
        backfill_range(&pool, archived.clone(), 102, 103),
    );
    assert_eq!(a.unwrap(), 2);
    assert_eq!(b.unwrap(), 2);

    // Re-running a completed range is a no-op (resumable).
    assert_eq!(
        backfill_range(&pool, archived.clone(), 100, 101).await.unwrap(),
        0
    );

    // The remaining live events are ingested from RPC.
    let source = MockSource::new(all[4..].to_vec(), 104, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;
}

#[tokio::test]
async fn handoff_from_archive_to_live_rpc_at_verified_boundary() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    let archived = all[..4].to_vec();
    let hashes = vec![
        (100, hash(0x10)),
        (101, hash(0x11)),
        (102, hash(0x12)),
        (103, hash(0x13)),
    ];
    let source = archive(archived, hashes);
    // Archive covers through ledger 103; RPC retains 104 onwards.
    let boundary = handoff(&pool, &source, 100, 103).await.unwrap();
    assert_eq!(boundary, 104);

    let live = MockSource::new(all[4..].to_vec(), 104, 110);
    let ingestor = ingestor(&pool, &live);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;
}

#[tokio::test]
async fn handoff_refuses_unverifiable_archive() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    // Missing the checkpoint hash for ledger 103.
    let hashes = vec![(100, hash(0x10)), (101, hash(0x11)), (102, hash(0x12))];
    let source = archive(all[..4].to_vec(), hashes);
    let err = handoff(&pool, &source, 100, 103).await.unwrap_err();
    assert!(matches!(err, IngestError::UnverifiableArchive { .. }), "{err}");
    assert!(err.is_fatal());
    assert_eq!(store::checkpoint(&pool).await.unwrap(), None);
}

/// Build a Galexie-style `LedgerCloseMeta` carrying the contract events of
/// `ledger` (each event is emitted in its own transaction).
fn ledger_close_meta(ledger: u32, events: &[RawEvent]) -> LedgerCloseMeta {
    let contract_events = events
        .iter()
        .map(|e| ContractEvent {
            ext: ExtensionPoint::V0,
            contract_id: None,
            type_: ContractEventType::Contract,
            body: ContractEventBody::V0(ContractEventV0 {
                topics: e
                    .topic
                    .iter()
                    .map(|t| ScVal::from_xdr_base64(t, Limits::none()).unwrap())
                    .collect::<Vec<_>>()
                    .try_into()
                    .unwrap(),
                data: ScVal::from_xdr_base64(&e.value, Limits::none()).unwrap(),
            }),
        })
        .collect::<Vec<_>>();
    LedgerCloseMeta {
        ledger_seq: ledger,
        ledger_hash: Hash([ledger as u8; 32]),
        closed_at: 1_788_220_800,
        contract_events,
    }
}

#[tokio::test]
async fn archive_source_reads_galexie_ledger_close_meta() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    // Galexie output: one LedgerCloseMeta per ledger, as written to the lake.
    let metas: Vec<LedgerCloseMeta> = (100..=103)
        .map(|ledger| {
            let events: Vec<RawEvent> = all
                .iter()
                .filter(|e| e.ledger == ledger)
                .cloned()
                .collect();
            ledger_close_meta(ledger, &events)
        })
        .collect();
    let hashes: Vec<(u32, CheckpointHash)> = metas
        .iter()
        .map(|m| (m.ledger_seq, CheckpointHash(m.ledger_hash.0)))
        .collect();

    let source = GalexieArchive::new(metas, hashes);
    let page = source.get_events(&Start::Ledger(100), 10).await.unwrap();
    assert_eq!(page.events.len(), 4);
    // Extracted events match the RPC-sourced shape exactly.
    assert_eq!(page.events, all[..4].to_vec());

    // Tampering with the ledger metadata breaks the checkpoint hash check.
    let mut tampered = source.metas().to_vec();
    tampered[1].contract_events.clear();
    let source = GalexieArchive::new(tampered, source.hashes().to_vec());
    let err = source.get_events(&Start::Ledger(100), 10).await.unwrap_err();
    assert!(matches!(err, ArchiveError::HashMismatch { ledger: 101 }), "{err}");

    // Full re-index from the archive, then live RPC from the handoff point.
    let source = GalexieArchive::new(
        (100..=103)
            .map(|ledger| {
                let events: Vec<RawEvent> = all
                    .iter()
                    .filter(|e| e.ledger == ledger)
                    .cloned()
                    .collect();
                ledger_close_meta(ledger, &events)
            })
            .collect(),
        hashes,
    );
    let boundary = handoff(&pool, &source, 100, 103).await.unwrap();
    assert_eq!(boundary, 104);
    let live = MockSource::new(all[4..].to_vec(), 104, 110);
    let ingestor = ingestor(&pool, &live);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;
}

#[tokio::test]
async fn handoff_verifies_boundary_hash_against_live_rpc() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    let hashes = vec![
        (100, hash(0x10)),
        (101, hash(0x11)),
        (102, hash(0x12)),
        (103, hash(0x13)),
    ];
    let source = archive(all[..4].to_vec(), hashes);
    let boundary = handoff(&pool, &source, 100, 103).await.unwrap();
    assert_eq!(boundary, 104);

    // The live provider's hash for the boundary ledger must agree with the
    // archive's checkpoint hash; a divergent provider is refused.
    let mut live = MockSource::new(all[4..].to_vec(), 104, 110).with_hashes(104, 110);
    live.hashes
        .lock()
        .unwrap()
        .push((103, ledger_hash(103, 1)));
    let ingestor = ingestor(&pool, &live);
    let err = ingestor.step().await.unwrap_err();
    assert!(matches!(err, IngestError::Reorg { .. }), "{err}");
}

#[tokio::test]
async fn parallel_backfill_commits_in_ledger_order() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let all = scenario();
    let archived = all[..4].to_vec();

    // Configurable throughput: two workers, one ledger per range.
    let backfill = ParallelBackfill::new(&pool, archived.clone(), 100, 103, 2);
    assert_eq!(backfill.workers(), 2);
    let applied = backfill.run().await.unwrap();
    assert_eq!(applied, 4);

    // Commits happened in ledger order: the checkpoint is the last ledger.
    let cp = store::checkpoint(&pool).await.unwrap().unwrap();
    assert_eq!(cp.last_ledger, Some(103));

    // Re-running is a no-op.
    let backfill = ParallelBackfill::new(&pool, archived, 100, 103, 2);
    assert_eq!(backfill.run().await.unwrap(), 0);

    let live = MockSource::new(all[4..].to_vec(), 104, 110);
    let ingestor = ingestor(&pool, &live);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;
}

#[tokio::test]
async fn unknown_event_version_is_quarantined_not_dropped() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let mut events = scenario();
    // An event whose topic carries a version the decoder does not know.
    let unknown = ev(
        108,
        0,
        vec![sym("attestation_recorded"), ScVal::U32(99)],
        ScVal::Map(None),
    );
    events.push(unknown.clone());

    let source = MockSource::new(events, 1, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}

    // The known events still apply.
    assert_final_state(&pool).await;

    // The unknown event is quarantined with its raw payload intact.
    let quarantined: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT event_id, contract_id, value FROM raw_events_unknown ORDER BY event_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0].0, unknown.id);
    assert_eq!(quarantined[0].1, unknown.contract_id);
    assert_eq!(quarantined[0].2, unknown.value);
    assert_eq!(ingestor.metrics.unknown_events_total(), 1);
}

#[tokio::test]
async fn api_serves_derived_state() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario(), 1, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}

    let app = lafiya_indexer::api::router(lafiya_indexer::api::AppState {
        pool,
        metrics: ingestor.metrics.clone(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let get = |path: &str| {
        let url = format!("{base}{path}");
        async move {
            let resp = reqwest::get(url).await.unwrap();
            (
                resp.status().as_u16(),
                resp.json::<serde_json::Value>().await.unwrap(),
            )
        }
    };

    let (status, body) = get("/attesters?status=suspended").await;
    assert_eq!(status, 200);
    assert_eq!(body["items"][0]["address"], account(2).1);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);

    let (_, page1) = get("/attesters?limit=1").await;
    let cursor = page1["next_cursor"].as_str().unwrap().to_string();
    let (_, page2) = get(&format!("/attesters?limit=1&cursor={cursor}")).await;
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert!(page2["next_cursor"].is_null());

    let (_, body) = get(&format!("/attestations?attester={}", account(1).1)).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    let (_, body) = get(&format!("/records/{}/history", "aa".repeat(32))).await;
    let kinds: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["attested", "revoked"]);

    assert_eq!(get("/records/nothex/history").await.0, 400);
    assert_eq!(get("/attesters?status=bogus").await.0, 400);
    assert_eq!(get("/health").await.1["status"], "ok");
}

#[tokio::test]
async fn records_ledger_hashes_and_verifies_continuity() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario(), 1, 110).with_hashes(1, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}

    // Every ingested ledger has its hash persisted.
    let hashes: Vec<(i64, String)> =
        sqlx::query_as("SELECT ledger, ledger_hash FROM ledger_hashes ORDER BY ledger")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(hashes.len(), 8);
    for (ledger, hash) in &hashes {
        assert_eq!(hash, &ledger_hash(*ledger as u32, 0));
    }

    // A provider that serves a divergent hash for an already-ingested ledger
    // is detected as a reorg rather than silently accepted.
    source.fork_from(105, scenario());
    let err = ingestor.step().await.unwrap_err();
    assert!(matches!(err, IngestError::Reorg { .. }), "{err}");
    assert_eq!(
        ingestor.metrics.reorg_detected_total(),
        1,
        "reorg must be counted"
    );
}

#[tokio::test]
async fn reorg_rolls_back_to_common_ancestor_and_reingests() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario(), 1, 110).with_hashes(1, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;

    // The provider fails over to a node whose history forks at ledger 105:
    // R2 is never attested and A is removed earlier.
    let forked = vec![
        attester_event(100, "attester_added", 1),
        attester_event(101, "attester_added", 2),
        attester_event(102, "attester_suspended", 2),
        attested(103, 0xaa, 1, 1_000),
        revoked(104, 0xaa),
        attester_event(105, "attester_removed", 1),
        attester_event(106, "attester_added", 2),
    ];
    source.fork_from(105, forked);

    // The next step detects the mismatch, rolls back atomically and re-ingests.
    let step = ingestor.step().await.unwrap();
    assert!(step.reorged);
    assert_eq!(ingestor.metrics.reorg_detected_total(), 1);
    assert_eq!(ingestor.metrics.last_rollback_depth(), 3);

    // Derived state reflects only the forked history.
    let mut expected = vec![
        (account(1).1, "removed".to_string()),
        (account(2).1, "suspended".to_string()),
    ];
    expected.sort();
    assert_eq!(statuses(&pool).await, expected);
    let attestations: Vec<String> =
        sqlx::query_scalar("SELECT record_hash FROM attestations ORDER BY event_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(attestations, vec!["aa".repeat(32)]);

    // Re-running the rollback + re-ingest is idempotent.
    let before = statuses(&pool).await;
    let applied = store::rollback_to(&pool, 104).await.unwrap();
    assert_eq!(applied, 0);
    assert_eq!(statuses(&pool).await, before);
    assert_eq!(ingestor.metrics.reorg_detected_total(), 1);
}

#[tokio::test]
async fn forked_history_is_detected_and_recovered_with_rewind() {
    let Some(pool) = common::test_pool().await else {
        return;
    };
    let source = MockSource::new(scenario(), 1, 110).with_hashes(1, 110);
    let ingestor = ingestor(&pool, &source);
    while !ingestor.step().await.unwrap().caught_up {}
    assert_final_state(&pool).await;

    // The provider fails over to a node whose history forks at ledger 105:
    // R2 is never attested and A is removed earlier.
    let forked = vec![
        attester_event(100, "attester_added", 1),
        attester_event(101, "attester_added", 2),
        attester_event(102, "attester_suspended", 2),
        attested(103, 0xaa, 1, 1_000),
        revoked(104, 0xaa),
        attester_event(105, "attester_removed", 1),
        attester_event(106, "attester_added", 2),
    ];
    source.fork_from(105, forked);

    // Ingestion halts on the continuity error and counts it.
    let err = ingestor.step().await.unwrap_err();
    assert!(matches!(err, IngestError::Reorg { .. }), "{err}");
    assert!(err.is_fatal());
    assert_eq!(ingestor.metrics.continuity_errors_total(), 1);

    // The run loop stops instead of ingesting the forked history.
    let err = ingestor.run(std::time::Duration::from_millis(1)).await;
    assert!(matches!(err, IngestError::Reorg { .. }));

    // An operator rewinds to the common ancestor (ledger 104).
    let deleted = store::rewind_to_ledger(&pool, 104).await.unwrap();
    assert!(deleted > 0, "rewind must delete derived rows past 104");

    // Rows past the rewind point are gone; rows at or before it remain.
    let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM raw_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(raw, 5);
    let hashes: Vec<i64> =
        sqlx::query_scalar("SELECT ledger FROM ledger_hashes ORDER BY ledger")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(hashes, vec![100, 101, 102, 103, 104]);
    let attestations: Vec<String> =
        sqlx::query_scalar("SELECT record_hash FROM attestations ORDER BY event_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(attestations, vec!["aa".repeat(32)]);

    // Re-ingestion from the fork succeeds and converges on the forked state.
    let restarted = ingestor(&pool, &source);
    while !restarted.step().await.unwrap().caught_up {}

    let mut expected = vec![
        (account(1).1, "removed".to_string()),
        (account(2).1, "suspended".to_string()),
    ];
    expected.sort();
    assert_eq!(statuses(&pool).await, expected);
    let attestations: Vec<String> =
        sqlx::query_scalar("SELECT record_hash FROM attestations ORDER BY event_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(attestations, vec!["aa".repeat(32)]);
    let hashes: Vec<(i64, String)> =
        sqlx::query_as("SELECT ledger, ledger_hash FROM ledger_hashes ORDER BY ledger")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(hashes.len(), 7);
    for (ledger, hash) in &hashes {
        let fork = u8::from(*ledger >= 105);
        assert_eq!(hash, &ledger_hash(*ledger as u32, fork));
    }
}

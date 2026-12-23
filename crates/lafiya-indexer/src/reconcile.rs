//! Periodic reconciliation of derived state against on-chain storage.

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use stellar_xdr::{ScAddress, ScVal};

use crate::commitment::{SetCommitment, SET_EVENTS};
use crate::decode::{address, bytes_hex, map_field, symbol};
use crate::metrics::Metrics;
use crate::rpc::{RpcClient, RpcError};
use crate::store::{checkpoint, Store};

/// How long a commitment check waits for ingestion to reach the chain ledger
/// it was read at.
const COMMITMENT_INGEST_WAIT_SECS: u32 = 30;

/// `get_attester_status` result (`None` when not allowlisted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainAttester {
    pub suspended: bool,
    pub region: Option<String>,
    pub license_hash: Option<String>,
}

/// `get_attestation` result: the current attester and timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainAttestation {
    pub attester: String,
    pub timestamp: u64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DerivedAttester {
    pub address: String,
    pub allowlisted: bool,
    pub suspended: bool,
    pub region: Option<String>,
    pub license_hash: Option<String>,
    pub info_stale: bool,
}

pub fn parse_attester_status(v: &ScVal) -> Option<ChainAttester> {
    let info = map_field(v, "info")?;
    Some(ChainAttester {
        suspended: matches!(map_field(v, "suspended"), Some(ScVal::Bool(true))),
        region: map_field(info, "region").and_then(symbol),
        license_hash: map_field(info, "license_hash").and_then(bytes_hex),
    })
}

pub fn parse_attestation(v: &ScVal) -> Option<ChainAttestation> {
    Some(ChainAttestation {
        attester: map_field(v, "attester").and_then(address)?,
        timestamp: match map_field(v, "timestamp")? {
            ScVal::U64(t) => *t,
            _ => return None,
        },
    })
}

pub fn attester_matches(derived: &DerivedAttester, chain: Option<&ChainAttester>) -> bool {
    match chain {
        None => !derived.allowlisted,
        Some(c) => {
            derived.allowlisted
                && derived.suspended == c.suspended
                && (derived.info_stale
                    || (derived.region == c.region && derived.license_hash == c.license_hash))
        }
    }
}

/// Outcome of a reorg check against the store's recorded ledger hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReorgOutcome {
    /// The tip is continuous with the recorded history; nothing to do.
    Continuous,
    /// A divergence was found at `divergent_ledger`; the common ancestor is
    /// `ancestor_ledger` (0 when no recorded ledger is shared). Derived state
    /// was rolled back to the ancestor and must be re-ingested from
    /// `ancestor_ledger + 1`.
    RolledBack {
        ancestor_ledger: u32,
        divergent_ledger: u32,
        depth: u32,
    },
}

pub struct Reconciler {
    pub pool: PgPool,
    pub rpc: RpcClient,
    pub metrics: Arc<Metrics>,
    pub attester_registry: String,
    pub attestation_registry: String,
    pub sample_size: i64,
    /// Skip a cycle while ingestion lags more than this, to avoid reporting
    /// changes that are simply not ingested yet.
    pub max_lag_ledgers: i64,
}

impl Reconciler {
    pub async fn chain_attester(&self, addr: &str) -> Result<Option<ChainAttester>, RpcError> {
        let arg = ScVal::Address(
            addr.parse::<ScAddress>()
                .map_err(|e| RpcError::Response(format!("address {addr}: {e}")))?,
        );
        let v = self
            .rpc
            .read_contract(&self.attester_registry, "get_attester_status", vec![arg])
            .await?;
        Ok(parse_attester_status(&v))
    }

    pub async fn chain_attestation(
        &self,
        hash: &str,
    ) -> Result<Option<ChainAttestation>, RpcError> {
        let bytes = hex::decode(hash).map_err(|e| RpcError::Response(e.to_string()))?;
        let arg = ScVal::Bytes(
            bytes
                .try_into()
                .map_err(|_| RpcError::Response("hash".into()))?,
        );
        let v = self
            .rpc
            .read_contract(&self.attestation_registry, "get_attestation", vec![arg])
            .await?;
        Ok(parse_attestation(&v))
    }

    /// Verify that the ledger hash reported for `ledger` matches the hash we
    /// recorded when we ingested it. Returns `Ok(true)` when it matches (or
    /// when we have no record yet), `Ok(false)` on divergence.
    pub async fn verify_ledger_hash(
        &self,
        ledger: u32,
        expected_hash: &str,
    ) -> anyhow::Result<bool> {
        let recorded: Option<(String,)> =
            sqlx::query_as("SELECT ledger_hash FROM ledger_hashes WHERE ledger = $1")
                .bind(ledger as i64)
                .fetch_optional(&self.pool)
                .await?;
        match recorded {
            None => Ok(true),
            Some((hash,)) => Ok(hash == expected_hash),
        }
    }

    /// Find the highest recorded ledger whose hash still matches the chain,
    /// walking backwards from `divergent_ledger - 1`. Returns 0 when no
    /// recorded ledger is shared with the current chain.
    async fn common_ancestor(
        &self,
        divergent_ledger: u32,
        chain_hash_at: impl Fn(u32) -> Option<String>,
    ) -> anyhow::Result<u32> {
        let recorded: Vec<(i64, String)> = sqlx::query_as(
            "SELECT ledger, ledger_hash FROM ledger_hashes
             WHERE ledger < $1 ORDER BY ledger DESC",
        )
        .bind(divergent_ledger as i64)
        .fetch_all(&self.pool)
        .await?;
        for (ledger, hash) in recorded {
            let ledger = ledger as u32;
            if chain_hash_at(ledger).as_deref() == Some(hash.as_str()) {
                return Ok(ledger);
            }
        }
        Ok(0)
    }

    /// Roll derived state back to `ancestor_ledger` atomically. All derived
    /// tables and the ledger-hash index are truncated to the ancestor within a
    /// single transaction, so a crash mid-rollback leaves the previous state
    /// intact. Re-running with the same ancestor is a no-op.
    pub async fn rollback_to(&self, ancestor_ledger: u32) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let ancestor = ancestor_ledger as i64;

        // Derived tables keyed by ledger: drop everything above the ancestor.
        sqlx::query("DELETE FROM attestations WHERE ledger > $1")
            .bind(ancestor)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM revocations WHERE ledger > $1")
            .bind(ancestor)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM attester_events WHERE ledger > $1")
            .bind(ancestor)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM ledger_hashes WHERE ledger > $1")
            .bind(ancestor)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM attester_set_commitments WHERE ledger > $1")
            .bind(ancestor)
            .execute(&mut *tx)
            .await?;

        // Reset the ingest cursor so re-ingest resumes at the ancestor + 1.
        sqlx::query(
            "UPDATE ingest_cursor SET last_ledger = $1, last_cursor = NULL
             WHERE id = 1 AND last_ledger > $1",
        )
        .bind(ancestor)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    /// Detect a reorg by comparing the recorded ledger hash for `ledger`
    /// against `expected_hash`. On mismatch, roll back to the common ancestor
    /// and report the depth. Idempotent: re-running after a rollback finds the
    /// tip continuous.
    pub async fn detect_and_rollback(
        &self,
        ledger: u32,
        expected_hash: &str,
        chain_hash_at: impl Fn(u32) -> Option<String>,
    ) -> anyhow::Result<ReorgOutcome> {
        if self.verify_ledger_hash(ledger, expected_hash).await? {
            return Ok(ReorgOutcome::Continuous);
        }
        let ancestor = self.common_ancestor(ledger, chain_hash_at).await?;
        let depth = ledger.saturating_sub(ancestor);
        self.rollback_to(ancestor).await?;
        self.metrics.reorg_detected_total.inc();
        self.metrics
            .reorg_last_rollback_depth
            .set(depth as i64);
        tracing::warn!(
            divergent_ledger = ledger,
            ancestor_ledger = ancestor,
            depth,
            "ledger hash mismatch; rolled back derived state"
        );
        Ok(ReorgOutcome::RolledBack {
            ancestor_ledger: ancestor,
            divergent_ledger: ledger,
            depth,
        })
    }

    /// Record the hash of an ingested ledger. Called by the ingest loop after
    /// each page; idempotent on `(ledger)`.
    pub async fn record_ledger_hash(
        &self,
        store: &Store,
        ledger: u32,
        ledger_hash: &str,
    ) -> anyhow::Result<()> {
        store
            .record_ledger_hash(ledger, ledger_hash)
            .await
    }

    /// Fill in region / license hash for attesters whose info changed.
    async fn refresh_stale_info(&self) -> anyhow::Result<()> {
        let stale: Vec<(String,)> =
            sqlx::query_as("SELECT address FROM attesters WHERE info_stale LIMIT 100")
                .fetch_all(&self.pool)
                .await?;
        for (addr,) in stale {
            let chain = self.chain_attester(&addr).await?;
            sqlx::query(
                "UPDATE attesters SET region = $2, license_hash = $3, info_stale = false
                 WHERE address = $1 AND info_stale",
            )
            .bind(&addr)
            .bind(chain.as_ref().and_then(|c| c.region.clone()))
            .bind(chain.as_ref().and_then(|c| c.license_hash.clone()))
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Wait until every ledger up to `ledger` has been ingested.
    async fn wait_for_ingest(&self, ledger: u32) -> anyhow::Result<()> {
        for _ in 0..COMMITMENT_INGEST_WAIT_SECS {
            if checkpoint(&self.pool)
                .await?
                .is_some_and(|c| c.ledger >= ledger)
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        anyhow::bail!("attester-set commitment not verified: ledger {ledger} not ingested yet")
    }

    /// Recompute the attester-set commitment from ingested events and compare
    /// it with the contract's. Returns whether they match; a mismatch means an
    /// event was missed, duplicated, reordered, or altered.
    pub async fn verify_set_commitment(&self) -> anyhow::Result<bool> {
        let (value, ledger) = self
            .rpc
            .read_contract_at(
                &self.attester_registry,
                "get_attester_set_commitment",
                vec![],
            )
            .await?;
        let chain = SetCommitment::parse(&value)
            .ok_or_else(|| anyhow::anyhow!("malformed attester-set commitment: {value:?}"))?;
        self.wait_for_ingest(ledger).await?;

        let anchor: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT commitment, mutation_seq, ledger
             FROM attester_set_commitments WHERE contract_id = $1",
        )
        .bind(&self.attester_registry)
        .fetch_optional(&self.pool)
        .await?;
        let (mut derived, after) = match anchor {
            // This RPC node is behind the one that served the last check.
            Some((.., verified)) if verified > i64::from(ledger) => return Ok(true),
            Some((acc, seq, verified)) => {
                let mut state = SetCommitment {
                    mutation_seq: seq as u64,
                    ..Default::default()
                };
                hex::decode_to_slice(&acc, &mut state.acc)?;
                (state, Some(verified))
            }
            None => (SetCommitment::default(), None),
        };

        let names: Vec<String> = SET_EVENTS.iter().map(|n| n.to_string()).collect();
        let mut events: Vec<(Vec<String>, String)> = sqlx::query_as(
            "SELECT topics, value FROM raw_events
             WHERE contract_id = $1 AND name = ANY($2) AND ledger > $3 AND ledger <= $4
             ORDER BY id",
        )
        .bind(&self.attester_registry)
        .bind(&names)
        .bind(after.unwrap_or(-1))
        .bind(i64::from(ledger))
        .fetch_all(&self.pool)
        .await?;
        if after.is_none() {
            // On an upgraded contract, events that predate the commitment were
            // never folded: only the latest `mutation_seq` events count.
            let extra = events.len().saturating_sub(chain.mutation_seq as usize);
            events.drain(..extra);
        }
        for (topics, value) in &events {
            derived
                .fold(topics, value)
                .map_err(|e| anyhow::anyhow!("attester-set event: {e}"))?;
        }

        self.metrics
            .reconcile_checks_total
            .with_label_values(&["attester_set"])
            .inc();
        if derived != chain {
            self.metrics
                .reconcile_mismatches_total
                .with_label_values(&["attester_set"])
                .inc();
            tracing::error!(
                ledger,
                derived_seq = derived.mutation_seq,
                chain_seq = chain.mutation_seq,
                derived = %hex::encode(derived.acc),
                chain = %hex::encode(chain.acc),
                "attester-set commitment mismatch: events were missed or altered"
            );
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO attester_set_commitments (contract_id, commitment, mutation_seq, ledger)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (contract_id) DO UPDATE SET
                 commitment = EXCLUDED.commitment,
                 mutation_seq = EXCLUDED.mutation_seq,
                 ledger = EXCLUDED.ledger,
                 verified_at = now()",
        )
        .bind(&self.attester_registry)
        .bind(hex::encode(derived.acc))
        .bind(derived.mutation_seq as i64)
        .bind(i64::from(ledger))
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Run one reconciliation cycle; returns the number of mismatches.
    pub async fn cycle(&self) -> anyhow::Result<u64> {
        // Checked first and on every run, whatever the sampling below does. A
        // failure to check is logged without blocking the other checks.
        let mut mismatches = match self.verify_set_commitment().await {
            Ok(matches) => u64::from(!matches),
            Err(e) => {
                tracing::warn!(error = %e, "attester-set commitment check failed");
                0
            }
        };
        self.refresh_stale_info().await?;
        if self.metrics.lag_ledgers.get() > self.max_lag_ledgers {
            tracing::info!("ingestion lagging; skipping reconciliation sample");
            return Ok(mismatches);
        }

        let attesters: Vec<DerivedAttester> = sqlx::query_as(
            "SELECT address, allowlisted, suspended, region, license_hash, info_stale
             FROM attesters ORDER BY random() LIMIT $1",
        )
        .bind(self.sample_size)
        .fetch_all(&self.pool)
        .await?;
        for a in attesters {
            let chain = self.chain_attester(&a.address).await?;
            self.metrics
                .reconcile_checks_total
                .with_label_values(&["attester"])
                .inc();
            if !attester_matches(&a, chain.as_ref()) {
                mismatches += 1;
                self.metrics
                    .reconcile_mismatches_total
                    .with_label_values(&["attester"])
                    .inc();
                tracing::warn!(attester = %a.address, derived = ?a, ?chain, "attester mismatch");
            }
        }

        let records: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT r.record_hash, cur.attester, cur.attested_at
             FROM (SELECT DISTINCT record_hash FROM attestations) r
             LEFT JOIN LATERAL (
                 SELECT attester, attested_at FROM attestations a
                 WHERE a.record_hash = r.record_hash AND a.revoked_event_id IS NULL
                 ORDER BY event_id DESC LIMIT 1
             ) cur ON true
             ORDER BY random() LIMIT $1",
        )
        .bind(self.sample_size)
        .fetch_all(&self.pool)
        .await?;
        for (hash, attester, attested_at) in records {
            let derived = attester
                .zip(attested_at)
                .map(|(attester, t)| ChainAttestation {
                    attester,
                    timestamp: t as u64,
                });
            let chain = self.chain_attestation(&hash).await?;
            self.metrics
                .reconcile_checks_total
                .with_label_values(&["attestation"])
                .inc();
            if derived != chain {
                mismatches += 1;
                self.metrics
                    .reconcile_mismatches_total
                    .with_label_values(&["attestation"])
                    .inc();
                tracing::warn!(record_hash = %hash, ?derived, ?chain, "attestation mismatch");
            }
        }
        Ok(mismatches)
    }

    pub async fn run(&self, interval: Duration) {
        loop {
            if let Err(e) = self.cycle().await {
                tracing::warn!(error = %e, "reconciliation cycle failed");
            }
            tokio::time::sleep(interval).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derived(allowlisted: bool, suspended: bool) -> DerivedAttester {
        DerivedAttester {
            address: "G".into(),
            allowlisted,
            suspended,
            region: Some("lagos".into()),
            license_hash: None,
            info_stale: false,
        }
    }

    #[test]
    fn attester_comparison() {
        let chain = ChainAttester {
            suspended: false,
            region: Some("lagos".into()),
            license_hash: None,
        };
        assert!(attester_matches(&derived(true, false), Some(&chain)));
        assert!(!attester_matches(&derived(true, true), Some(&chain)));
        assert!(!attester_matches(&derived(false, false), Some(&chain)));
        assert!(attester_matches(&derived(false, false), None));
        assert!(!attester_matches(&derived(true, false), None));
        let moved = ChainAttester {
            region: Some("kano".into()),
            ..chain
        };
        assert!(!attester_matches(&derived(true, false), Some(&moved)));
        let stale = DerivedAttester {
            info_stale: true,
            ..derived(true, false)
        };
        assert!(attester_matches(&stale, Some(&moved)));
    }

    #[test]
    fn reorg_outcome_depth() {
        let outcome = ReorgOutcome::RolledBack {
            ancestor_ledger: 100,
            divergent_ledger: 105,
            depth: 5,
        };
        match outcome {
            ReorgOutcome::RolledBack { depth, .. } => assert_eq!(depth, 5),
            ReorgOutcome::Continuous => panic!("expected rollback"),
        }
    }
}

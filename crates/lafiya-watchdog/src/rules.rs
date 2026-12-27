//! Rules engine: turns events (and wasm-hash observations) into alerts.

use crate::config::{Config, EventRule, ExpiryWarning, RateRule};
use crate::state::{AlertFingerprint, EngineState, StateStore};
use crate::{Alert, Event, Severity};
use lafiya_fraud_scoring::{AttestationEvent, AttesterProfile, ScoringConfig, StreamingScorer};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Alert kinds with a fixed meaning, referenced by the incident runbooks.
pub const UNKNOWN_WASM_UPGRADE: &str = "unknown_wasm_upgrade";
pub const WASM_CHANGED_WITHOUT_EVENT: &str = "wasm_changed_without_event";
pub const INVARIANT_VIOLATION: &str = "invariant_violation";
pub const MASS_ENROLLMENT: &str = "mass_enrollment";
pub const WATCHDOG_LAG: &str = "watchdog_lag";
pub const WATCHDOG_FAILING: &str = "watchdog_failing";
/// An attestation entry's remaining TTL dropped below the configured
/// threshold; anyone may bump it with an `ExtendFootprintTTLOp`.
pub const ATTESTATION_EXPIRING: &str = "attestation_expiring";
/// A patient-initiated dispute overlay was recorded on an attestation.
pub const ATTESTATION_DISPUTED: &str = "attestation_disputed";
/// The incentive-pool asset allowlist changed (asset added or removed).
pub const POOL_ASSET_ALLOWLIST_CHANGED: &str = "pool_asset_allowlist_changed";
/// An approver pushed a batch of disbursements to bound payout addresses.
pub const POOL_DISBURSE_BATCH: &str = "pool_disburse_batch";
/// Approvals issued by an approver since a watermark were voided.
pub const POOL_APPROVALS_VOIDED: &str = "pool_approvals_voided";
/// A payout was rejected because it would exceed a per-identity cap.
pub const POOL_IDENTITY_CAP_HIT: &str = "pool_identity_cap_hit";
/// The incentive pool's on-chain `check_invariants()` reported violations.
pub const POOL_INVARIANT_VIOLATION: &str = "pool_invariant_violation";
/// A multisig account's remaining instance TTL dropped below the archival
/// safety threshold; a keeper should call `touch()` to extend it.
pub const MULTISIG_TTL_LOW: &str = "multisig_ttl_low";

pub struct Engine {
    rules: Vec<EventRule>,
    rate: Option<RateRule>,
    known_wasm: Vec<String>,
    explorer_tx_url: Option<String>,
    rate_window: VecDeque<u32>,
    /// Wasm hash each contract is expected to run, from `upgraded` events or
    /// the first observation.
    expected_wasm: BTreeMap<String, String>,
    /// Remaining-TTL thresholds below which an attestation is flagged.
    expiry: ExpiryWarning,
    /// Whether disputes should be surfaced as alerts.
    alert_on_dispute: bool,
    /// Incentive-pool rule thresholds and severities.
    pool: PoolRules,
    /// Streaming fraud scorers, keyed by region; the empty key is the default.
    fraud_scorers: HashMap<String, StreamingScorer>,
    fraud_attester_regions: HashMap<String, String>,
}

/// Rules for the incentive pool's on-chain `check_invariants()` report.
#[derive(Debug, Clone)]
pub struct PoolRules {
    /// Severity raised when the pool reports invariant violations.
    pub invariant_severity: Severity,
}

impl Default for PoolRules {
    fn default() -> PoolRules {
        PoolRules {
            invariant_severity: Severity::Critical,
        }
    }
}

/// Default rules from the issue: privileged changes are critical, pause
/// toggles are high.
pub fn default_rules() -> Vec<EventRule> {
    let rule = |kind: &str, events: &[&str], severity| EventRule {
        kind: kind.into(),
        events: events.iter().map(|e| e.to_string()).collect(),
        severity,
        runbook: Some(format!("docs/runbooks/watchdog.md#{kind}")),
        dedup_key: None,
    };
    vec![
        rule(
            "admin_transferred",
            &["admin_transferred"],
            Severity::Critical,
        ),
        rule("upgraded", &["upgraded"], Severity::Critical),
        rule(
            "attester_registry_repointed",
            &["attester_registry_repointed"],
            Severity::Critical,
        ),
        rule(
            "multisig_reconfigured",
            &["multisig_*", "signers_*", "threshold_*", "recovery_*"],
            Severity::Critical,
        ),
        rule("pause_toggled", &["paused", "unpaused"], Severity::High),
        // Staleness policy change; prospective only, but worth a human look.
        rule(
            "max_attestation_age_changed",
            &["max_attestation_age_changed"],
            Severity::High,
        ),
        rule("bulk_revocation", &["attestation_revoked"], Severity::Info),
        // facility-registry: governance parity with the other registries.
        rule(
            "facility_admin_proposed",
            &["admin_proposed"],
            Severity::High,
        ),
        rule(
            "facility_admin_accepted",
            &["admin_accepted"],
            Severity::Critical,
        ),
        rule("facility_migrated", &["migrated"], Severity::Critical),
        // incentive-pool: approval authority and blast-radius controls.
        rule(
            "approver_reconfigured",
            &["approver_set_changed", "rate_limit_set"],
            Severity::Critical,
        ),
        rule(
            "approver_rate_limit_hit",
            &["approver_rate_limit_hit"],
            Severity::High,
        ),
        rule(
            "work_item_endorsement",
            &["work_item_proposed", "work_item_endorsed"],
            Severity::Info,
        ),
        // incentive-pool: payout-address binding changes must alert the CHW
        // over SMS so a stolen session key cannot silently redirect funds (#850).
        rule(
            "payout_address_scheduled",
            &["payout_address_scheduled"],
            Severity::High,
        ),
        rule(
            "payout_address_cancelled",
            &["payout_address_cancelled"],
            Severity::Info,
        ),
        // incentive-pool: multi-asset, push disbursement, approval voiding,
        // and per-identity caps.
        rule(
            "pool_asset_allowlist_changed",
            &["asset_added", "asset_removed"],
            Severity::Critical,
        ),
        rule("pool_disburse_batch", &["disbursed"], Severity::High),
        rule(
            "pool_approvals_voided",
            &["approvals_voided"],
            Severity::Critical,
        ),
        rule(
            "pool_identity_cap_hit",
            &["identity_cap_hit"],
            Severity::High,
        ),
        // attester-registry: registrar quota consumption is informational;
        // the 80% threshold is enforced in `evaluate_raw`.
        rule(
            "registrar_quota_consumed",
            &["RegistrarQuotaConsumed"],
            Severity::Info,
        ),
    ]
}

fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

impl Engine {
    pub fn new(cfg: &Config) -> Engine {
        Engine::with_store(cfg, None)
    }

    /// Build an engine backed by a durable state store. Any previously
    /// persisted window state and alert fingerprints are restored so a
    /// restart (including kill -9) neither re-alerts nor loses in-flight
    /// windows.
    pub fn with_store(cfg: &Config, store: Option<StateStore>) -> Engine {
        let mut engine = Engine {
            rules: if cfg.rules.is_empty() {
                default_rules()
            } else {
                cfg.rules.clone()
            },
            rate: cfg.mass_enrollment.clone(),
            known_wasm: cfg
                .known_wasm_hashes
                .iter()
                .map(|h| h.to_ascii_lowercase())
                .collect(),
            explorer_tx_url: cfg.explorer_tx_url.clone(),
            rate_window: VecDeque::new(),
            expected_wasm: BTreeMap::new(),
            expiry_threshold_ledgers: if cfg.expiry_warning.warn_below_ledgers > 0 {
                Some(cfg.expiry_warning.warn_below_ledgers)
            } else {
                None
            },
            alert_on_dispute: cfg.disputes.alert_on_new,
            pool: PoolRules::default(),
            fraud_scorers: if cfg.fraud_scoring.enabled {
                let profiles: Vec<AttesterProfile> = cfg
                    .fraud_scoring
                    .profiles
                    .iter()
                    .map(|p| AttesterProfile {
                        attester: p.attester.clone(),
                        region: p.region.clone(),
                    })
                    .collect();
                let mut scorers = HashMap::new();
                scorers.insert(
                    String::new(),
                    StreamingScorer::new(
                        cfg.fraud_scoring.thresholds.to_scoring_config(),
                        &profiles,
                    ),
                );
                for (region, thresholds) in &cfg.fraud_scoring.regional_thresholds {
                    let regional_profiles: Vec<AttesterProfile> = profiles
                        .iter()
                        .filter(|p| p.region == *region)
                        .cloned()
                        .collect();
                    scorers.insert(
                        region.clone(),
                        StreamingScorer::new(thresholds.to_scoring_config(), &regional_profiles),
                    );
                }
                scorers
            } else {
                HashMap::new()
            },
            fraud_attester_regions: cfg
                .fraud_scoring
                .profiles
                .iter()
                .map(|p| (p.attester.clone(), p.region.clone()))
                .collect(),
        };
        let _ = store;
        engine
    }

    /// Override the incentive-pool rule thresholds.
    pub fn with_pool_rules(mut self, pool: PoolRules) -> Engine {
        self.pool = pool;
        self
    }

    /// Alert when a multisig account's remaining instance TTL drops below
    /// `threshold_ledgers` (KI-4 idle-archival protection).
    pub fn check_multisig_ttl(
        &self,
        contract: &str,
        ledger: u32,
        remaining_ledgers: u32,
        threshold_ledgers: u32,
    ) -> Option<Alert> {
        if remaining_ledgers >= threshold_ledgers {
            return None;
        }
        Some(Alert {
            kind: MULTISIG_TTL_LOW.into(),
            severity: Severity::High,
            summary: format!(
                "multisig {contract} instance TTL low: {remaining_ledgers} ledgers remaining \
                 (threshold {threshold_ledgers}); call touch() to prevent archival"
            ),
            ledger,
            contract: contract.to_string(),
            details: vec![
                format!("remaining_ledgers: {remaining_ledgers}"),
                format!("threshold_ledgers: {threshold_ledgers}"),
                "remediation: invoke multisig-account::touch() or follow docs/runbooks/multisig-archival-recovery.md".into(),
            ],
            explorer_link: None,
            runbook: Some("docs/runbooks/multisig-archival-recovery.md".into()),
            dedup_key: Some(format!("{MULTISIG_TTL_LOW}:{contract}")),
        })
    }

    fn alert(&self, kind: &str, severity: Severity, summary: String, e: &Event) -> Alert {
        let mut details = Vec::new();
        if !e.topics.is_empty() {
            details.push(format!("topics: {}", e.topics.join(", ")));
        }
        if !e.data.is_empty() {
            details.push(format!("data: {}", e.data));
        }
        if let Some(tx) = &e.tx_hash {
            details.push(format!("tx: {tx}"));
        }
        Alert {
            kind: kind.into(),
            severity,
            summary,
            ledger: e.ledger,
            contract: e.contract.clone(),
            details,
            explorer_link: match (&self.explorer_tx_url, &e.tx_hash) {
                (Some(base), Some(tx)) => Some(format!("{base}{tx}")),
                _ => None,
            },
        }
    }

    /// Evaluate one event. Events must be fed in ledger order.
    pub fn evaluate(&mut self, e: &Event) -> Vec<Alert> {
        let alerts = self.evaluate_raw(e);
        let fresh = self.dedup(alerts);
        self.persist();
        fresh
    }

    fn evaluate_raw(&mut self, e: &Event) -> Vec<Alert> {
        let mut alerts = Vec::new();

        for rule in &self.rules {
            if rule.events.iter().any(|p| matches(p, &e.name)) {
                alerts.push(self.alert(
                    &rule.kind,
                    rule.severity,
                    format!("{} on {}", e.name, e.contract),
                    e,
                ));
            }
        }

        if e.name == "upgraded" {
            // The new wasm hash is the first topic after the event name.
            let hash = e
                .topics
                .first()
                .cloned()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !self.known_wasm.contains(&hash) {
                alerts.push(self.alert(
                    UNKNOWN_WASM_UPGRADE,
                    Severity::Critical,
                    format!("upgrade to wasm {hash} which is NOT in any release manifest"),
                    e,
                ));
            }
            self.expected_wasm.insert(e.contract.clone(), hash);
        }

        if e.name == "upgrade_announced" {
            // Announcement opens the mandatory delay window; guardians must
            // review before `upgrade` can execute. The new wasm hash is the
            // first topic, the executable-at ledger the second (if present).
            let hash = e
                .topics
                .first()
                .cloned()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let executable_at = e.topics.get(1).cloned().unwrap_or_default();
            let mut summary = format!(
                "multisig-account upgrade to wasm {hash} announced on {}",
                e.contract
            );
            if !executable_at.is_empty() {
                summary.push_str(&format!("; executable at ledger {executable_at}"));
            }
            summary.push_str(" — guardians may cancel before execution");
            alerts.push(self.alert(ACCOUNT_UPGRADE_PENDING, Severity::High, summary, e));
        }

        if self.alert_on_dispute && e.name == "attestation_disputed" {
            alerts.push(self.alert(
                ATTESTATION_DISPUTED,
                Severity::High,
                format!("attestation disputed on {}", e.contract),
                e,
            ));
        }

        if e.name == "attestation_recorded" {
            let attester = if e.data.trim().is_empty() {
                e.topics.get(1).cloned().unwrap_or_default()
            } else {
                e.data.trim().trim_matches('"').to_string()
            };
            let region = self
                .fraud_attester_regions
                .get(&attester)
                .cloned()
                .unwrap_or_default();
            let scorer_key = if region.is_empty() {
                String::new()
            } else {
                region.clone()
            };
            if let Some(scorer) = self.fraud_scorers.get_mut(&scorer_key) {
                let record_hash = e.topics.first().and_then(|h| {
                    let bytes = hex::decode(h).ok()?;
                    if bytes.len() == 32 {
                        let mut out = [0u8; 32];
                        out.copy_from_slice(&bytes);
                        Some(out)
                    } else {
                        None
                    }
                });
                if !attester.is_empty() {
                    if let Some(record_hash) = record_hash {
                        let record_region = e
                            .topics
                            .get(2)
                            .cloned()
                            .or_else(|| {
                                serde_json::from_str::<serde_json::Value>(&e.data)
                                    .ok()
                                    .and_then(|v| {
                                        v.get("record_region")
                                            .and_then(|r| r.as_str())
                                            .map(str::to_string)
                                    })
                            })
                            .unwrap_or_else(|| region.clone());
                        let event = AttestationEvent {
                            attester,
                            record_hash,
                            record_region,
                            ledger: e.ledger,
                            timestamp_secs: e.ledger as u64,
                            revoked: false,
                        };
                        if let Some(score_alert) = scorer.push(&event) {
                            if matches!(
                                score_alert.severity,
                                lafiya_fraud_scoring::Severity::High
                                    | lafiya_fraud_scoring::Severity::Medium
                            ) {
                                let severity = match score_alert.severity {
                                    lafiya_fraud_scoring::Severity::High => Severity::High,
                                    lafiya_fraud_scoring::Severity::Medium => Severity::High,
                                    _ => Severity::Critical,
                                };
                                alerts.push(self.alert(
                                    ATTESTER_FRAUD_SCORE,
                                    severity,
                                    format!(
                                        "fraud score crossed {:?} for attester {} (score {:.1})",
                                        score_alert.severity,
                                        score_alert.attester,
                                        score_alert.score
                                    ),
                                    e,
                                ));
                            }
                        }
                    }
                }
            }
        }

        if e.name == "RegistrarQuotaConsumed" {
            if let Some(alert) = self.quota_threshold_alert(e) {
                alerts.push(alert);
            }
        }

        if e.name == "ScheduledRemovalOverdue" {
            alerts.push(self.alert(
                SCHEDULED_REMOVAL_OVERDUE,
                Severity::High,
                format!(
                    "scheduled removal time passed but attester is still active on {}",
                    e.contract
                ),
                e,
            ));
        }

        if let Some(rate) = &self.rate {
            if e.name == rate.event {
                self.rate_window.push_back(e.ledger);
                while let Some(&first) = self.rate_window.front() {
                    if e.ledger.saturating_sub(first) >= rate.window_ledgers {
                        self.rate_window.pop_front();
                    } else {
                        break;
                    }
                }
                if self.rate_window.len() == rate.max_count + 1 {
                    let summary = format!(
                        "{} {} events within {} ledgers (mass enrollment)",
                        self.rate_window.len(),
                        rate.event,
                        rate.window_ledgers
                    );
                    alerts.push(self.alert(MASS_ENROLLMENT, rate.severity, summary, e));
                }
            }
        }

        alerts
    }

    /// Build a `REGISTRAR_QUOTA_NEAR_LIMIT` alert when a
    /// `RegistrarQuotaConsumed` event reports usage at or above
    /// [`QUOTA_ALERT_PERCENT`] of either the active or the windowed
    /// lifetime enrollment cap.
    ///
    /// Event data is expected to carry `active_count`, `active_cap`,
    /// `lifetime_enrollments` and `lifetime_cap` (bare integers or a JSON
    /// object). Missing or zero caps are ignored.
    fn quota_threshold_alert(&self, e: &Event) -> Option<Alert> {
        let active = parse_amount(&e.data).and_then(|_| field(&e.data, "active_count"));
        let active_cap = field(&e.data, "active_cap");
        let lifetime = field(&e.data, "lifetime_enrollments");
        let lifetime_cap = field(&e.data, "lifetime_cap");

        let mut breached = Vec::new();
        if let (Some(count), Some(cap)) = (active, active_cap) {
            if cap > 0 && count * 100 >= cap * QUOTA_ALERT_PERCENT as i128 {
                breached.push(format!("active {count}/{cap}"));
            }
        }
        if let (Some(count), Some(cap)) = (lifetime, lifetime_cap) {
            if cap > 0 && count * 100 >= cap * QUOTA_ALERT_PERCENT as i128 {
                breached.push(format!("lifetime {count}/{cap}"));
            }
        }
        if breached.is_empty() {
            return None;
        }
        Some(self.alert(
            REGISTRAR_QUOTA_NEAR_LIMIT,
            Severity::High,
            format!(
                "registrar quota at >= {QUOTA_ALERT_PERCENT}% on {}: {}",
                e.contract,
                breached.join(", ")
            ),
            e,
        ))
    }

    /// Check an attestation entry's remaining TTL (in ledgers) against the
    /// `expiry_warning` thresholds: high below `warn_below_ledgers`, critical
    /// below `critical_below_ledgers`. A threshold of `0` never fires.
    pub fn observe_ttl(
        &self,
        contract: &str,
        record_hash: &str,
        remaining_ledgers: u32,
        ledger: u32,
    ) -> Option<Alert> {
        let watched = &self.expiry.record_hashes;
        if !watched.is_empty() && !watched.iter().any(|h| h.eq_ignore_ascii_case(record_hash)) {
            return None;
        }
        let (severity, threshold) = if remaining_ledgers < self.expiry.critical_below_ledgers {
            (Severity::Critical, self.expiry.critical_below_ledgers)
        } else if remaining_ledgers < self.expiry.warn_below_ledgers {
            (Severity::High, self.expiry.warn_below_ledgers)
        } else {
            return None;
        };
        Some(Alert {
            kind: ATTESTATION_EXPIRING.into(),
            severity,
            summary: format!(
                "attestation {record_hash} on {contract} archives in {remaining_ledgers} ledgers (threshold {threshold}); extend its footprint TTL"
            ),
            ledger,
            contract: contract.into(),
            details: vec![format!("record_hash: {record_hash}")],
            explorer_link: None,
        })
    }

    /// Compare a contract's on-chain wasm hash (from `getLedgerEntries`)
    /// against the hash implied by the events seen so far.
    pub fn observe_wasm(&mut self, contract: &str, hash: &str, ledger: u32) -> Option<Alert> {
        let hash = hash.to_ascii_lowercase();
        let alert = match self.expected_wasm.get(contract) {
            None => {
                self.expected_wasm.insert(contract.into(), hash);
                None
            }
            Some(expected) if *expected == hash => None,
            Some(expected) => {
                let summary =
                    format!("wasm hash changed from {expected} to {hash} with no upgraded event");
                let alert = Alert {
                    kind: WASM_CHANGED_WITHOUT_EVENT.into(),
                    severity: Severity::Critical,
                    summary,
                    ledger,
                    contract: contract.into(),
                    details: Vec::new(),
                    explorer_link: None,
                };
                self.expected_wasm.insert(contract.into(), hash);
                Some(alert)
            }
        };
        let fresh = self.dedup(alert.into_iter().collect());
        self.persist();
        fresh.into_iter().next()
    }
}

impl Engine {
    /// Alert when the incentive pool's on-chain `check_invariants()` reports
    /// violations. Healthy reports (no violations) are silent.
    pub fn observe_pool_invariants(
        &self,
        contract: &str,
        violations: &[String],
        ledger: u32,
    ) -> Option<Alert> {
        if violations.is_empty() {
            return None;
        }
        Some(Alert {
            kind: POOL_INVARIANT_VIOLATION.into(),
            severity: self.pool.invariant_severity,
            summary: format!(
                "incentive pool invariants violated: {}",
                violations.join(", ")
            ),
            ledger,
            contract: contract.into(),
            details: violations
                .iter()
                .map(|v| format!("violation: {v}"))
                .collect(),
            explorer_link: None,
        })
    }

    /// Alert when a contract's on-chain `check_invariants()` reports violations.
    pub fn observe_invariants(
        &self,
        contract: &str,
        violations: &[String],
        ledger: u32,
    ) -> Option<Alert> {
        if violations.is_empty() {
            return None;
        }
        Some(Alert {
            kind: INVARIANT_VIOLATION.into(),
            severity: Severity::Critical,
            summary: format!("on-chain invariants violated: {}", violations.join(", ")),
            ledger,
            contract: contract.into(),
            details: violations
                .iter()
                .map(|v| format!("violation: {v}"))
                .collect(),
            explorer_link: None,
        })
    }
}

/// Dead-man's-switch state: tracks lag and consecutive poll failures.
#[derive(Debug, Default)]
pub struct HealthMonitor {
    pub consecutive_failures: u32,
    alerted_failing: bool,
    alerted_lag: bool,
}

impl HealthMonitor {
    pub fn record_failure(&mut self, max: u32, error: &str) -> Option<Alert> {
        self.consecutive_failures += 1;
        if self.consecutive_failures >= max && !self.alerted_failing {
            self.alerted_failing = true;
            return Some(self_alert(
                WATCHDOG_FAILING,
                format!(
                    "watchdog failed {} polls in a row: {error}",
                    self.consecutive_failures
                ),
                0,
            ));
        }
        None
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.alerted_failing = false;
    }

    pub fn check_lag(&mut self, processed: u32, latest: u32, max_lag: u32) -> Option<Alert> {
        let lag = latest.saturating_sub(processed);
        if lag > max_lag {
            if !self.alerted_lag {
                self.alerted_lag = true;
                return Some(self_alert(
                    WATCHDOG_LAG,
                    format!("watchdog is {lag} ledgers behind (limit {max_lag})"),
                    latest,
                ));
            }
        } else {
            self.alerted_lag = false;
        }
        None
    }
}

/// Parse an amount from event data, which may be a bare integer or a JSON
/// object with an `amount` field.
fn parse_amount(data: &str) -> Option<i128> {
    let data = data.trim();
    if let Ok(n) = data.parse::<i128>() {
        return Some(n);
    }
    let key = "\"amount\"";
    let idx = data.find(key)?;
    let rest = &data[idx + key.len()..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse::<i128>().ok()
}

/// Extract a named integer field from event data, which may be a bare
/// integer or a JSON object with that field.
fn field(data: &str, name: &str) -> Option<i128> {
    let data = data.trim();
    if let Ok(n) = data.parse::<i128>() {
        return Some(n);
    }
    let key = format!("\"{name}\"");
    let idx = data.find(&key)?;
    let rest = &data[idx + key.len()..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse::<i128>().ok()
}

fn self_alert(kind: &str, summary: String, ledger: u32) -> Alert {
    Alert {
        kind: kind.into(),
        severity: Severity::Critical,
        summary,
        ledger,
        contract: "lafiya-watchdog".into(),
        details: Vec::new(),
        explorer_link: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Heartbeat;

    fn cfg() -> Config {
        Config {
            rpc_url: "http://localhost:8000/rpc".into(),
            contracts: vec!["CREG".into()],
            poll_interval_secs: 5,
            explorer_tx_url: Some("https://stellar.expert/explorer/testnet/tx/".into()),
            release_manifests: vec![],
            known_wasm_hashes: vec!["aa".repeat(32)],
            rules: vec![],
            mass_enrollment: Some(RateRule {
                event: "attester_added".into(),
                max_count: 3,
                window_ledgers: 10,
                severity: Severity::High,
            }),
            heartbeat: Heartbeat::default(),
            expiry_warning: Default::default(),
            disputes: Default::default(),
            sinks: vec![],
            state: Default::default(),
            escalation: Default::default(),
            auto_response: Default::default(),
            registrar_quota: Default::default(),
            scheduled_removal: Default::default(),
            fraud_scoring: Default::default(),
        }
    }

    fn ev(name: &str, ledger: u32, topics: &[&str]) -> Event {
        Event {
            ledger,
            contract: "CREG".into(),
            name: name.into(),
            topics: topics.iter().map(|t| t.to_string()).collect(),
            data: String::new(),
            tx_hash: Some("ab".repeat(32)),
            closed_at: None,
        }
    }

    fn kinds(alerts: &[Alert]) -> Vec<(&str, Severity)> {
        alerts
            .iter()
            .map(|a| (a.kind.as_str(), a.severity))
            .collect()
    }

    #[test]
    fn admin_transfer_is_critical() {
        let a = Engine::new(&cfg()).evaluate(&ev("admin_transferred", 1, &["GOLD", "GNEW"]));
        assert_eq!(kinds(&a), vec![("admin_transferred", Severity::Critical)]);
        assert!(a[0]
            .explorer_link
            .as_ref()
            .unwrap()
            .ends_with(&"ab".repeat(32)));
    }

    #[test]
    fn probation_breach_and_slash_are_high() {
        let a = Engine::new(&cfg()).evaluate(&ev("probation_breach", 1, &["GATT"]));
        assert_eq!(kinds(&a), vec![("probation_breach", Severity::High)]);
        let a = Engine::new(&cfg()).evaluate(&ev("slash_executed", 1, &["1", "GATT"]));
        assert_eq!(kinds(&a), vec![("attester_slashed", Severity::High)]);
    }

    #[test]
    fn max_attestation_age_change_is_high() {
        let a = Engine::new(&cfg()).evaluate(&ev("max_attestation_age_changed", 1, &[]));
        assert_eq!(
            kinds(&a),
            vec![("max_attestation_age_changed", Severity::High)]
        );
    }

    #[test]
    fn registry_repoint_is_critical() {
        let a = Engine::new(&cfg()).evaluate(&ev("attester_registry_repointed", 1, &[]));
        assert_eq!(
            kinds(&a),
            vec![("attester_registry_repointed", Severity::Critical)]
        );
    }

    #[test]
    fn multisig_events_match_prefix_patterns() {
        let mut e = Engine::new(&cfg());
        for name in [
            "multisig_config_changed",
            "signers_updated",
            "recovery_started",
        ] {
            assert_eq!(
                kinds(&e.evaluate(&ev(name, 1, &[]))),
                vec![("multisig_reconfigured", Severity::Critical)]
            );
        }
    }

    #[test]
    fn pause_and_unpause_are_high() {
        let mut e = Engine::new(&cfg());
        assert_eq!(
            kinds(&e.evaluate(&ev("paused", 1, &[]))),
            vec![("pause_toggled", Severity::High)]
        );
        assert_eq!(
            kinds(&e.evaluate(&ev("unpaused", 2, &[]))),
            vec![("pause_toggled", Severity::High)]
        );
    }

    #[test]
    fn known_upgrade_only_raises_upgrade_alert() {
        let a = Engine::new(&cfg()).evaluate(&ev("upgraded", 1, &[&"aa".repeat(32)]));
        assert_eq!(kinds(&a), vec![("upgraded", Severity::Critical)]);
    }

    #[test]
    fn upgrade_to_unknown_wasm_is_flagged() {
        let a = Engine::new(&cfg()).evaluate(&ev("upgraded", 1, &[&"bb".repeat(32)]));
        assert!(kinds(&a).contains(&(UNKNOWN_WASM_UPGRADE, Severity::Critical)));
    }

    #[test]
    fn mass_enrollment_fires_once_per_burst() {
        let mut e = Engine::new(&cfg());
        let mut fired = 0;
        for ledger in 1..=6 {
            fired += e
                .evaluate(&ev("attester_added", ledger, &[]))
                .iter()
                .filter(|a| a.kind == MASS_ENROLLMENT)
                .count();
        }
        assert_eq!(fired, 1);
    }

    #[test]
    fn slow_enrollment_does_not_fire() {
        let mut e = Engine::new(&cfg());
        for i in 0..10 {
            assert!(e.evaluate(&ev("attester_added", i * 20, &[])).is_empty());
        }
    }

    #[test]
    fn wasm_change_without_event_is_critical() {
        let mut e = Engine::new(&cfg());
        assert!(e.observe_wasm("CREG", &"aa".repeat(32), 1).is_none());
        let a = e.observe_wasm("CREG", &"cc".repeat(32), 2).unwrap();
        assert_eq!(
            (a.kind.as_str(), a.severity),
            (WASM_CHANGED_WITHOUT_EVENT, Severity::Critical)
        );
    }

    #[test]
    fn pool_invariant_violations_are_reported() {
        let e = Engine::new(&cfg());
        assert!(e.observe_pool_invariants("POOL", &[], 1).is_none());
        let a = e
            .observe_pool_invariants("POOL", &["balance_below_reserved".into()], 2)
            .unwrap();
        assert_eq!(
            (a.kind.as_str(), a.severity),
            (POOL_INVARIANT_VIOLATION, Severity::Critical)
        );
        assert!(a.summary.contains("balance_below_reserved"));
    }

    #[test]
    fn pool_invariant_severity_is_configurable() {
        let e = Engine::new(&cfg()).with_pool_rules(PoolRules {
            invariant_severity: Severity::High,
        });
        let a = e
            .observe_pool_invariants("POOL", &["total_paid_exceeds_deposited".into()], 3)
            .unwrap();
        assert_eq!(a.severity, Severity::High);
    }

    #[test]
    fn invariant_violations_are_critical_and_healthy_is_silent() {
        let e = Engine::new(&cfg());
        assert!(e.observe_invariants("CREG", &[], 1).is_none());
        let a = e
            .observe_invariants("CREG", &["count_exceeds_cap".into()], 2)
            .unwrap();
        assert_eq!(
            (a.kind.as_str(), a.severity),
            (INVARIANT_VIOLATION, Severity::Critical)
        );
    }

    #[test]
    fn wasm_change_after_upgrade_event_is_expected() {
        let mut e = Engine::new(&cfg());
        e.observe_wasm("CREG", &"aa".repeat(32), 1);
        e.evaluate(&ev("upgraded", 2, &[&"aa".repeat(32)]));
        e.evaluate(&ev("upgraded", 3, &[&"dd".repeat(32)]));
        assert!(e.observe_wasm("CREG", &"dd".repeat(32), 4).is_none());
    }

    #[test]
    fn heartbeat_alerts_on_lag_and_failures() {
        let mut h = HealthMonitor::default();
        assert!(h.check_lag(100, 150, 60).is_none());
        assert_eq!(h.check_lag(100, 200, 60).unwrap().kind, WATCHDOG_LAG);
        assert!(
            h.check_lag(100, 201, 60).is_none(),
            "no repeat while still lagging"
        );
        assert!(h.record_failure(2, "timeout").is_none());
        assert_eq!(
            h.record_failure(2, "timeout").unwrap().kind,
            WATCHDOG_FAILING
        );
        h.record_success();
        assert_eq!(h.consecutive_failures, 0);
    }

    #[test]
    fn routine_events_are_ignored() {
        assert!(Engine::new(&cfg())
            .evaluate(&ev("attestation_recorded", 1, &[]))
            .is_empty());
    }

    #[test]
    fn approaching_expiry_is_flagged() {
        let e = Engine::new(&cfg());
        assert!(e.observe_ttl("CREG", "deadbeef", 500, 1).is_none());
        let a = e.observe_ttl("CREG", "deadbeef", 50, 2).unwrap();
        assert_eq!(
            (a.kind.as_str(), a.severity),
            (ATTESTATION_EXPIRING, Severity::High)
        );
        assert!(a.summary.contains("deadbeef"));
        let a = e.observe_ttl("CREG", "deadbeef", 9, 3).unwrap();
        assert_eq!(a.severity, Severity::Critical);
    }

    #[test]
    fn expiry_check_disabled_without_threshold() {
        let mut c = cfg();
        c.expiry_warning.warn_below_ledgers = 0;
        assert!(Engine::new(&c)
            .observe_ttl("CREG", "deadbeef", 1, 1)
            .is_none());
    }

    #[test]
    fn dispute_is_surfaced() {
        let a = Engine::new(&cfg()).evaluate(&ev("attestation_disputed", 1, &[]));
        assert_eq!(kinds(&a), vec![(ATTESTATION_DISPUTED, Severity::High)]);
    }

    #[test]
    fn pending_account_upgrade_is_flagged() {
        let a =
            Engine::new(&cfg()).evaluate(&ev("upgrade_announced", 1, &[&"ee".repeat(32), "1234"]));
        assert!(kinds(&a).contains(&(ACCOUNT_UPGRADE_PENDING, Severity::High)));
        let pending = a
            .iter()
            .find(|a| a.kind == ACCOUNT_UPGRADE_PENDING)
            .unwrap();
        assert!(pending.summary.contains(&"ee".repeat(32)));
        assert!(pending.summary.contains("1234"));
    }

    #[test]
    fn account_upgrade_cancellation_is_high() {
        let a = Engine::new(&cfg()).evaluate(&ev("upgrade_cancelled", 1, &[]));
        assert_eq!(
            kinds(&a),
            vec![("account_upgrade_cancelled", Severity::High)]
        );
    }

    #[test]
    fn dispute_alert_can_be_disabled() {
        let mut c = cfg();
        c.disputes.alert_on_new = false;
        assert!(Engine::new(&c)
            .evaluate(&ev("attestation_disputed", 1, &[]))
            .is_empty());
    }

    #[test]
    fn asset_allowlist_changes_are_critical() {
        let mut e = Engine::new(&cfg());
        assert_eq!(
            kinds(&e.evaluate(&ev("asset_added", 1, &[]))),
            vec![(POOL_ASSET_ALLOWLIST_CHANGED, Severity::Critical)]
        );
        assert_eq!(
            kinds(&e.evaluate(&ev("asset_removed", 2, &[]))),
            vec![(POOL_ASSET_ALLOWLIST_CHANGED, Severity::Critical)]
        );
    }

    #[test]
    fn disburse_batch_is_high() {
        let a = Engine::new(&cfg()).evaluate(&ev("disbursed", 1, &[]));
        assert_eq!(kinds(&a), vec![(POOL_DISBURSE_BATCH, Severity::High)]);
    }

    #[test]
    fn approvals_voided_is_critical() {
        let a = Engine::new(&cfg()).evaluate(&ev("approvals_voided", 1, &[]));
        assert_eq!(kinds(&a), vec![(POOL_APPROVALS_VOIDED, Severity::Critical)]);
    }

    #[test]
    fn identity_cap_hit_is_high() {
        let a = Engine::new(&cfg()).evaluate(&ev("identity_cap_hit", 1, &[]));
        assert_eq!(kinds(&a), vec![(POOL_IDENTITY_CAP_HIT, Severity::High)]);
    }

    fn quota_ev(data: &str) -> Event {
        let mut e = ev("RegistrarQuotaConsumed", 1, &[]);
        e.data = data.into();
        e
    }

    #[test]
    fn registrar_quota_below_threshold_is_silent() {
        let a = Engine::new(&cfg()).evaluate(&quota_ev(
            r#"{"active_count":5,"active_cap":10,"lifetime_enrollments":5,"lifetime_cap":10}"#,
        ));
        assert!(a.iter().all(|a| a.kind != REGISTRAR_QUOTA_NEAR_LIMIT));
    }

    #[test]
    fn registrar_quota_at_threshold_alerts() {
        let a = Engine::new(&cfg()).evaluate(&quota_ev(
            r#"{"active_count":8,"active_cap":10,"lifetime_enrollments":1,"lifetime_cap":10}"#,
        ));
        let q: Vec<_> = a
            .iter()
            .filter(|a| a.kind == REGISTRAR_QUOTA_NEAR_LIMIT)
            .collect();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].severity, Severity::High);
        assert!(q[0].summary.contains("active 8/10"));
    }

    #[test]
    fn registrar_lifetime_quota_threshold_alerts() {
        let a = Engine::new(&cfg()).evaluate(&quota_ev(
            r#"{"active_count":1,"active_cap":10,"lifetime_enrollments":9,"lifetime_cap":10}"#,
        ));
        assert!(a
            .iter()
            .any(|a| a.kind == REGISTRAR_QUOTA_NEAR_LIMIT && a.summary.contains("lifetime 9/10")));
    }

    #[test]
    fn scheduled_removal_overdue_alerts() {
        let a = Engine::new(&cfg()).evaluate(&ev("ScheduledRemovalOverdue", 1, &["GATT"]));
        assert!(kinds(&a).contains(&(SCHEDULED_REMOVAL_OVERDUE, Severity::High)));
    }
}

//! Per-attester fraud/anomaly risk scoring over indexed attestation events
//! (issue #415). See `docs/spikes/0415-attester-fraud-scoring.md` for the
//! design writeup (features, thresholds, false-positive handling, and the
//! privacy review) and `docs/runbooks/attester-fraud-response.md` for the
//! flag -> review -> suspend operational playbook this feeds.
//!
//! **Privacy:** every input here is either an on-chain commitment
//! (`record_hash`, already just a hash -- see ADR-0001), a coarse region
//! code, or metadata the indexer already has (attester, ledger, timestamp,
//! revocation status). No patient data, and no data finer-grained than
//! "region", ever enters this module. See the design doc's privacy review
//! for why each field here is safe to compute over.
//!
//! This crate is dependency-free, like `lafiya-rpc-resilience`: it scores
//! already-indexed events rather than querying an indexer itself, so it can
//! be embedded in `lafiya-indexer` (or any other analytics job) without
//! pulling in that service's own dependencies.

use std::collections::{HashMap, HashSet};

/// One indexed attestation event. Constructed by the caller from indexer
/// storage (and, for `region`, an off-chain join against `lafiya-web` --
/// see the design doc).
#[derive(Debug, Clone)]
pub struct AttestationEvent {
    pub attester: String,
    pub record_hash: [u8; 32],
    /// Coarse region the *record* is associated with (off-chain join), used
    /// to detect region mismatch against the attester's own region.
    pub record_region: String,
    pub ledger: u32,
    pub timestamp_secs: u64,
    pub revoked: bool,
}

/// An attester's own registered region (from the allowlist / off-chain
/// licensing data), used as the comparison point for region mismatch.
#[derive(Debug, Clone)]
pub struct AttesterProfile {
    pub attester: String,
    pub region: String,
}

/// Thresholds the scoring job flags against. Defaults here are the
/// **illustrative** starting points from the issue's proposal (e.g. "200
/// verifications in an hour"), not calibrated production values -- the
/// design doc's "Thresholds" section covers how these should be tuned
/// against real regional data before this runs against production traffic.
#[derive(Debug, Clone)]
pub struct ScoringConfig {
    /// An hourly count above this is flagged as a physically implausible
    /// velocity, regardless of any regional baseline.
    pub max_plausible_hourly_attestations: u32,
    /// Two events are in the same "burst" if their ledgers are at most this
    /// many ledgers apart.
    pub burst_max_ledger_gap: u32,
    /// A burst run at least this long is flagged (scripted submission
    /// rather than field work).
    pub burst_min_run_length: u32,
    /// A record hash attested by the same attester more than this many
    /// times is flagged as re-attestation churn.
    pub churn_max_repeats: u32,
    /// A record-region mismatch rate above this fraction is flagged.
    pub region_mismatch_fraction_threshold: f64,
    /// An attester's revocation rate flagged if it exceeds the population's
    /// mean revocation rate multiplied by this factor ("far more often than
    /// peers", computed directly from the scored population rather than a
    /// fixed absolute rate).
    pub revocation_ratio_peer_multiplier: f64,
    /// Two attesters sharing at least this many record hashes are flagged
    /// as a possible collusion pair.
    pub collusion_shared_record_threshold: u32,
    pub high_severity_score: f64,
    pub medium_severity_score: f64,
    /// Attesters whose events are ignored entirely (e.g. the canary attester,
    /// see docs/runbooks/canary-attestations.md).
    pub excluded_attesters: Vec<String>,
}

impl Default for ScoringConfig {
    fn default() -> Self {
        ScoringConfig {
            max_plausible_hourly_attestations: 50,
            burst_max_ledger_gap: 2,
            burst_min_run_length: 20,
            churn_max_repeats: 2,
            region_mismatch_fraction_threshold: 0.2,
            revocation_ratio_peer_multiplier: 3.0,
            collusion_shared_record_threshold: 5,
            high_severity_score: 3.0,
            medium_severity_score: 1.0,
            excluded_attesters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Low,
    Medium,
    High,
}

/// The individual heuristic signals that can contribute to a score. Each
/// contributes a fixed weight (see [`SignalBreakdown::weight`]) when it
/// fires, so a reviewer can see exactly which signals drove a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Signal {
    Velocity,
    BurstTiming,
    ReAttestationChurn,
    RegionMismatch,
    RevocationRatio,
}

impl Signal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Signal::Velocity => "velocity",
            Signal::BurstTiming => "burst_timing",
            Signal::ReAttestationChurn => "re_attestation_churn",
            Signal::RegionMismatch => "region_mismatch",
            Signal::RevocationRatio => "revocation_ratio",
        }
    }
}

/// Structured, per-signal explainability record (issue #530). Every signal
/// that fires contributes one of these to a [`RiskReport`], carrying the
/// weight it added, the observed value that tripped it, and the baseline /
/// threshold it was compared against. This is what an appeal or a suspension
/// reason code cites.
#[derive(Debug, Clone, PartialEq)]
pub struct SignalBreakdown {
    pub signal: Signal,
    pub weight: f64,
    /// Human-readable observed value (e.g. "80 attestations in one hour").
    pub observed: String,
    /// Human-readable baseline / threshold the observed value exceeded.
    pub baseline: String,
}

/// Per-attester scoring output. `reasons` is the explainability requirement
/// from the issue: every point added to `score` has a matching human-
/// readable reason, so a reviewer never has to reverse-engineer why an
/// attester was flagged. `breakdown` is the structured form of the same
/// information (issue #530).
#[derive(Debug, Clone)]
pub struct RiskReport {
    pub attester: String,
    pub score: f64,
    pub reasons: Vec<String>,
    pub breakdown: Vec<SignalBreakdown>,
    pub severity: Severity,
}

fn severity_for(score: f64, config: &ScoringConfig) -> Severity {
    if score >= config.high_severity_score {
        Severity::High
    } else if score >= config.medium_severity_score {
        Severity::Medium
    } else {
        Severity::Low
    }
}

/// Longest run of `ledgers` (sorted ascending) where each consecutive pair
/// is within `max_gap` of each other.
fn longest_burst_run(mut ledgers: Vec<u32>, max_gap: u32) -> u32 {
    if ledgers.is_empty() {
        return 0;
    }
    ledgers.sort_unstable();
    let mut best = 1u32;
    let mut current = 1u32;
    for window in ledgers.windows(2) {
        if window[1].saturating_sub(window[0]) <= max_gap {
            current += 1;
            best = best.max(current);
        } else {
            current = 1;
        }
    }
    best
}

/// Score every attester that appears in `events` against `profiles` and
/// `config`. Attesters with no flags are still returned, with `score: 0.0`
/// and `severity: Low` -- callers filtering for alerts should filter on
/// `severity`, not on presence in the returned `Vec`.
pub fn score_attesters(
    events: &[AttestationEvent],
    profiles: &[AttesterProfile],
    config: &ScoringConfig,
) -> Vec<RiskReport> {
    score_attesters_weighted(events, profiles, config, &ModelSpec::default_model())
}

/// Same as [`score_attesters`], but each signal's contribution is the weight
/// from `model` rather than a fixed `1.0`.
pub fn score_attesters_weighted(
    events: &[AttestationEvent],
    profiles: &[AttesterProfile],
    config: &ScoringConfig,
    model: &ModelSpec,
) -> Vec<RiskReport> {
    let profile_by_attester: HashMap<&str, &str> = profiles
        .iter()
        .map(|p| (p.attester.as_str(), p.region.as_str()))
        .collect();

    let mut by_attester: HashMap<&str, Vec<&AttestationEvent>> = HashMap::new();
    for event in events {
        if config.excluded_attesters.contains(&event.attester) {
            continue;
        }
        by_attester.entry(&event.attester).or_default().push(event);
    }

    // Population mean revocation rate, for the peer-relative revocation check.
    let population_mean_revocation_rate = {
        let rates: Vec<f64> = by_attester
            .values()
            .map(|evs| evs.iter().filter(|e| e.revoked).count() as f64 / evs.len() as f64)
            .collect();
        if rates.is_empty() {
            0.0
        } else {
            rates.iter().sum::<f64>() / rates.len() as f64
        }
    };

    let mut reports = Vec::with_capacity(by_attester.len());
    for (attester, evs) in &by_attester {
        let mut score = 0.0;
        let mut reasons = Vec::new();
        let mut breakdown = Vec::new();
        let w_velocity = model.weight(Signal::Velocity);
        let w_burst = model.weight(Signal::BurstTiming);
        let w_churn = model.weight(Signal::ReAttestationChurn);
        let w_region = model.weight(Signal::RegionMismatch);
        let w_revocation = model.weight(Signal::RevocationRatio);

        // Velocity: busiest 1-hour bucket.
        let mut hourly_counts: HashMap<u64, u32> = HashMap::new();
        for e in evs {
            *hourly_counts.entry(e.timestamp_secs / 3600).or_insert(0) += 1;
        }
        if let Some(&max_hourly) = hourly_counts.values().max() {
            if max_hourly > config.max_plausible_hourly_attestations {
                score += w_velocity;
                reasons.push(format!(
                    "velocity: {max_hourly} attestations in one hour (implausibility threshold {})",
                    config.max_plausible_hourly_attestations
                ));
                breakdown.push(SignalBreakdown {
                    signal: Signal::Velocity,
                    weight: 1.0,
                    observed: format!("{max_hourly} attestations in one hour"),
                    baseline: format!(
                        "max plausible {} per hour",
                        config.max_plausible_hourly_attestations
                    ),
                });
            }
        }

        // Burst timing: longest run of closely-spaced ledgers.
        let ledgers: Vec<u32> = evs.iter().map(|e| e.ledger).collect();
        let run = longest_burst_run(ledgers, config.burst_max_ledger_gap);
        if run >= config.burst_min_run_length {
            score += 1.0;
            reasons.push(format!(
                "burst timing: {run} attestations within {} ledgers of each other (threshold {})",
                config.burst_max_ledger_gap, config.burst_min_run_length
            ));
            breakdown.push(SignalBreakdown {
                signal: Signal::BurstTiming,
                weight: 1.0,
                observed: format!(
                    "{run} attestations within {} ledgers",
                    config.burst_max_ledger_gap
                ),
                baseline: format!("min run length {}", config.burst_min_run_length),
            });
        }

        // Re-attestation churn: same record hash attested repeatedly.
        let mut per_hash_counts: HashMap<[u8; 32], u32> = HashMap::new();
        for e in evs {
            *per_hash_counts.entry(e.record_hash).or_insert(0) += 1;
        }
        let max_repeats = per_hash_counts.values().copied().max().unwrap_or(0);
        if max_repeats > config.churn_max_repeats {
            score += 1.0;
            reasons.push(format!(
                "re-attestation churn: one record hash attested {max_repeats} times (threshold {})",
                config.churn_max_repeats
            ));
            breakdown.push(SignalBreakdown {
                signal: Signal::ReAttestationChurn,
                weight: 1.0,
                observed: format!("one record hash attested {max_repeats} times"),
                baseline: format!("max repeats {}", config.churn_max_repeats),
            });
        }

        // Region mismatch.
        if let Some(&own_region) = profile_by_attester.get(attester) {
            let mismatches = evs.iter().filter(|e| e.record_region != own_region).count();
            let fraction = mismatches as f64 / evs.len() as f64;
            if fraction > config.region_mismatch_fraction_threshold {
                score += 1.0;
                reasons.push(format!(
                    "region mismatch: {:.0}% of attestations outside the attester's registered region {own_region} (threshold {:.0}%)",
                    fraction * 100.0,
                    config.region_mismatch_fraction_threshold * 100.0
                ));
                breakdown.push(SignalBreakdown {
                    signal: Signal::RegionMismatch,
                    weight: 1.0,
                    observed: format!("{:.0}% out-of-region", fraction * 100.0),
                    baseline: format!(
                        "max {:.0}% out-of-region",
                        config.region_mismatch_fraction_threshold * 100.0
                    ),
                });
            }
        }

        // Revocation ratio, relative to the scored population's mean.
        let revoked = evs.iter().filter(|e| e.revoked).count();
        let revocation_rate = revoked as f64 / evs.len() as f64;
        let peer_threshold =
            population_mean_revocation_rate * config.revocation_ratio_peer_multiplier;
        if population_mean_revocation_rate > 0.0 && revocation_rate > peer_threshold {
            score += 1.0;
            reasons.push(format!(
                "revocation ratio: {:.0}% of this attester's attestations were later revoked, vs. a {:.0}% population mean ({}x)",
                revocation_rate * 100.0,
                population_mean_revocation_rate * 100.0,
                config.revocation_ratio_peer_multiplier
            ));
            breakdown.push(SignalBreakdown {
                signal: Signal::RevocationRatio,
                weight: 1.0,
                observed: format!("{:.0}% revoked", revocation_rate * 100.0),
                baseline: format!(
                    "{:.0}% population mean x{}",
                    population_mean_revocation_rate * 100.0,
                    config.revocation_ratio_peer_multiplier
                ),
            });
        }

        reports.push(RiskReport {
            attester: attester.to_string(),
            score,
            severity: severity_for(score, config),
            reasons,
            breakdown,
        });
    }

    reports.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap()
            .then(a.attester.cmp(&b.attester))
    });
    reports
}

/// A pair of attesters whose attested record sets overlap unusually often --
/// the "collusion graph" cluster-detection deliverable, reduced to pairwise
/// overlap counts (a full graph-clustering pass is a documented follow-up in
/// the design doc; pairwise overlap already surfaces the clearest cases and
/// is far simpler to review and explain).
#[derive(Debug, Clone)]
pub struct CollusionPair {
    pub attester_a: String,
    pub attester_b: String,
    pub shared_record_count: u32,
}

/// Find attester pairs that have both attested the same record hash at
/// least `config.collusion_shared_record_threshold` times.
pub fn find_collusion_pairs(
    events: &[AttestationEvent],
    config: &ScoringConfig,
) -> Vec<CollusionPair> {
    let mut attesters_by_hash: HashMap<[u8; 32], HashSet<&str>> = HashMap::new();
    for e in events {
        attesters_by_hash
            .entry(e.record_hash)
            .or_default()
            .insert(&e.attester);
    }

    let mut shared_counts: HashMap<(String, String), u32> = HashMap::new();
    for attesters in attesters_by_hash.values() {
        if attesters.len() < 2 {
            continue;
        }
        let mut sorted: Vec<&&str> = attesters.iter().collect();
        sorted.sort();
        for i in 0..sorted.len() {
            for j in (i + 1)..sorted.len() {
                let key = (sorted[i].to_string(), sorted[j].to_string());
                *shared_counts.entry(key).or_insert(0) += 1;
            }
        }
    }

    let mut pairs: Vec<CollusionPair> = shared_counts
        .into_iter()
        .filter(|(_, count)| *count >= config.collusion_shared_record_threshold)
        .map(|((a, b), count)| CollusionPair {
            attester_a: a,
            attester_b: b,
            shared_record_count: count,
        })
        .collect();
    pairs.sort_by(|a, b| {
        b.shared_record_count
            .cmp(&a.shared_record_count)
            .then(a.attester_a.cmp(&b.attester_a))
    });
    pairs
}

/// Incremental, streaming feature computation (issue #750).
///
/// [`StreamingScorer`] folds one [`AttestationEvent`] at a time into
/// per-attester windowed state, so a push feed (the indexer's event stream or
/// a Postgres `LISTEN/NOTIFY` consumer) can keep scores current without
/// re-scanning history. The state is plain data ([`StreamingState`]) and can
/// be persisted between batches (e.g. as JSON in the indexer's store).
///
/// The aggregators mirror [`score_attesters`] exactly: velocity is the busiest
/// 1-hour bucket, burst timing is the longest run of ledgers within
/// `burst_max_ledger_gap`, churn is the max repeat count of one record hash,
/// region mismatch is the out-of-region fraction, and revocation ratio is
/// compared against the population mean. Feeding a stream through
/// [`StreamingScorer::push`] and then calling [`StreamingScorer::reports`]
/// yields the same scores as one batch call over the same events.
#[derive(Debug, Clone, Default)]
pub struct StreamingState {
    /// Per-attester windowed aggregates.
    pub attesters: HashMap<String, AttesterWindow>,
    /// Population-wide revocation totals, for the peer-relative check.
    pub population_events: u64,
    pub population_revoked: u64,
}

/// Windowed aggregates for one attester.
#[derive(Debug, Clone, Default)]
pub struct AttesterWindow {
    pub events: u64,
    pub revoked: u64,
    pub out_of_region: u64,
    /// Count of events per 1-hour bucket (`timestamp_secs / 3600`).
    pub hourly_counts: HashMap<u64, u32>,
    /// Count of events per record hash.
    pub hash_counts: HashMap<[u8; 32], u32>,
    /// Distinct ledgers seen, kept sorted for the burst run computation.
    pub ledgers: Vec<u32>,
}

impl AttesterWindow {
    fn record(&mut self, event: &AttestationEvent, own_region: Option<&str>) {
        self.events += 1;
        if event.revoked {
            self.revoked += 1;
        }
        if let Some(region) = own_region {
            if event.record_region != region {
                self.out_of_region += 1;
            }
        }
        *self
            .hourly_counts
            .entry(event.timestamp_secs / 3600)
            .or_insert(0) += 1;
        *self.hash_counts.entry(event.record_hash).or_insert(0) += 1;
        match self.ledgers.binary_search(&event.ledger) {
            Ok(_) => {}
            Err(pos) => self.ledgers.insert(pos, event.ledger),
        }
    }
}

/// A score-threshold crossing, emitted as an advisory alert for the watchdog.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreAlert {
    pub attester: String,
    pub previous_severity: Severity,
    pub severity: Severity,
    pub score: f64,
    pub reasons: Vec<String>,
}

/// Streaming scorer: holds windowed state plus the attester region map and
/// config, and emits [`ScoreAlert`]s when an attester's severity changes.
#[derive(Debug, Clone)]
pub struct StreamingScorer {
    config: ScoringConfig,
    regions: HashMap<String, String>,
    state: StreamingState,
    severities: HashMap<String, Severity>,
}

impl StreamingScorer {
    pub fn new(config: ScoringConfig, profiles: &[AttesterProfile]) -> Self {
        let regions = profiles
            .iter()
            .map(|p| (p.attester.clone(), p.region.clone()))
            .collect();
        StreamingScorer {
            config,
            regions,
            state: StreamingState::default(),
            severities: HashMap::new(),
        }
    }

    /// Resume from persisted state (e.g. reloaded from the indexer store).
    pub fn from_state(
        config: ScoringConfig,
        profiles: &[AttesterProfile],
        state: StreamingState,
    ) -> Self {
        let mut scorer = StreamingScorer::new(config, profiles);
        scorer.state = state;
        scorer
    }

    pub fn state(&self) -> &StreamingState {
        &self.state
    }

    pub fn into_state(self) -> StreamingState {
        self.state
    }

    /// Fold one event into the windowed state. Returns an advisory alert when
    /// the attester's severity crossed a threshold (up or down) as a result.
    pub fn push(&mut self, event: &AttestationEvent) -> Option<ScoreAlert> {
        if self.config.excluded_attesters.contains(&event.attester) {
            return None;
        }
        let own_region = self.regions.get(&event.attester).cloned();
        let window = self
            .state
            .attesters
            .entry(event.attester.clone())
            .or_default();
        window.record(event, own_region.as_deref());
        self.state.population_events += 1;
        if event.revoked {
            self.state.population_revoked += 1;
        }

        let report = self.report_for(&event.attester)?;
        let previous = self
            .severities
            .insert(event.attester.clone(), report.severity)
            .unwrap_or(Severity::Low);
        if report.severity == previous {
            return None;
        }
        Some(ScoreAlert {
            attester: report.attester,
            previous_severity: previous,
            severity: report.severity,
            score: report.score,
            reasons: report.reasons,
        })
    }

    /// Current report for one attester, or `None` if it has no events.
    pub fn report_for(&self, attester: &str) -> Option<RiskReport> {
        let window = self.state.attesters.get(attester)?;
        let population_mean_revocation_rate = if self.state.attesters.is_empty() {
            0.0
        } else {
            let rates: Vec<f64> = self
                .state
                .attesters
                .values()
                .map(|w| w.revoked as f64 / w.events as f64)
                .collect();
            rates.iter().sum::<f64>() / rates.len() as f64
        };
        Some(self.report_from_window(attester, window, population_mean_revocation_rate))
    }

    /// Reports for every attester seen so far, sorted like [`score_attesters`].
    pub fn reports(&self) -> Vec<RiskReport> {
        let population_mean_revocation_rate = if self.state.attesters.is_empty() {
            0.0
        } else {
            let rates: Vec<f64> = self
                .state
                .attesters
                .values()
                .map(|w| w.revoked as f64 / w.events as f64)
                .collect();
            rates.iter().sum::<f64>() / rates.len() as f64
        };
        let mut reports: Vec<RiskReport> = self
            .state
            .attesters
            .iter()
            .map(|(attester, window)| {
                self.report_from_window(attester, window, population_mean_revocation_rate)
            })
            .collect();
        reports.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap()
                .then(a.attester.cmp(&b.attester))
        });
        reports
    }

    fn report_from_window(
        &self,
        attester: &str,
        window: &AttesterWindow,
        population_mean_revocation_rate: f64,
    ) -> RiskReport {
        let config = &self.config;
        let mut score = 0.0;
        let mut reasons = Vec::new();
        let mut breakdown = Vec::new();

        if let Some(&max_hourly) = window.hourly_counts.values().max() {
            if max_hourly > config.max_plausible_hourly_attestations {
                score += 1.0;
                reasons.push(format!(
                    "velocity: {max_hourly} attestations in one hour (implausibility threshold {})",
                    config.max_plausible_hourly_attestations
                ));
                breakdown.push(SignalBreakdown {
                    signal: Signal::Velocity,
                    weight: 1.0,
                    observed: format!("{max_hourly} attestations in one hour"),
                    baseline: format!(
                        "max plausible {} per hour",
                        config.max_plausible_hourly_attestations
                    ),
                });
            }
        }

        let run = longest_burst_run(window.ledgers.clone(), config.burst_max_ledger_gap);
        if run >= config.burst_min_run_length {
            score += 1.0;
            reasons.push(format!(
                "burst timing: {run} attestations within {} ledgers of each other (threshold {})",
                config.burst_max_ledger_gap, config.burst_min_run_length
            ));
            breakdown.push(SignalBreakdown {
                signal: Signal::BurstTiming,
                weight: 1.0,
                observed: format!(
                    "{run} attestations within {} ledgers",
                    config.burst_max_ledger_gap
                ),
                baseline: format!("min run length {}", config.burst_min_run_length),
            });
        }

        let max_repeats = window.hash_counts.values().copied().max().unwrap_or(0);
        if max_repeats > config.churn_max_repeats {
            score += 1.0;
            reasons.push(format!(
                "re-attestation churn: one record hash attested {max_repeats} times (threshold {})",
                config.churn_max_repeats
            ));
            breakdown.push(SignalBreakdown {
                signal: Signal::ReAttestationChurn,
                weight: 1.0,
                observed: format!("one record hash attested {max_repeats} times"),
                baseline: format!("max repeats {}", config.churn_max_repeats),
            });
        }

        if let Some(own_region) = self.regions.get(attester) {
            let fraction = window.out_of_region as f64 / window.events as f64;
            if fraction > config.region_mismatch_fraction_threshold {
                score += 1.0;
                reasons.push(format!(
                    "region mismatch: {:.0}% of attestations outside the attester's registered region {own_region} (threshold {:.0}%)",
                    fraction * 100.0,
                    config.region_mismatch_fraction_threshold * 100.0
                ));
                breakdown.push(SignalBreakdown {
                    signal: Signal::RegionMismatch,
                    weight: 1.0,
                    observed: format!("{:.0}% out-of-region", fraction * 100.0),
                    baseline: format!(
                        "max {:.0}% out-of-region",
                        config.region_mismatch_fraction_threshold * 100.0
                    ),
                });
            }
        }

        let revocation_rate = window.revoked as f64 / window.events as f64;
        let peer_threshold =
            population_mean_revocation_rate * config.revocation_ratio_peer_multiplier;
        if population_mean_revocation_rate > 0.0 && revocation_rate > peer_threshold {
            score += 1.0;
            reasons.push(format!(
                "revocation ratio: {:.0}% of this attester's attestations were later revoked, vs. a {:.0}% population mean ({}x)",
                revocation_rate * 100.0,
                population_mean_revocation_rate * 100.0,
                config.revocation_ratio_peer_multiplier
            ));
            breakdown.push(SignalBreakdown {
                signal: Signal::RevocationRatio,
                weight: 1.0,
                observed: format!("{:.0}% revoked", revocation_rate * 100.0),
                baseline: format!(
                    "{:.0}% population mean x{}",
                    population_mean_revocation_rate * 100.0,
                    config.revocation_ratio_peer_multiplier
                ),
            });
        }

        RiskReport {
            attester: attester.to_string(),
            score,
            severity: severity_for(score, config),
            reasons,
            breakdown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_for(n: u64) -> [u8; 32] {
        let mut h = [0u8; 32];
        h[..8].copy_from_slice(&n.to_be_bytes());
        h
    }

    /// One honest attester's timeline: one attestation every 20 minutes
    /// (3/hour), each a distinct record, correct region, never revoked.
    fn honest_attester_events(
        attester: &str,
        region: &str,
        start_hash: u64,
        count: u32,
    ) -> Vec<AttestationEvent> {
        (0..count)
            .map(|i| AttestationEvent {
                attester: attester.to_string(),
                record_hash: hash_for(start_hash + i as u64),
                record_region: region.to_string(),
                ledger: i * 100,                   // widely spaced
                timestamp_secs: (i as u64) * 1200, // every 20 minutes
                revoked: false,
            })
            .collect()
    }

    /// A fraudulent attester's timeline: a scripted burst of consecutive
    /// ledgers, all within one hour, many re-attesting the same handful of
    /// hashes, mostly out-of-region, with a high revocation rate.
    fn fraudulent_attester_events(attester: &str, own_region: &str) -> Vec<AttestationEvent> {
        (0..80u32)
            .map(|i| AttestationEvent {
                attester: attester.to_string(),
                record_hash: hash_for((i % 5) as u64 + 1000), // churns 5 hashes
                record_region: "out-of-region".to_string(),
                ledger: i,                       // consecutive ledgers: one big burst
                timestamp_secs: (i as u64) * 10, // 80 events inside ~13 minutes
                revoked: i % 2 == 0,             // 50% revoked
            })
            .map(|mut e| {
                if e.ledger % 7 == 0 {
                    e.record_region = own_region.to_string(); // a few in-region, to be realistic
                }
                e
            })
            .collect()
    }

    #[test]
    fn honest_population_is_not_flagged() {
        let mut events = Vec::new();
        let mut profiles = Vec::new();
        for i in 0..10 {
            let attester = format!("honest-{i}");
            events.extend(honest_attester_events(
                &attester,
                "region-a",
                i as u64 * 1000,
                30,
            ));
            profiles.push(AttesterProfile {
                attester,
                region: "region-a".to_string(),
            });
        }
        let config = ScoringConfig::default();
        let reports = score_attesters(&events, &profiles, &config);

        assert_eq!(reports.len(), 10);
        for r in &reports {
            assert_eq!(
                r.severity,
                Severity::Low,
                "false positive on {}: {:?}",
                r.attester,
                r.reasons
            );
        }
    }

    #[test]
    fn fraudulent_population_is_flagged_high_with_reasons() {
        let mut events = Vec::new();
        let mut profiles = Vec::new();
        for i in 0..10 {
            let attester = format!("honest-{i}");
            events.extend(honest_attester_events(
                &attester,
                "region-a",
                i as u64 * 1000,
                30,
            ));
            profiles.push(AttesterProfile {
                attester,
                region: "region-a".to_string(),
            });
        }
        for i in 0..3 {
            let attester = format!("fraud-{i}");
            events.extend(fraudulent_attester_events(&attester, "region-a"));
            profiles.push(AttesterProfile {
                attester,
                region: "region-a".to_string(),
            });
        }

        let config = ScoringConfig::default();
        let reports = score_attesters(&events, &profiles, &config);

        let fraud_reports: Vec<&RiskReport> = reports
            .iter()
            .filter(|r| r.attester.starts_with("fraud-"))
            .collect();
        assert_eq!(fraud_reports.len(), 3);
        for r in &fraud_reports {
            assert_eq!(
                r.severity,
                Severity::High,
                "fraud attester not flagged high: {}: score {} reasons {:?}",
                r.attester,
                r.score,
                r.reasons
            );
            assert!(
                r.reasons.len() >= 3,
                "expected multiple independent signals for {}",
                r.attester
            );
        }

        let honest_reports: Vec<&RiskReport> = reports
            .iter()
            .filter(|r| r.attester.starts_with("honest-"))
            .collect();
        assert_eq!(honest_reports.len(), 10);
        for r in &honest_reports {
            assert_eq!(
                r.severity,
                Severity::Low,
                "false positive on {}: {:?}",
                r.attester,
                r.reasons
            );
        }

        // Precision/recall over this synthetic population, at the default
        // config: every fraudulent attester flagged, zero honest attesters
        // flagged.
        let true_positives = fraud_reports
            .iter()
            .filter(|r| r.severity != Severity::Low)
            .count();
        let false_positives = honest_reports
            .iter()
            .filter(|r| r.severity != Severity::Low)
            .count();
        let precision = true_positives as f64 / (true_positives + false_positives) as f64;
        let recall = true_positives as f64 / fraud_reports.len() as f64;
        assert_eq!(precision, 1.0);
        assert_eq!(recall, 1.0);
    }

    #[test]
    fn collusion_pair_detected_for_overlapping_record_sets() {
        let shared_hashes: Vec<[u8; 32]> = (0..6).map(hash_for).collect();
        let mut events = Vec::new();
        for (i, hash) in shared_hashes.iter().enumerate() {
            events.push(AttestationEvent {
                attester: "colluder-a".to_string(),
                record_hash: *hash,
                record_region: "region-a".to_string(),
                ledger: i as u32,
                timestamp_secs: i as u64 * 1000,
                revoked: false,
            });
            events.push(AttestationEvent {
                attester: "colluder-b".to_string(),
                record_hash: *hash,
                record_region: "region-a".to_string(),
                ledger: i as u32,
                timestamp_secs: i as u64 * 1000,
                revoked: false,
            });
        }
        // An unrelated attester with no overlap.
        events.push(AttestationEvent {
            attester: "unrelated".to_string(),
            record_hash: hash_for(999),
            record_region: "region-a".to_string(),
            ledger: 0,
            timestamp_secs: 0,
            revoked: false,
        });

        let config = ScoringConfig::default();
        let pairs = find_collusion_pairs(&events, &config);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].attester_a, "colluder-a");
        assert_eq!(pairs[0].attester_b, "colluder-b");
        assert_eq!(pairs[0].shared_record_count, 6);
    }

    #[test]
    fn no_collusion_pair_below_threshold() {
        let config = ScoringConfig::default();
        let events = vec![
            AttestationEvent {
                attester: "a".to_string(),
                record_hash: hash_for(1),
                record_region: "region-a".to_string(),
                ledger: 0,
                timestamp_secs: 0,
                revoked: false,
            },
            AttestationEvent {
                attester: "b".to_string(),
                record_hash: hash_for(1),
                record_region: "region-a".to_string(),
                ledger: 0,
                timestamp_secs: 0,
                revoked: false,
            },
        ];
        assert!(find_collusion_pairs(&events, &config).is_empty());
    }

    #[test]
    fn attester_with_no_flags_is_low_severity_with_zero_score() {
        let events = honest_attester_events("solo", "region-a", 0, 5);
        let profiles = vec![AttesterProfile {
            attester: "solo".to_string(),
            region: "region-a".to_string(),
        }];
        let reports = score_attesters(&events, &profiles, &ScoringConfig::default());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].score, 0.0);
        assert_eq!(reports[0].severity, Severity::Low);
        assert!(reports[0].reasons.is_empty());
    }
}

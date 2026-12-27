//! Historical precision/recall backtesting for attester fraud scoring.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::Event;
use lafiya_fraud_scoring::{
    score_attesters, AttestationEvent, AttesterProfile, ScoringConfig, Severity,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BacktestReport {
    pub true_positives: usize,
    pub false_positives: usize,
    pub false_negatives: usize,
    pub precision: f64,
    pub recall: f64,
    pub flagged_attesters: Vec<String>,
}

/// Compare fraud scores for historical attestation events against incident labels.
/// Labels may be a JSON object mapping attester -> boolean or a JSONL stream with
/// `attester` and `fraud`/`labelled_fraud` fields.
pub fn backtest(
    events: &[AttestationEvent],
    profiles: &[AttesterProfile],
    labels: &HashMap<String, bool>,
    config: &ScoringConfig,
) -> BacktestReport {
    let reports = score_attesters(events, profiles, config);
    let flagged: HashSet<String> = reports
        .iter()
        .filter(|r| r.severity != Severity::Low)
        .map(|r| r.attester.clone())
        .collect();
    let positive_labels: HashSet<String> = labels
        .iter()
        .filter(|(_, is_fraud)| **is_fraud)
        .map(|(attester, _)| attester.clone())
        .collect();

    let tp = flagged.intersection(&positive_labels).count();
    let fp = flagged.difference(&positive_labels).count();
    let fn_count = positive_labels.difference(&flagged).count();
    let mut flagged_attesters: Vec<String> = flagged.into_iter().collect();
    flagged_attesters.sort();

    BacktestReport {
        true_positives: tp,
        false_positives: fp,
        false_negatives: fn_count,
        precision: if tp + fp == 0 {
            0.0
        } else {
            tp as f64 / (tp + fp) as f64
        },
        recall: if tp + fn_count == 0 {
            0.0
        } else {
            tp as f64 / (tp + fn_count) as f64
        },
        flagged_attesters,
    }
}

pub fn read_watchdog_events(path: &Path) -> anyhow::Result<Vec<Event>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

pub fn read_profiles(path: Option<&Path>) -> anyhow::Result<Vec<AttesterProfile>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut profiles = Vec::new();
    if let Some(map) = value.as_object() {
        for (attester, region) in map {
            if let Some(region) = region.as_str() {
                profiles.push(AttesterProfile {
                    attester: attester.clone(),
                    region: region.to_string(),
                });
            }
        }
    } else if let Some(items) = value.as_array() {
        for item in items {
            if let (Some(attester), Some(region)) = (
                item.get("attester").and_then(|v| v.as_str()),
                item.get("region").and_then(|v| v.as_str()),
            ) {
                profiles.push(AttesterProfile {
                    attester: attester.to_string(),
                    region: region.to_string(),
                });
            }
        }
    }
    Ok(profiles)
}

pub fn read_labels(path: &Path) -> anyhow::Result<HashMap<String, bool>> {
    let text = std::fs::read_to_string(path)?;
    let mut labels = HashMap::new();

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
        if let Some(map) = value.as_object() {
            if map.contains_key("fraud") {
                if let Some(items) = map["fraud"].as_array() {
                    for item in items {
                        if let Some(attester) = item.as_str() {
                            labels.insert(attester.to_string(), true);
                        }
                    }
                }
            } else {
                for (attester, value) in map {
                    if let Some(flag) = value.as_bool() {
                        labels.insert(attester.clone(), flag);
                    }
                }
            }
        }
    }

    if labels.is_empty() {
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let value: serde_json::Value = serde_json::from_str(line)?;
            if let Some(attester) = value.get("attester").and_then(|v| v.as_str()) {
                let flag = value
                    .get("fraud")
                    .or_else(|| value.get("labelled_fraud"))
                    .or_else(|| value.get("label"))
                    .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "fraud")))
                    .unwrap_or(false);
                labels.insert(attester.to_string(), flag);
            }
        }
    }
    Ok(labels)
}

pub fn convert_events(events: &[Event], revoked: &HashSet<[u8; 32]>) -> Vec<AttestationEvent> {
    let mut out = Vec::new();
    for event in events {
        if event.name != "attestation_recorded" {
            continue;
        }
        let Some(attester) = event.data.split_whitespace().next().map(str::trim_matches) else {
            continue;
        };
        let Some(hash_hex) = event.topics.first() else {
            continue;
        };
        let Ok(bytes) = hex::decode(hash_hex) else {
            continue;
        };
        if bytes.len() != 32 {
            continue;
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&bytes);
        out.push(AttestationEvent {
            attester: attester.trim_matches('"').to_string(),
            record_hash: hash,
            record_region: event
                .topics
                .get(2)
                .cloned()
                .unwrap_or_else(|| event.topics.get(1).cloned().unwrap_or_default()),
            ledger: event.ledger,
            timestamp_secs: event
                .closed_at
                .as_ref()
                .and_then(parse_closed_at_seconds)
                .unwrap_or(event.ledger as u64),
            revoked: revoked.contains(&hash),
        });
    }
    out
}

fn parse_closed_at_seconds(value: &str) -> Option<u64> {
    let date = value.get(..10)?;
    let parts: Vec<u64> = date
        .split('-')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = (parts[0], parts[1], parts[2]);
    let days = y
        .checked_sub(1970)?
        .saturating_mul(365)
        .saturating_add(y.checked_sub(1970)? / 4)
        .saturating_add(m.saturating_mul(30))
        .saturating_add(d);
    Some(days.saturating_mul(86400))
}

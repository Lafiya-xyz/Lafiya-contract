//! Comparison of configured network values with an independently collected chain snapshot.

use std::collections::BTreeMap;

use crate::NetworkConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffKind {
    NetworkPassphrase,
    ContractId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub kind: DiffKind,
    pub key: String,
    pub configured: String,
    pub observed: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDiff {
    pub entries: Vec<DiffEntry>,
}

impl ConfigDiff {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainSnapshot {
    pub network_passphrase: String,
    pub contracts: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub diff: ConfigDiff,
}

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error("could not query the chain: {0}")]
    Query(String),
}

/// Compare a local profile with a chain snapshot obtained independently.
///
/// The function does not perform network access: callers control the RPC
/// transport and pass the resulting snapshot explicitly.
pub fn verify_against_chain(
    config: &NetworkConfig,
    chain: &ChainSnapshot,
) -> Result<VerifyReport, VerifyError> {
    let mut entries = Vec::new();
    if config.network_passphrase != chain.network_passphrase {
        entries.push(DiffEntry {
            kind: DiffKind::NetworkPassphrase,
            key: "network_passphrase".to_string(),
            configured: config.network_passphrase.clone(),
            observed: chain.network_passphrase.clone(),
        });
    }
    for (key, configured) in [
        ("attester_registry", &config.contracts.attester_registry),
        (
            "attestation_registry",
            &config.contracts.attestation_registry,
        ),
        ("incentive_pool", &config.contracts.incentive_pool),
    ] {
        if let Some(observed) = chain.contracts.get(key) {
            if configured != observed {
                entries.push(DiffEntry {
                    kind: DiffKind::ContractId,
                    key: key.to_string(),
                    configured: configured.clone(),
                    observed: observed.clone(),
                });
            }
        }
    }
    Ok(VerifyReport {
        diff: ConfigDiff { entries },
    })
}

//! Shared loader for `config/networks.toml`
//! Used by deploy script (via Rust wrapper) and admin CLI.
//! No secrets are ever stored in the config file — only public RPC URLs,
//! passphrases, and contract IDs.
#![allow(clippy::result_large_err)]

pub mod record;

pub mod layered;
pub mod secrets;
pub mod validation;
pub mod verify;

use schemars::JsonSchema;
use serde::Deserialize;
use std::{collections::BTreeMap, fmt, fs, path::Path, path::PathBuf};
use thiserror::Error;

pub use layered::{
    check_unknown_keys, env_var_name, local_override_path, resolve_network, suggest,
    ResolvedNetwork, Source, OVERRIDE_KEYS,
};
pub use secrets::{
    resolve_secret_ref, resolve_secret_refs, EnvSecretProvider, SecretError, SecretProvider,
    SecretRef, SecretRegistry, SecretValue,
};
pub use validation::{
    validate_account_address, validate_address, validate_contract_id, validate_network_name,
    validate_passphrase, validate_record_hash, validate_rpc_url, validate_source_account,
    AddressKind, ValidationError,
};
pub use verify::{
    verify_against_chain, ChainSnapshot, ConfigDiff, DiffEntry, DiffKind, VerifyError, VerifyReport,
};

#[derive(Debug, Error)]
#[allow(clippy::result_large_err)]
pub enum ConfigError {
    #[error("config/networks.toml not found at {0:?}")]
    NotFound(PathBuf),
    #[error("failed to read config {path}: {source}")]
    ReadError {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse TOML {path}: {source}")]
    ParseError {
        path: PathBuf,
        // Boxed to keep `ConfigError` small: it is returned from the validation
        // helpers on every command path.
        source: Box<toml::de::Error>,
    },
    #[error("network '{0}' not found. Available: {1}")]
    NetworkNotFound(String, String),
    #[error("invalid network name: {0}")]
    InvalidNetworkName(#[source] ValidationError),
    #[error("network '{network}' has an invalid {field}: {source}")]
    InvalidNetworkConfig {
        network: String,
        field: &'static str,
        #[source]
        source: ValidationError,
    },
    #[error("{0}")]
    NotDeployed(String),
    #[error("unknown key `{key}` in {location}{hint}")]
    UnknownKey {
        location: String,
        key: String,
        /// ` (did you mean `...`?)` when a close valid key exists, else empty.
        hint: String,
    },
    #[error("{location}: `{key}` must be a string")]
    OverrideNotString { location: String, key: String },
    #[error("malformed secret reference `{reference}`")]
    MalformedSecretReference { reference: String },
    #[error("secret provider `{scheme}` is not registered for `{reference}`")]
    UnknownSecretProvider { scheme: String, reference: String },
    #[error("secret not found: `{reference}`")]
    SecretNotFound { reference: String },
    #[error("profile name must not be empty ({path})")]
    EmptyProfile { path: String },
    #[error("failed to write config {path}: {source}")]
    WriteError {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Secret(#[from] SecretError),
    #[error(transparent)]
    Verify(#[from] VerifyError),
}

/// Deployed contract ids of a network. An empty string means "not deployed".
#[derive(Debug, Clone, Deserialize, Default, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContractIds {
    /// `C...` contract id of the attester registry, or "" when not deployed.
    pub attester_registry: String,
    /// `C...` contract id of the attestation registry, or "" when not deployed.
    pub attestation_registry: String,
    #[serde(default)]
    pub incentive_pool: String,
}

/// One network profile in `config/networks.toml`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// Soroban JSON-RPC endpoint (http:// or https://). Used when `rpc_urls` is empty.
    pub rpc_url: String,
    /// Ordered RPC endpoints for failover (primary first). Falls back to
    /// `rpc_url` when empty (ADR-0011).
    #[serde(default)]
    pub rpc_urls: Vec<String>,
    /// Stellar network passphrase.
    pub network_passphrase: String,
    /// Deployed contract ids for this network.
    pub contracts: ContractIds,
}

/// Which contract a command needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractKind {
    AttesterRegistry,
    AttestationRegistry,
}

impl ContractKind {
    /// Key name as it appears under `[<network>.contracts]`.
    pub fn key(self) -> &'static str {
        match self {
            ContractKind::AttesterRegistry => "attester_registry",
            ContractKind::AttestationRegistry => "attestation_registry",
        }
    }
}

impl fmt::Display for ContractKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// How complete the deployment of a network profile is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeploymentState {
    /// No contract ids recorded yet.
    NotDeployed,
    /// Some, but not all, contract ids are recorded.
    Partial { missing: Vec<ContractKind> },
    /// Every contract id is recorded.
    Deployed,
}

impl NetworkConfig {
    pub fn is_deployed(&self) -> bool {
        !self.contracts.attester_registry.is_empty()
            && !self.contracts.attestation_registry.is_empty()
    }

    /// RPC endpoints in failover order: `rpc_urls`, or `[rpc_url]` when it is empty.
    pub fn rpc_endpoints(&self) -> Vec<&str> {
        if self.rpc_urls.is_empty() {
            vec![self.rpc_url.as_str()]
        } else {
            self.rpc_urls.iter().map(String::as_str).collect()
        }
    }

    /// Contract id for `kind`, or an empty string when it has not been deployed.
    pub fn contract_id(&self, kind: ContractKind) -> &str {
        match kind {
            ContractKind::AttesterRegistry => &self.contracts.attester_registry,
            ContractKind::AttestationRegistry => &self.contracts.attestation_registry,
        }
    }

    /// Classify the deployment profile so partial states can be reported clearly.
    pub fn deployment_state(&self) -> DeploymentState {
        let missing: Vec<ContractKind> = [
            ContractKind::AttesterRegistry,
            ContractKind::AttestationRegistry,
        ]
        .into_iter()
        .filter(|kind| self.contract_id(*kind).is_empty())
        .collect();

        match missing.len() {
            0 => DeploymentState::Deployed,
            2 => DeploymentState::NotDeployed,
            _ => DeploymentState::Partial { missing },
        }
    }

    /// Validate the public config values of this network profile.
    ///
    /// Empty contract ids are accepted (the network is simply not deployed yet);
    /// non-empty ones must be well-formed `C...` strkeys.
    pub fn validate(&self, network: &str) -> Result<(), ConfigError> {
        let invalid =
            |field: &'static str, source: ValidationError| ConfigError::InvalidNetworkConfig {
                network: network.to_string(),
                field,
                source,
            };

        validate_rpc_url("rpc_url", &self.rpc_url).map_err(|e| invalid("rpc_url", e))?;
        for url in &self.rpc_urls {
            validate_rpc_url("rpc_urls", url).map_err(|e| invalid("rpc_urls", e))?;
        }
        if self.network_passphrase.trim().is_empty() {
            return Err(invalid(
                "network_passphrase",
                ValidationError::Empty {
                    field: "network_passphrase",
                },
            ));
        }

        for kind in [
            ContractKind::AttesterRegistry,
            ContractKind::AttestationRegistry,
        ] {
            let id = self.contract_id(kind);
            if !id.is_empty() {
                validate_contract_id(kind.key(), id).map_err(|e| invalid(kind.key(), e))?;
            }
        }

        Ok(())
    }

    /// Resolve every `secret://` reference in this profile through `registry`.
    ///
    /// Resolved values are returned separately and are never written back into
    /// the config struct, so they cannot be serialized by accident. Unknown
    /// provider schemes fail closed.
    pub fn resolve_secrets(
        &self,
        registry: &SecretRegistry,
    ) -> Result<BTreeMap<String, SecretValue>, ConfigError> {
        let mut refs = BTreeMap::new();
        for (field, value) in [
            ("rpc_url", self.rpc_url.as_str()),
            ("network_passphrase", self.network_passphrase.as_str()),
            (
                "contracts.attester_registry",
                self.contracts.attester_registry.as_str(),
            ),
            (
                "contracts.attestation_registry",
                self.contracts.attestation_registry.as_str(),
            ),
            (
                "contracts.incentive_pool",
                self.contracts.incentive_pool.as_str(),
            ),
        ] {
            if let Some(r) = SecretRef::parse(value)? {
                refs.insert(field.to_string(), r);
            }
        }
        for (i, url) in self.rpc_urls.iter().enumerate() {
            if let Some(r) = SecretRef::parse(url)? {
                refs.insert(format!("rpc_urls[{i}]"), r);
            }
        }
        Ok(registry.resolve_all(&refs)?)
    }

    /// Resolve a contract id for a command that needs it, reporting partial
    /// deployments in a way an operator can act on.
    pub fn require_contract_id(
        &self,
        network: &str,
        kind: ContractKind,
    ) -> Result<&str, ConfigError> {
        let id = self.contract_id(kind);
        if id.is_empty() {
            let detail = match self.deployment_state() {
                DeploymentState::Partial { .. } => format!(
                    "network '{network}' is partially deployed: {} is set but {} is missing",
                    match kind {
                        ContractKind::AttesterRegistry => ContractKind::AttestationRegistry,
                        ContractKind::AttestationRegistry => ContractKind::AttesterRegistry,
                    },
                    kind
                ),
                _ => format!("{kind} is not deployed for network '{network}'"),
            };
            return Err(ConfigError::NotDeployed(format!(
                "{detail}. Deploy first: ./scripts/deploy.sh --network {network}, then record the contract id under [{network}.contracts] in config/networks.toml"
            )));
        }
        validate_contract_id(kind.key(), id).map_err(|source| {
            ConfigError::InvalidNetworkConfig {
                network: network.to_string(),
                field: kind.key(),
                source,
            }
        })?;
        Ok(id)
    }
}

pub type Networks = BTreeMap<String, NetworkConfig>;

/// JSON Schema for `config/networks.toml`, committed as
/// `config/networks.schema.json` so editors (Taplo / Even Better TOML) can
/// validate the file as it is typed.
pub fn json_schema() -> String {
    let mut schema = schemars::schema_for!(Networks);
    schema.insert("title".into(), "Lafiya networks.toml".into());
    let mut out = serde_json::to_string_pretty(&schema).expect("schema serializes");
    out.push('\n');
    out
}

/// Default path resolution: try current dir config/networks.toml, then parent vyhled up to 3 levels,
/// and finally relative to this crate if used in repo.
pub fn default_config_path() -> PathBuf {
    // Try to find from current working directory
    let candidates = [
        PathBuf::from("config/networks.toml"),
        PathBuf::from("../config/networks.toml"),
        PathBuf::from("../../config/networks.toml"),
        PathBuf::from("../../../config/networks.toml"),
    ];

    for p in candidates {
        if p.exists() {
            return p;
        }
    }

    // Fallback: relative to this crate's manifest dir (if running via cargo from workspace)
    // crates/lafiya-config -> ../../config/networks.toml
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fallback = manifest_dir.join("../../config/networks.toml");
    if fallback.exists() {
        return fallback;
    }

    // Final fallback: just config/networks.toml
    PathBuf::from("config/networks.toml")
}

pub fn load_networks<P: AsRef<Path>>(path: Option<P>) -> Result<Networks, ConfigError> {
    let config_path = match path {
        Some(p) => p.as_ref().to_path_buf(),
        None => default_config_path(),
    };

    if !config_path.exists() {
        return Err(ConfigError::NotFound(config_path));
    }

    let content = fs::read_to_string(&config_path).map_err(|e| ConfigError::ReadError {
        path: config_path.clone(),
        source: e,
    })?;

    let parse_error = |e| ConfigError::ParseError {
        path: config_path.clone(),
        source: Box::new(e),
    };
    // Check keys first so a typo is reported with a suggestion instead of
    // serde's generic "unknown field" error.
    let mut table: toml::Table = toml::from_str(&content).map_err(parse_error)?;
    table.remove("profiles");
    check_unknown_keys(&config_path.display().to_string(), &table)?;
    let networks: Networks = toml::Value::Table(table).try_into().map_err(parse_error)?;

    Ok(networks)
}

pub fn get_network(networks: &Networks, name: &str) -> Result<NetworkConfig, ConfigError> {
    validate_network_name(name).map_err(ConfigError::InvalidNetworkName)?;
    networks.get(name).cloned().ok_or_else(|| {
        let available = networks.keys().cloned().collect::<Vec<_>>().join(", ");
        ConfigError::NetworkNotFound(name.to_string(), available)
    })
}

pub fn load_network_config<P: AsRef<Path>>(
    network: &str,
    path: Option<P>,
) -> Result<(PathBuf, NetworkConfig), ConfigError> {
    let config_path = path
        .map(|p| p.as_ref().to_path_buf())
        .unwrap_or_else(default_config_path);

    let networks = load_networks(Some(&config_path))?;
    let cfg = get_network(&networks, network)?;
    Ok((config_path, cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn sample_toml() -> &'static str {
        r#"
[local]
rpc_url = "http://localhost:8000/soroban/rpc"
network_passphrase = "Standalone Network ; February 2017"

[local.contracts]
attester_registry = ""
attestation_registry = ""
incentive_pool = ""

[testnet]
rpc_url = "https://soroban-testnet.stellar.org"
network_passphrase = "Test SDF Network ; September 2015"

[testnet.contracts]
attester_registry = "CA6P..."
attestation_registry = "CB2X..."
incentive_pool = ""

[futurenet]
rpc_url = "https://rpc-futurenet.stellar.org"
network_passphrase = "Test SDF Future Network ; October 2022"

[futurenet.contracts]
attester_registry = ""
attestation_registry = ""
incentive_pool = ""

[mainnet]
rpc_url = "https://mainnet.sorobanrpc.com"
network_passphrase = "Public Global Stellar Network ; September 2015"

[mainnet.contracts]
attester_registry = ""
attestation_registry = ""
incentive_pool = ""
"#
    }

    #[test]
    fn parses_sample() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(sample_toml().as_bytes()).unwrap();
        let networks = load_networks(Some(file.path())).unwrap();
        assert_eq!(networks.len(), 4);
        let testnet = get_network(&networks, "testnet").unwrap();
        assert_eq!(testnet.rpc_url, "https://soroban-testnet.stellar.org");
        assert_eq!(
            testnet.network_passphrase,
            "Test SDF Network ; September 2015"
        );
        assert_eq!(testnet.contracts.attester_registry, "CA6P...");
        assert!(testnet.is_deployed());

        let local = get_network(&networks, "local").unwrap();
        assert!(!local.is_deployed());
        assert!(local.contracts.attester_registry.is_empty());
    }

    #[test]
    fn missing_network_error() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(sample_toml().as_bytes()).unwrap();
        let networks = load_networks(Some(file.path())).unwrap();
        let err = get_network(&networks, "nonexistent").unwrap_err();
        match err {
            ConfigError::NetworkNotFound(name, avail) => {
                assert_eq!(name, "nonexistent");
                assert!(avail.contains("testnet"));
            }
            _ => panic!("wrong error"),
        }
    }

    const ATTESTER_ID: &str = "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA";
    const ATTESTATION_ID: &str = "CCWPKEVBYEEDBMX2T4AKBOTTPXCGWNTZQXBOQWOHLVJ7JOWAMX3G6EAX";

    fn network(attester: &str, attestation: &str) -> NetworkConfig {
        NetworkConfig {
            rpc_url: "https://soroban-testnet.stellar.org".to_string(),
            rpc_urls: Vec::new(),
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            contracts: ContractIds {
                attester_registry: attester.to_string(),
                attestation_registry: attestation.to_string(),
                incentive_pool: String::new(),
            },
        }
    }

    #[test]
    fn rejects_malformed_network_name() {
        let networks = Networks::new();
        assert!(matches!(
            get_network(&networks, ""),
            Err(ConfigError::InvalidNetworkName(_))
        ));
        assert!(matches!(
            get_network(&networks, "../secrets"),
            Err(ConfigError::InvalidNetworkName(_))
        ));
    }

    #[test]
    fn deployment_state_covers_empty_partial_and_complete() {
        assert_eq!(
            network("", "").deployment_state(),
            DeploymentState::NotDeployed
        );
        assert_eq!(
            network(ATTESTER_ID, "").deployment_state(),
            DeploymentState::Partial {
                missing: vec![ContractKind::AttestationRegistry]
            }
        );
        assert_eq!(
            network("", ATTESTATION_ID).deployment_state(),
            DeploymentState::Partial {
                missing: vec![ContractKind::AttesterRegistry]
            }
        );
        assert_eq!(
            network(ATTESTER_ID, ATTESTATION_ID).deployment_state(),
            DeploymentState::Deployed
        );
    }

    #[test]
    fn require_contract_id_reports_partial_deployment() {
        let cfg = network(ATTESTER_ID, "");
        assert_eq!(
            cfg.require_contract_id("testnet", ContractKind::AttesterRegistry)
                .unwrap(),
            ATTESTER_ID
        );

        let err = cfg
            .require_contract_id("testnet", ContractKind::AttestationRegistry)
            .unwrap_err()
            .to_string();
        assert!(err.contains("partially deployed"), "{err}");
        assert!(err.contains("attestation_registry"), "{err}");
        assert!(err.contains("--network testnet"), "{err}");
    }

    #[test]
    fn require_contract_id_reports_undeployed_network() {
        let err = network("", "")
            .require_contract_id("local", ContractKind::AttesterRegistry)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not deployed"), "{err}");
        assert!(!err.contains("partially"), "{err}");
    }

    #[test]
    fn require_contract_id_rejects_malformed_id() {
        let err = network("CA6P...", ATTESTATION_ID)
            .require_contract_id("testnet", ContractKind::AttesterRegistry)
            .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidNetworkConfig {
                field: "attester_registry",
                ..
            }
        ));
    }

    #[test]
    fn validate_accepts_undeployed_profile_and_rejects_bad_values() {
        assert!(network("", "").validate("local").is_ok());
        assert!(network(ATTESTER_ID, ATTESTATION_ID)
            .validate("testnet")
            .is_ok());

        let mut bad = network(ATTESTER_ID, ATTESTATION_ID);
        bad.rpc_url = "soroban-testnet.stellar.org".to_string();
        assert!(matches!(
            bad.validate("testnet"),
            Err(ConfigError::InvalidNetworkConfig {
                field: "rpc_url",
                ..
            })
        ));

        let mut bad = network(ATTESTER_ID, ATTESTATION_ID);
        bad.network_passphrase = "   ".to_string();
        assert!(matches!(
            bad.validate("testnet"),
            Err(ConfigError::InvalidNetworkConfig {
                field: "network_passphrase",
                ..
            })
        ));

        assert!(matches!(
            network(ATTESTER_ID, "CBAD").validate("testnet"),
            Err(ConfigError::InvalidNetworkConfig {
                field: "attestation_registry",
                ..
            })
        ));
    }

    #[test]
    fn shipped_config_is_valid() {
        // The committed config/networks.toml must always parse and validate.
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config/networks.toml");
        let networks = load_networks(Some(&path)).unwrap();
        assert!(!networks.is_empty());
        for (name, cfg) in &networks {
            validate_network_name(name).unwrap_or_else(|e| panic!("network '{name}': {e}"));
            cfg.validate(name)
                .unwrap_or_else(|e| panic!("network '{name}': {e}"));
        }
    }

    #[test]
    fn missing_config_error_includes_path() {
        let missing = PathBuf::from("/tmp/lafiya-missing-config/networks.toml");
        let err = load_networks(Some(&missing)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("config/networks.toml not found at"));
        assert!(msg.contains(&missing.to_string_lossy().to_string()));
    }

    fn load_str(content: &str) -> Result<Networks, ConfigError> {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        load_networks(Some(file.path()))
    }

    #[test]
    fn unknown_contract_key_fails_with_suggestion() {
        let err = load_str(&sample_toml().replace(
            "attester_registry = \"CA6P...\"",
            "atester_registry = \"CA6P...\"",
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("unknown key `testnet.contracts.atester_registry`"),
            "{err}"
        );
        assert!(err.contains("did you mean `attester_registry`?"), "{err}");
    }

    #[test]
    fn unknown_section_fails_with_suggestion() {
        let err = load_str(&sample_toml().replace("[testnet.contracts]", "[testnet.contract]"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown key `testnet.contract`"), "{err}");
        assert!(err.contains("did you mean `contracts`?"), "{err}");
    }

    #[test]
    fn unknown_key_without_close_match_has_no_suggestion() {
        let err = load_str(&sample_toml().replace(
            "[local.contracts]",
            "private_key = \"S...\"\n\n[local.contracts]",
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown key `local.private_key`"), "{err}");
        assert!(!err.contains("did you mean"), "{err}");
    }

    #[test]
    fn missing_contracts_section_is_rejected() {
        let err =
            load_str("[local]\nrpc_url = \"http://localhost:8000\"\nnetwork_passphrase = \"x\"\n")
                .unwrap_err()
                .to_string();
        assert!(err.contains("contracts"), "{err}");
    }

    #[test]
    fn rpc_urls_take_precedence_over_rpc_url() {
        let mut cfg = network("", "");
        assert_eq!(
            cfg.rpc_endpoints(),
            vec!["https://soroban-testnet.stellar.org"]
        );
        cfg.rpc_urls = vec!["https://a.example".into(), "https://b.example".into()];
        assert_eq!(
            cfg.rpc_endpoints(),
            vec!["https://a.example", "https://b.example"]
        );
        assert!(cfg.validate("testnet").is_ok());
        cfg.rpc_urls.push("ftp://bad".into());
        assert!(cfg.validate("testnet").is_err());
    }

    #[test]
    fn committed_json_schema_is_up_to_date() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config/networks.schema.json");
        let expected = json_schema();
        if std::env::var_os("LAFIYA_UPDATE_SCHEMA").is_some() {
            fs::write(&path, &expected).unwrap();
        }
        let committed = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            committed == expected,
            "config/networks.schema.json is stale; regenerate with `make config-schema`"
        );
    }

    #[test]
    fn secret_refs_resolve_out_of_band_and_never_serialize() {
        let mut cfg = network("", "");
        cfg.rpc_url = "secret://env/SOROBAN_RPC_URL".to_string();
        cfg.contracts.attester_registry = "secret://env/ATTESTER_ID".to_string();

        // The raw config still carries only the reference, never the value.
        let debug = format!("{:?}", cfg);
        assert!(debug.contains("secret://env/SOROBAN_RPC_URL"), "{debug}");

        #[derive(Debug)]
        struct TestProvider;
        impl SecretProvider for TestProvider {
            fn scheme(&self) -> &str {
                "env"
            }

            fn resolve(&self, path: &str) -> Result<SecretValue, SecretError> {
                let value = match path {
                    "SOROBAN_RPC_URL" => "https://rpc.example",
                    "ATTESTER_ID" => "C123",
                    _ => return Err(SecretError::NotFound(path.to_string())),
                };
                Ok(SecretValue::new(value.to_string()))
            }
        }
        let mut registry = SecretRegistry::new();
        registry.register(TestProvider);
        let resolved = cfg.resolve_secrets(&registry).unwrap();
        assert_eq!(resolved.len(), 2);
        assert!(resolved.contains_key("rpc_url"));
        assert!(resolved.contains_key("contracts.attester_registry"));
    }

    #[test]
    fn unknown_secret_scheme_fails_closed() {
        let mut cfg = network("", "");
        cfg.rpc_url = "secret://vault/foo".to_string();
        let mut registry = SecretRegistry::new();
        registry.register(EnvSecretProvider::new());
        let err = cfg.resolve_secrets(&registry).unwrap_err();
        assert!(matches!(err, ConfigError::Secret(_)), "{err}");
    }

    #[test]
    fn secrets_not_in_config_struct() {
        // Ensure our struct does not have fields that could hold secrets
        // This is a compile-time guarantee: we only have rpc_url, passphrase, contracts.
        // No private_key, secret, mnemonic fields.
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(sample_toml().as_bytes()).unwrap();
        let networks = load_networks(Some(file.path())).unwrap();
        for (_, cfg) in networks {
            let debug = format!("{:?}", cfg);
            assert!(!debug.to_lowercase().contains("secret"));
            assert!(!debug.to_lowercase().contains("private_key"));
            assert!(!debug.to_lowercase().contains("mnemonic"));
        }
    }
}

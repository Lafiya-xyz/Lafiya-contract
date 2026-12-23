//! Secret-reference parsing and resolution for configuration values.

use std::collections::BTreeMap;
use std::fmt;
use zeroize::Zeroizing;

use crate::ConfigError;

/// A parsed `secret://<scheme>/<path>` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub scheme: String,
    pub path: String,
}

impl SecretRef {
    pub fn parse(value: &str) -> Result<Option<Self>, SecretError> {
        let Some(reference) = value.strip_prefix("secret://") else {
            return Ok(None);
        };
        let Some((scheme, path)) = reference.split_once('/') else {
            return Err(SecretError::MalformedReference(value.to_string()));
        };
        if scheme.is_empty()
            || path.is_empty()
            || scheme.contains(['/', ':'])
            || path.chars().any(char::is_control)
        {
            return Err(SecretError::MalformedReference(value.to_string()));
        }
        Ok(Some(Self {
            scheme: scheme.to_string(),
            path: path.to_string(),
        }))
    }

    pub fn as_string(&self) -> String {
        format!("secret://{}/{}", self.scheme, self.path)
    }
}

/// Secret material is redacted from debug output and zeroized on drop.
pub struct SecretValue(Zeroizing<String>);

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue([REDACTED])")
    }
}

impl SecretValue {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Resolution failure that does not contain secret material.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("malformed secret reference `{0}`")]
    MalformedReference(String),
    #[error("unknown secret provider `{0}`")]
    UnknownProvider(String),
    #[error("secret not found: `{0}`")]
    NotFound(String),
    #[error("could not read secret file: {0}")]
    Io(#[from] std::io::Error),
}

/// A backend that resolves one scheme of secret reference.
pub trait SecretProvider: std::fmt::Debug + Send + Sync {
    fn scheme(&self) -> &str;
    fn resolve(&self, path: &str) -> Result<SecretValue, SecretError>;
}

/// Registry of secret providers.
#[derive(Default)]
pub struct SecretRegistry {
    providers: BTreeMap<String, Box<dyn SecretProvider>>,
}

impl SecretRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, provider: impl SecretProvider + 'static) {
        self.providers
            .insert(provider.scheme().to_string(), Box::new(provider));
    }

    pub fn resolve(&self, reference: &SecretRef) -> Result<SecretValue, SecretError> {
        self.providers
            .get(&reference.scheme)
            .ok_or_else(|| SecretError::UnknownProvider(reference.scheme.clone()))?
            .resolve(&reference.path)
    }

    pub fn resolve_all(
        &self,
        references: &BTreeMap<String, SecretRef>,
    ) -> Result<BTreeMap<String, SecretValue>, SecretError> {
        references
            .iter()
            .map(|(key, reference)| Ok((key.clone(), self.resolve(reference)?)))
            .collect()
    }
}

/// Reads secret values from environment variables.
#[derive(Debug, Clone, Copy, Default)]
pub struct EnvSecretProvider;

impl EnvSecretProvider {
    pub fn new() -> Self {
        Self
    }
}

impl SecretProvider for EnvSecretProvider {
    fn scheme(&self) -> &str {
        "env"
    }

    fn resolve(&self, path: &str) -> Result<SecretValue, SecretError> {
        std::env::var(path)
            .map(SecretValue::new)
            .map_err(|_| SecretError::NotFound(path.to_string()))
    }
}

/// Reads a secret from a file, trimming only its trailing line ending.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileSecretProvider;

impl SecretProvider for FileSecretProvider {
    fn scheme(&self) -> &str {
        "file"
    }

    fn resolve(&self, path: &str) -> Result<SecretValue, SecretError> {
        let value = std::fs::read_to_string(path)?;
        Ok(SecretValue::new(
            value.trim_end_matches(['\r', '\n']).to_string(),
        ))
    }
}

pub fn resolve_secret_ref(
    value: &str,
    registry: &SecretRegistry,
) -> Result<Option<SecretValue>, ConfigError> {
    let Some(reference) = SecretRef::parse(value)? else {
        return Ok(None);
    };
    Ok(Some(registry.resolve(&reference)?))
}

pub fn resolve_secret_refs(
    values: &BTreeMap<String, String>,
    registry: &SecretRegistry,
) -> Result<BTreeMap<String, SecretValue>, ConfigError> {
    let mut references = BTreeMap::new();
    for (key, value) in values {
        if let Some(reference) = SecretRef::parse(value)? {
            references.insert(key.clone(), reference);
        }
    }
    Ok(registry.resolve_all(&references)?)
}

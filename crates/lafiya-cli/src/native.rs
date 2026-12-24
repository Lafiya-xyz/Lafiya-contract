//! Ed25519 signing of already domain-separated Stellar transaction or
//! Soroban authorization digests. No network or subprocess is required.
use ed25519_dalek::{Signer, SigningKey};
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

pub fn load(identity: &str) -> Result<SigningKey, &'static str> {
    if identity.is_empty()
        || !identity
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("invalid identity name");
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".config")))
        .filter(|p| p.is_absolute())
        .ok_or("missing config directory")?;
    let path = config
        .join("stellar/identity")
        .join(format!("{identity}.toml"));
    read_key(&path)
}

fn read_key(path: &Path) -> Result<SigningKey, &'static str> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|_| "cannot open identity")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file
            .metadata()
            .map_err(|_| "cannot inspect identity")?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err("identity must be private (chmod 600)");
        }
    }
    let mut text = Zeroizing::new(String::new());
    file.take(65536)
        .read_to_string(&mut text)
        .map_err(|_| "cannot read identity")?;
    #[derive(serde::Deserialize)]
    struct Identity {
        secret_key: String,
    }
    let identity: Identity =
        toml::from_str(&text).map_err(|_| "expected a Stellar secret_key identity")?;
    decode(Zeroizing::new(identity.secret_key))
}

fn decode(encoded: Zeroizing<String>) -> Result<SigningKey, &'static str> {
    let mut seed = stellar_strkey::ed25519::PrivateKey::from_string(&encoded)
        .map_err(|_| "invalid Stellar secret key")?;
    let key = SigningKey::from_bytes(&seed.0);
    seed.0.zeroize();
    Ok(key)
}

pub fn sign(key: &SigningKey, digest: &[u8; 32]) -> [u8; 64] {
    key.sign(digest).to_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_stellar_tx_sign_testnet() {
        // Public test fixture only: seed [7; 32], testnet payment of 1 XLM,
        // destination seed [8; 32], sequence 2, fee 100, no timeout.
        let key = decode(Zeroizing::new(
            "SADQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQP54X".to_owned(),
        ))
        .unwrap();
        assert_eq!(sign_envelope(&key, "Test SDF Network ; September 2015", "AAAAAgAAAADqSmxj4pxSCr71UHsTLsX5lUd2rr6+e5JCHuppFEbSLAAAAGQAAAAAAAAAAgAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAQAAAAATmPYsbRpFfFG6aktfPb0vafypMhYhjciZfkFr0X2TygAAAAAAAAAAAJiWgAAAAAAAAAAA").unwrap(), "AAAAAgAAAADqSmxj4pxSCr71UHsTLsX5lUd2rr6+e5JCHuppFEbSLAAAAGQAAAAAAAAAAgAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAQAAAAATmPYsbRpFfFG6aktfPb0vafypMhYhjciZfkFr0X2TygAAAAAAAAAAAJiWgAAAAAAAAAABFEbSLAAAAECPRpkscoxit+78peLKUcdAIuti3Syrwwbne/q+2ij8HFke5ITnUruQcSoS+9SMrIMw+a3IvMdkzqIbwWO8RuUC");
        let digest: [u8; 32] =
            hex::decode("aaeeb7b2e7cea3214c906e6bf310fb682ab16b24e0ba9265d3b96fb7b5309baf")
                .unwrap()
                .try_into()
                .unwrap();
        assert_eq!(hex::encode(sign(&key, &digest)), "8f46992c728c62b7eefca5e2ca51c74022eb62dd2cabc306e77bfabeda28fc1c591ee484e752bb90712a12fbd48cac8330f9adc8bcc764cea21bc163bc46e502");
    }
    #[test]
    fn reject_invalid_names_and_seeds() {
        assert!(load("../outside").is_err());
        assert!(decode(Zeroizing::new("invalid".to_owned())).is_err());
    }
}

pub fn sign_envelope(key: &SigningKey, passphrase: &str, encoded: &str) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    use stellar_xdr::{
        DecoratedSignature, Limits, ReadXdr, Signature, SignatureHint, TransactionEnvelope,
        WriteXdr,
    };
    anyhow::ensure!(!passphrase.is_empty(), "empty network passphrase");
    let mut envelope = TransactionEnvelope::from_xdr_base64(encoded, Limits::none())?;
    let digest = envelope.hash(Sha256::digest(passphrase.as_bytes()).into())?;
    let signatures = match &mut envelope {
        TransactionEnvelope::Tx(tx) => &mut tx.signatures,
        TransactionEnvelope::TxFeeBump(tx) => &mut tx.signatures,
        TransactionEnvelope::TxV0(tx) => &mut tx.signatures,
    };
    let mut list = signatures.to_vec();
    list.push(DecoratedSignature {
        hint: SignatureHint(key.verifying_key().as_bytes()[28..].try_into()?),
        signature: Signature(sign(key, &digest).to_vec().try_into()?),
    });
    *signatures = list.try_into()?;
    Ok(envelope.to_xdr_base64(Limits::none())?)
}

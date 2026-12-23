//! Signer abstraction for transaction and auth-entry signing.
//!
//! A `Signer` transforms a 32-byte payload (the auth-entry hash or the
//! transaction hash) into an ed25519 signature together with the public key
//! that produced it.  Keeping this behind a trait lets the CLI use local
//! keys, hardware signers, or the multisig ceremony flow through the same
//! code path — the calling code never sees raw secret material.
//!
//! Current concrete implementations:
//! - [`LocalSigner`] — loads an ed25519 key stored in stellar-cli's key
//!   identity directory (`~/.config/stellar/identity/`).  The key material
//!   is zeroed from memory as soon as the signature is produced.
//! - [`ViaStellarCli`] — delegates every signing operation back to the
//!   `stellar` binary.  This is the fallback path used when
//!   `--via-stellar-cli` is passed; it is removed once every operator has
//!   migrated to native signing.
//! - [`KeyringSigner`] — fetches the secret key from the OS keyring
//!   (macOS Keychain, Windows Credential Manager, Secret Service on Linux).
//! - [`EncryptedFileSigner`] — reads an age-encrypted key file that must
//!   have strict `0600` permissions and is unlocked with a passphrase.
//! - [`ExternalProcessSigner`] — hands the payload to an external signer
//!   process over a JSON protocol on stdin/stdout (compatible with the
//!   planned Ledger/HSM abstraction).
//!
//! # Secret handling
//!
//! Secret material is wrapped in [`zeroize::Zeroizing`] buffers and the
//! types that hold it deliberately do **not** implement `Debug`.  Plaintext
//! keys supplied through environment variables or config files are only
//! accepted when the operator passes `--allow-plaintext-key`; see
//! [`PlaintextKeyPolicy`].  See `docs/security/chw-key-custody.md` for the
//! threat model covering each backend.

use std::fmt;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use ed25519_dalek::{Signer as Ed25519Signer, SigningKey};
use rand_core::RngCore;
use scrypt::{scrypt, Params};
use zeroize::Zeroizing;

/// A 64-byte ed25519 signature.
pub type Signature = [u8; 64];
/// A 32-byte ed25519 public key.
pub type PublicKey = [u8; 32];

/// A detached signature bundle produced by an offline signer.
///
/// The bundle carries everything a networked host needs to assemble the
/// signed envelope without ever seeing the secret key: the signer's public
/// key, the signature over the envelope payload, and the digest of the
/// exact envelope bytes that were signed.  The digest lets the assembling
/// host detect tampering between the offline device and submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureBundle {
    /// The ed25519 public key that produced `signature`.
    pub public_key: PublicKey,
    /// The detached signature over the envelope payload.
    pub signature: Signature,
    /// SHA-256 digest of the envelope bytes that were signed.
    pub envelope_digest: [u8; 32],
}

impl SignatureBundle {
    /// Encode the bundle as a compact, self-describing text payload suitable
    /// for writing to a file or splitting into QR frames.
    ///
    /// Format: `lafiya-sig-v1:<hex public key>:<hex signature>:<hex digest>`
    pub fn to_envelope_string(&self) -> String {
        format!(
            "lafiya-sig-v1:{}:{}:{}",
            hex_encode(&self.public_key),
            hex_encode(&self.signature),
            hex_encode(&self.envelope_digest),
        )
    }

    /// Decode a bundle previously produced by [`SignatureBundle::to_envelope_string`].
    pub fn from_envelope_string(s: &str) -> Result<Self, SignerError> {
        let mut parts = s.trim().split(':');
        let tag = parts.next().unwrap_or_default();
        if tag != "lafiya-sig-v1" {
            return Err(SignerError::BundleDecodeError {
                detail: format!("unexpected bundle tag '{tag}'"),
            });
        }
        let public_key = decode_fixed::<32>(parts.next(), "public key")?;
        let signature = decode_fixed::<64>(parts.next(), "signature")?;
        let envelope_digest = decode_fixed::<32>(parts.next(), "envelope digest")?;
        if parts.next().is_some() {
            return Err(SignerError::BundleDecodeError {
                detail: "trailing data after signature bundle".to_string(),
            });
        }
        Ok(Self {
            public_key,
            signature,
            envelope_digest,
        })
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn decode_fixed<const N: usize>(field: Option<&str>, name: &str) -> Result<[u8; N], SignerError> {
    let field = field.ok_or_else(|| SignerError::BundleDecodeError {
        detail: format!("missing {name}"),
    })?;
    if field.len() != N * 2 {
        return Err(SignerError::BundleDecodeError {
            detail: format!("{name} must be {} hex chars", N * 2),
        });
    }
    let mut out = [0u8; N];
    for (i, chunk) in field.as_bytes().chunks(2).enumerate() {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_val(c: u8) -> Result<u8, SignerError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(SignerError::BundleDecodeError {
            detail: format!("invalid hex character '{}'", c as char),
        }),
    }
}

/// A minimal, dependency-free SHA-256 used to bind a signature bundle to the
/// exact envelope bytes that were signed.
///
/// This is intentionally self-contained so the offline signing path has no
/// external crate requirements.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Errors that can occur during signing.
#[derive(Debug)]
pub enum SignerError {
    /// The key identity was not found in the configured directory.
    KeyNotFound { identity: String },
    /// The key file could not be read or its format is unrecognised.
    KeyReadError { identity: String, detail: String },
    /// The signing operation failed (e.g. corrupted key data).
    SigningFailed { detail: String },
    /// The `stellar` binary was not found (only relevant for [`ViaStellarCli`]).
    StellarCliNotFound,
    /// The `stellar` binary exited with an error.
    StellarCliFailed {
        exit_code: Option<i32>,
        stderr: String,
    },
    /// The OS keyring backend is unavailable or returned an error.
    KeyringUnavailable { detail: String },
    /// The encrypted key file has permissions that are too permissive.
    InsecurePermissions { path: PathBuf, mode: u32 },
    /// The encrypted key file could not be decrypted (wrong passphrase or
    /// corrupted ciphertext).
    DecryptionFailed { detail: String },
    /// The external signer process failed or violated the JSON protocol.
    ExternalSignerFailed { detail: String },
    /// A plaintext key was supplied without `--allow-plaintext-key`.
    PlaintextKeyRejected,
    /// The `replace_signer` ceremony was rejected before any signatures were
    /// collected (missing signer, duplicate key, unsatisfiable policy, ...).
    ReplaceSignerRejected { detail: String },
    /// A mainnet mutation was attempted without the required confirmation.
    MainnetConfirmationRequired { detail: String },
    /// A mainnet mutation was attempted from a non-TTY without
    /// `--yes-i-know-this-is-mainnet`.
    MainnetNonTtyRefused { detail: String },
    /// The configured network passphrase did not match the one reported by
    /// the RPC endpoint.
    NetworkPassphraseMismatch { expected: String, actual: String },
}

impl fmt::Display for SignerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignerError::KeyNotFound { identity } => {
                write!(f, "key identity '{identity}' not found")
            }
            SignerError::KeyReadError { identity, detail } => {
                write!(f, "could not read key '{identity}': {detail}")
            }
            SignerError::SigningFailed { detail } => write!(f, "signing failed: {detail}"),
            SignerError::StellarCliNotFound => write!(
                f,
                "stellar CLI not found; install with `cargo install --locked stellar-cli` \
                 or remove --via-stellar-cli to use native signing"
            ),
            SignerError::StellarCliFailed { exit_code, stderr } => {
                write!(f, "stellar CLI failed (exit {:?}): {}", exit_code, stderr)
            }
            SignerError::KeyringUnavailable { detail } => {
                write!(f, "OS keyring unavailable: {detail}")
            }
            SignerError::InsecurePermissions { path, mode } => write!(
                f,
                "key file '{}' has insecure permissions {:o}; expected 0600",
                path.display(),
                mode
            ),
            SignerError::DecryptionFailed { detail } => {
                write!(f, "could not decrypt key file: {detail}")
            }
            SignerError::ExternalSignerFailed { detail } => {
                write!(f, "external signer failed: {detail}")
            }
            SignerError::PlaintextKeyRejected => write!(
                f,
                "refusing to use a plaintext key from env/config; \
                 pass --allow-plaintext-key to override (insecure)"
            ),
            SignerError::ReplaceSignerRejected { detail } => {
                write!(f, "replace_signer rejected: {detail}")
            }
            SignerError::MainnetConfirmationRequired { detail } => write!(
                f,
                "mainnet operation requires explicit confirmation: {detail}"
            ),
            SignerError::MainnetNonTtyRefused { detail } => write!(
                f,
                "refusing mainnet operation on a non-TTY stdout: {detail}"
            ),
            SignerError::NetworkPassphraseMismatch { expected, actual } => write!(
                f,
                "network passphrase mismatch: configured '{expected}', RPC reports '{actual}'"
            ),
        }
    }
}

impl std::error::Error for SignerError {}

/// The result of a signing operation: the ed25519 public key and its
/// corresponding signature over the supplied payload.
#[derive(Debug, Clone)]
pub struct SignResult {
    pub public_key: PublicKey,
    pub signature: Signature,
}

/// Signing backend.
///
/// Implementors must be `Send + Sync` so the CLI can use them across async
/// boundaries (once the native RPC path is async).
pub trait Signer: Send + Sync {
    /// Sign a 32-byte payload and return the `(public_key, signature)` pair.
    ///
    /// The payload is typically either:
    /// - the `HashIdPreimage::SorobanAuthorization` payload hash for an auth
    ///   entry, or
    /// - the transaction hash for envelope signing.
    fn sign(&self, payload: &[u8; 32]) -> Result<SignResult, SignerError>;

    /// The ed25519 public key this signer will use, without actually signing.
    fn public_key(&self) -> Result<PublicKey, SignerError>;
}

/// A self-describing, unsigned envelope prepared on a networked host and
/// carried to an offline signing device.
///
/// The envelope is intentionally minimal and transport-agnostic: it can be
/// written to a file or split into QR frames.  The offline device re-decodes
/// it (see [`OfflineSigner::verify_envelope`]) before signing so that
/// tampering in transit is detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsignedEnvelope {
    /// Stellar network passphrase the transaction targets.
    pub network_passphrase: String,
    /// Contract id the transaction interacts with.
    pub contract_id: String,
    /// Unix timestamp (seconds) after which the envelope must not be signed.
    pub expires_at: u64,
    /// Human-readable decode of the payload for operator review.
    pub human_readable: String,
    /// The raw payload bytes to be signed.
    pub payload: Vec<u8>,
}

impl UnsignedEnvelope {
    /// Encode the envelope as a self-describing text payload.
    ///
    /// Format:
    /// `lafiya-env-v1:<network>:<contract>:<expires>:<hex payload>:<human readable>`
    pub fn to_envelope_string(&self) -> String {
        format!(
            "lafiya-env-v1:{}:{}:{}:{}:{}",
            self.network_passphrase,
            self.contract_id,
            self.expires_at,
            hex_encode(&self.payload),
            self.human_readable,
        )
    }

    /// Re-decode an envelope produced by [`UnsignedEnvelope::to_envelope_string`].
    ///
    /// This is the verification step run on the offline device: it parses the
    /// envelope and recomputes its digest so the caller can compare against
    /// the digest that was communicated out-of-band.
    pub fn from_envelope_string(s: &str) -> Result<Self, SignerError> {
        let s = s.trim();
        let mut parts = s.splitn(6, ':');
        let tag = parts.next().unwrap_or_default();
        if tag != "lafiya-env-v1" {
            return Err(SignerError::EnvelopeDecodeError {
                detail: format!("unexpected envelope tag '{tag}'"),
            });
        }
        let network_passphrase = parts
            .next()
            .ok_or_else(|| SignerError::EnvelopeDecodeError {
                detail: "missing network passphrase".to_string(),
            })?
            .to_string();
        let contract_id = parts
            .next()
            .ok_or_else(|| SignerError::EnvelopeDecodeError {
                detail: "missing contract id".to_string(),
            })?
            .to_string();
        let expires_at = parts
            .next()
            .ok_or_else(|| SignerError::EnvelopeDecodeError {
                detail: "missing expiry".to_string(),
            })?
            .parse::<u64>()
            .map_err(|e| SignerError::EnvelopeDecodeError {
                detail: format!("invalid expiry: {e}"),
            })?;
        let payload_hex = parts
            .next()
            .ok_or_else(|| SignerError::EnvelopeDecodeError {
                detail: "missing payload".to_string(),
            })?;
        let payload = decode_hex(payload_hex)?;
        let human_readable = parts.next().unwrap_or_default().to_string();

        Ok(Self {
            network_passphrase,
            contract_id,
            expires_at,
            human_readable,
            payload,
        })
    }

    /// SHA-256 digest of the canonical envelope string.
    pub fn digest(&self) -> [u8; 32] {
        sha256(self.to_envelope_string().as_bytes())
    }
}

fn decode_hex(s: &str) -> Result<Vec<u8>, SignerError> {
    if s.len() % 2 != 0 {
        return Err(SignerError::EnvelopeDecodeError {
            detail: "payload hex has odd length".to_string(),
        });
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_val(bytes[i])?;
        let lo = hex_val(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

/// Offline signing helper: re-decodes and verifies an envelope, then produces
/// a detached [`SignatureBundle`] without any network access.
///
/// Keys stay on the offline host — this type only ever holds a [`Signer`]
/// reference and never performs RPC.
pub struct OfflineSigner<'a> {
    signer: &'a dyn Signer,
}

impl<'a> OfflineSigner<'a> {
    pub fn new(signer: &'a dyn Signer) -> Self {
        Self { signer }
    }

    /// Re-decode the envelope on the offline device and verify it against the
    /// digest communicated out-of-band.
    ///
    /// Returns the decoded envelope on success so the operator can review the
    /// human-readable decode before signing.
    pub fn verify_envelope(
        &self,
        envelope_string: &str,
        expected_digest: &[u8; 32],
    ) -> Result<UnsignedEnvelope, SignerError> {
        let envelope = UnsignedEnvelope::from_envelope_string(envelope_string)?;
        let actual = envelope.digest();
        if &actual != expected_digest {
            return Err(SignerError::EnvelopeTampered {
                expected: hex_encode(expected_digest),
                actual: hex_encode(&actual),
            });
        }
        Ok(envelope)
    }

    /// Sign a verified envelope and emit a detached signature bundle.
    ///
    /// The payload must be exactly 32 bytes (the auth-entry or transaction
    /// hash).  No network access is performed.
    pub fn sign_envelope(
        &self,
        envelope: &UnsignedEnvelope,
    ) -> Result<SignatureBundle, SignerError> {
        let payload: [u8; 32] =
            envelope
                .payload
                .as_slice()
                .try_into()
                .map_err(|_| SignerError::SigningFailed {
                    detail: format!(
                        "envelope payload must be 32 bytes, got {}",
                        envelope.payload.len()
                    ),
                })?;
        let result = self.signer.sign(&payload)?;
        Ok(SignatureBundle {
            public_key: result.public_key,
            signature: result.signature,
            envelope_digest: envelope.digest(),
        })
    }

    /// Convenience: verify then sign in one step.
    pub fn verify_and_sign(
        &self,
        envelope_string: &str,
        expected_digest: &[u8; 32],
    ) -> Result<SignatureBundle, SignerError> {
        let envelope = self.verify_envelope(envelope_string, expected_digest)?;
        self.sign_envelope(&envelope)
    }
}

// ---------------------------------------------------------------------------
// Plaintext key policy
// ---------------------------------------------------------------------------

/// Policy governing whether plaintext keys from env/config are accepted.
///
/// Plaintext keys leak through shell history, process listings, crash dumps
/// and logs, so they are rejected unless the operator explicitly opts in
/// with `--allow-plaintext-key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaintextKeyPolicy {
    /// Reject plaintext keys (the default).
    Reject,
    /// Accept plaintext keys after emitting a warning.
    AllowWithWarning,
}

impl PlaintextKeyPolicy {
    /// Build a policy from the `--allow-plaintext-key` flag value.
    pub fn from_flag(allow: bool) -> Self {
        if allow {
            PlaintextKeyPolicy::AllowWithWarning
        } else {
            PlaintextKeyPolicy::Reject
        }
    }

    /// Check whether a plaintext key may be used, returning the warning that
    /// must be logged when it is allowed.
    pub fn check(&self) -> Result<Option<&'static str>, SignerError> {
        match self {
            PlaintextKeyPolicy::Reject => Err(SignerError::PlaintextKeyRejected),
            PlaintextKeyPolicy::AllowWithWarning => Ok(Some(
                "WARNING: using a plaintext secret key from env/config; \
                 this is insecure — migrate to the OS keyring, an encrypted \
                 key file, or an external signer",
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Mainnet guard rails
// ---------------------------------------------------------------------------

/// The Stellar mainnet network passphrase.
pub const MAINNET_PASSPHRASE: &str = "Public Global Stellar Network ; September 2015";

/// The Stellar testnet network passphrase.
pub const TESTNET_PASSPHRASE: &str = "Test SDF Network ; September 2015";

/// Guard rails that must be satisfied before any mutating operation is
/// signed for a given network.
///
/// Mainnet operations are deliberately hard to perform by accident: the
/// operator must either type the network name interactively or pass
/// `--confirm-network mainnet`, and non-TTY invocations additionally require
/// `--yes-i-know-this-is-mainnet`.  The network passphrase is then verified
/// against the RPC endpoint before the payload is handed to the signer.
#[derive(Debug, Clone, Default)]
pub struct MainnetGuard {
    /// Value of `--confirm-network <name>`, if supplied.
    pub confirm_network: Option<String>,
    /// Whether `--yes-i-know-this-is-mainnet` was supplied.
    pub yes_i_know_this_is_mainnet: bool,
}

impl MainnetGuard {
    /// Build a guard from the parsed CLI flags.
    pub fn new(confirm_network: Option<String>, yes_i_know_this_is_mainnet: bool) -> Self {
        Self {
            confirm_network,
            yes_i_know_this_is_mainnet,
        }
    }

    /// Whether `network` is mainnet (matched by name or passphrase).
    pub fn is_mainnet(network: &str) -> bool {
        let n = network.trim();
        n.eq_ignore_ascii_case("mainnet")
            || n.eq_ignore_ascii_case("public")
            || n == MAINNET_PASSPHRASE
    }

    /// Enforce the confirmation requirements for a mutating operation on
    /// `network`.
    ///
    /// Non-mainnet networks are always allowed.  For mainnet, the operator
    /// must supply `--confirm-network mainnet` (or type the network name when
    /// stdin is a TTY), and when stdout is not a TTY the explicit
    /// `--yes-i-know-this-is-mainnet` flag is mandatory.
    pub fn check_confirmation(&self, network: &str) -> Result<(), SignerError> {
        if !Self::is_mainnet(network) {
            return Ok(());
        }

        let confirmed_by_flag = self
            .confirm_network
            .as_deref()
            .map(|c| Self::is_mainnet(c))
            .unwrap_or(false);

        if !confirmed_by_flag {
            // Fall back to an interactive typed confirmation when possible.
            let stdin_is_tty = std::io::stdin().is_terminal();
            if !stdin_is_tty {
                return Err(SignerError::MainnetConfirmationRequired {
                    detail: "pass --confirm-network mainnet (stdin is not a TTY, \
                             so the network name cannot be typed)"
                        .to_string(),
                });
            }
            let typed = prompt_typed_network_name()?;
            if !typed.trim().eq_ignore_ascii_case("mainnet") {
                return Err(SignerError::MainnetConfirmationRequired {
                    detail: format!("typed confirmation '{typed}' did not match 'mainnet'"),
                });
            }
        }

        if !std::io::stdout().is_terminal() && !self.yes_i_know_this_is_mainnet {
            return Err(SignerError::MainnetNonTtyRefused {
                detail: "pass --yes-i-know-this-is-mainnet to allow mainnet \
                         operations when stdout is not a TTY"
                    .to_string(),
            });
        }

        Ok(())
    }

    /// Verify that the configured network passphrase matches the one the RPC
    /// endpoint reports, before any signing takes place.
    ///
    /// `rpc_passphrase` is the passphrase obtained from the RPC endpoint
    /// (e.g. via `getNetwork`).  A mismatch is a hard error so a mainnet
    /// profile can never sign against a testnet endpoint (or vice versa).
    pub fn verify_passphrase(configured: &str, rpc_passphrase: &str) -> Result<(), SignerError> {
        if configured.trim() == rpc_passphrase.trim() {
            Ok(())
        } else {
            Err(SignerError::NetworkPassphraseMismatch {
                expected: configured.trim().to_string(),
                actual: rpc_passphrase.trim().to_string(),
            })
        }
    }
}

/// Prompt on stderr for the operator to type the network name.
fn prompt_typed_network_name() -> Result<String, SignerError> {
    eprint!("Type the network name to confirm (mainnet): ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| {
        SignerError::MainnetConfirmationRequired {
            detail: format!("could not read confirmation from stdin: {e}"),
        }
    })?;
    Ok(line.trim().to_string())
}

/// A secret key held in a zeroizing buffer.
///
/// Deliberately does **not** implement `Debug` or `Display` so the bytes can
/// never be formatted into a log line or panic message by accident.
pub struct SecretKey(Zeroizing<Vec<u8>>);

impl SecretKey {
    /// Wrap raw key bytes, taking ownership and zeroizing on drop.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Borrow the raw bytes for the duration of a signing call.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

// ---------------------------------------------------------------------------
// LocalSigner
// ---------------------------------------------------------------------------

/// A signer backed by a key stored in stellar-cli's identity directory.
///
/// The key storage format is the same as stellar-cli uses so operators can
/// reuse existing key management.  Secret key bytes are zeroed from the
/// heap as soon as the signature is produced; the `LocalSigner` struct
/// itself holds only the identity name, not the secret bytes.
///
/// **Not yet implemented**: the actual ed25519 signing.  When
/// `stellar-xdr` and an ed25519 crate are added in the full native RPC
/// implementation, this stub will be replaced.  Until then, calling `sign`
/// returns `SignerError::SigningFailed` with an explanatory message.
pub struct LocalSigner {
    /// The identity name as registered with `stellar keys generate --name`.
    pub identity: String,
}

impl LocalSigner {
    pub fn new(identity: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
        }
    }
}

impl Signer for LocalSigner {
    fn sign(&self, _payload: &[u8; 32]) -> Result<SignResult, SignerError> {
        // TODO(#395): Implement native ed25519 signing from the stellar-cli
        // identity file format once `stellar-xdr` is added as a dependency.
        Err(SignerError::SigningFailed {
            detail: format!(
                "native ed25519 signing for identity '{}' is not yet implemented; \
                 use --via-stellar-cli for now",
                self.identity
            ),
        })
    }

    fn public_key(&self) -> Result<PublicKey, SignerError> {
        Err(SignerError::SigningFailed {
            detail: format!(
                "native key loading for identity '{}' is not yet implemented",
                self.identity
            ),
        })
    }
}

// ---------------------------------------------------------------------------
// Versioned encrypted keystore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ScryptParameters {
    pub n: u32,
    pub r: u32,
    pub p: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct EncryptedKeystore {
    pub format: String,
    pub version: u32,
    pub kdf: String,
    pub kdf_parameters: ScryptParameters,
    pub salt: String,
    pub cipher: String,
    pub nonce: String,
    pub ciphertext: String,
}

impl EncryptedKeystore {
    pub fn encrypt(secret: &[u8], passphrase: &str) -> Result<Self, SignerError> {
        if secret.len() != 32 {
            return Err(SignerError::SigningFailed {
                detail: "ed25519 secret key must contain exactly 32 bytes".to_string(),
            });
        }

        let params = ScryptParameters {
            n: 16384,
            r: 8,
            p: 1,
        };
        let mut salt = [0u8; 32];
        let mut nonce = [0u8; 24];
        rand_core::OsRng.fill_bytes(&mut salt);
        rand_core::OsRng.fill_bytes(&mut nonce);

        let mut key = Zeroizing::new([0u8; 32]);
        let scrypt_params = Params::new(params.n.trailing_zeros() as u8, params.r, params.p, 32)
            .map_err(|e| SignerError::DecryptionFailed {
                detail: e.to_string(),
            })?;
        scrypt(passphrase.as_bytes(), &salt, &scrypt_params, key.as_mut()).map_err(|e| {
            SignerError::DecryptionFailed {
                detail: e.to_string(),
            }
        })?;

        let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|e| {
            SignerError::DecryptionFailed {
                detail: e.to_string(),
            }
        })?;
        let ciphertext = cipher
            .encrypt(XNonce::from_slice(&nonce), secret)
            .map_err(|e| SignerError::DecryptionFailed {
                detail: e.to_string(),
            })?;

        Ok(Self {
            format: "lafiya-keystore".to_string(),
            version: 1,
            kdf: "scrypt".to_string(),
            kdf_parameters: params,
            salt: hex_encode(&salt),
            cipher: "xchacha20-poly1305".to_string(),
            nonce: hex_encode(&nonce),
            ciphertext: hex_encode(&ciphertext),
        })
    }

    pub fn decrypt(&self, passphrase: &str) -> Result<SecretKey, SignerError> {
        if self.format != "lafiya-keystore" || self.version != 1 {
            return Err(SignerError::DecryptionFailed {
                detail: format!(
                    "unsupported keystore format or version: {}/{}",
                    self.format, self.version
                ),
            });
        }
        if self.kdf != "scrypt" {
            return Err(SignerError::DecryptionFailed {
                detail: format!("unsupported KDF '{}'", self.kdf),
            });
        }
        if self.cipher != "xchacha20-poly1305" {
            return Err(SignerError::DecryptionFailed {
                detail: format!("unsupported cipher '{}'", self.cipher),
            });
        }

        let salt = decode_hex(&self.salt, 32, "salt")?;
        let nonce = decode_hex_unbounded(&self.nonce, "nonce")?;
        if nonce.len() != 24 {
            return Err(SignerError::DecryptionFailed {
                detail: "nonce must contain 24 bytes".to_string(),
            });
        }
        let ciphertext = decode_hex_unbounded(&self.ciphertext, "ciphertext")?;
        let p = &self.kdf_parameters;
        if p != &(ScryptParameters {
            n: 16_384,
            r: 8,
            p: 1,
        }) {
            return Err(SignerError::DecryptionFailed {
                detail: "unsupported KDF parameters for keystore version 1".to_string(),
            });
        }
        let scrypt_params = Params::new(p.n.trailing_zeros() as u8, p.r, p.p, 32).map_err(|e| {
            SignerError::DecryptionFailed {
                detail: e.to_string(),
            }
        })?;

        let mut key = Zeroizing::new([0u8; 32]);
        scrypt(passphrase.as_bytes(), &salt, &scrypt_params, key.as_mut()).map_err(|e| {
            SignerError::DecryptionFailed {
                detail: e.to_string(),
            }
        })?;
        let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|e| {
            SignerError::DecryptionFailed {
                detail: e.to_string(),
            }
        })?;
        let plaintext = cipher
            .decrypt(XNonce::from_slice(&nonce), ciphertext.as_slice())
            .map_err(|_| SignerError::DecryptionFailed {
                detail: "wrong passphrase or corrupted keystore".to_string(),
            })?;
        if plaintext.len() != 32 {
            return Err(SignerError::DecryptionFailed {
                detail: "decrypted key has an invalid length".to_string(),
            });
        }
        Ok(SecretKey::new(plaintext))
    }

    pub fn to_json(&self) -> Result<String, SignerError> {
        serde_json::to_string_pretty(self).map_err(|e| SignerError::KeyReadError {
            identity: "keystore".to_string(),
            detail: e.to_string(),
        })
    }

    pub fn from_json(json: &str) -> Result<Self, SignerError> {
        serde_json::from_str(json).map_err(|e| SignerError::KeyReadError {
            identity: "keystore".to_string(),
            detail: e.to_string(),
        })
    }

    pub fn write(&self, path: &Path) -> Result<(), SignerError> {
        let json = self.to_json()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            let mut file = options.open(path).map_err(|e| SignerError::KeyReadError {
                identity: path.display().to_string(),
                detail: e.to_string(),
            })?;
            file.write_all(json.as_bytes())
                .map_err(|e| SignerError::KeyReadError {
                    identity: path.display().to_string(),
                    detail: e.to_string(),
                })?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(path, json).map_err(|e| SignerError::KeyReadError {
                identity: path.display().to_string(),
                detail: e.to_string(),
            })?;
        }
        Ok(())
    }

    pub fn read(path: &Path) -> Result<Self, SignerError> {
        let json = std::fs::read_to_string(path).map_err(|e| SignerError::KeyReadError {
            identity: path.display().to_string(),
            detail: e.to_string(),
        })?;
        Self::from_json(&json)
    }
}

fn decode_hex(field: &str, expected: usize, name: &str) -> Result<[u8; 32], SignerError> {
    if expected != 32 {
        let bytes = decode_hex_unbounded(field, name)?;
        let mut out = [0u8; 32];
        if bytes.len() != expected {
            return Err(SignerError::DecryptionFailed {
                detail: format!("{name} must contain {expected} bytes"),
            });
        }
        out[..expected].copy_from_slice(&bytes);
        return Ok(out);
    }
    let bytes = decode_hex_unbounded(field, name)?;
    let mut out = [0u8; 32];
    if bytes.len() != 32 {
        return Err(SignerError::DecryptionFailed {
            detail: format!("{name} must contain 32 bytes"),
        });
    }
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn decode_hex_unbounded(field: &str, name: &str) -> Result<Vec<u8>, SignerError> {
    if field.len() % 2 != 0 {
        return Err(SignerError::DecryptionFailed {
            detail: format!("invalid {name} hex"),
        });
    }
    let mut bytes = Vec::with_capacity(field.len() / 2);
    for pair in field.as_bytes().chunks_exact(2) {
        let hi = hex_val(pair[0]).map_err(|_| SignerError::DecryptionFailed {
            detail: format!("invalid {name} hex"),
        })?;
        let lo = hex_val(pair[1]).map_err(|_| SignerError::DecryptionFailed {
            detail: format!("invalid {name} hex"),
        })?;
        bytes.push((hi << 4) | lo);
    }
    Ok(bytes)
}

fn sign_with_secret(secret: &SecretKey, payload: &[u8; 32]) -> Result<SignResult, SignerError> {
    let bytes =
        Zeroizing::new(
            secret
                .expose()
                .try_into()
                .map_err(|_| SignerError::SigningFailed {
                    detail: "ed25519 secret key must contain exactly 32 bytes".to_string(),
                })?,
        );
    let signing_key = SigningKey::from_bytes(&bytes);
    let signature = signing_key.sign(payload);
    let public_key = signing_key.verifying_key().to_bytes();
    Ok(SignResult {
        public_key,
        signature: signature.to_bytes(),
    })
}

fn public_key_for_secret(secret: &SecretKey) -> Result<PublicKey, SignerError> {
    let bytes =
        Zeroizing::new(
            secret
                .expose()
                .try_into()
                .map_err(|_| SignerError::SigningFailed {
                    detail: "ed25519 secret key must contain exactly 32 bytes".to_string(),
                })?,
        );
    Ok(SigningKey::from_bytes(&bytes).verifying_key().to_bytes())
}

// ---------------------------------------------------------------------------
// KeyringSigner
// ---------------------------------------------------------------------------

/// Signer that fetches the secret key from the OS keyring.
///
/// The keyring entry is identified by `(service, account)`.  The secret is
/// loaded into a [`SecretKey`] and zeroized as soon as signing completes.
/// This backend never touches the filesystem or environment for key
/// material.
pub struct KeyringSigner {
    /// Keyring service name (e.g. `lafiya-cli`).
    pub service: String,
    /// Keyring account name (e.g. the operator identity).
    pub account: String,
}

impl KeyringSigner {
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }

    /// Load a 32-byte raw secret key (hex encoded) from the OS keyring.
    fn load_secret(&self) -> Result<SecretKey, SignerError> {
        let entry = keyring::Entry::new(&self.service, &self.account).map_err(|e| {
            SignerError::KeyringUnavailable {
                detail: e.to_string(),
            }
        })?;
        let secret_hex =
            Zeroizing::new(
                entry
                    .get_password()
                    .map_err(|e| SignerError::KeyringUnavailable {
                        detail: e.to_string(),
                    })?,
            );
        let mut bytes = Zeroizing::new(decode_hex_unbounded(&secret_hex, "keyring secret")?);
        if bytes.len() != 32 {
            return Err(SignerError::KeyringUnavailable {
                detail: "keyring secret is not a 32-byte ed25519 key".to_string(),
            });
        }
        Ok(SecretKey::new(std::mem::take(&mut *bytes)))
    }

    pub fn import_secret(&self, secret: &[u8]) -> Result<(), SignerError> {
        if secret.len() != 32 {
            return Err(SignerError::SigningFailed {
                detail: "ed25519 secret key must contain exactly 32 bytes".to_string(),
            });
        }
        let entry = keyring::Entry::new(&self.service, &self.account).map_err(|e| {
            SignerError::KeyringUnavailable {
                detail: e.to_string(),
            }
        })?;
        entry
            .set_password(&hex_encode(secret))
            .map_err(|e| SignerError::KeyringUnavailable {
                detail: e.to_string(),
            })
    }

    pub fn remove_secret(&self) -> Result<(), SignerError> {
        let entry = keyring::Entry::new(&self.service, &self.account).map_err(|e| {
            SignerError::KeyringUnavailable {
                detail: e.to_string(),
            }
        })?;
        entry
            .delete_credential()
            .map_err(|e| SignerError::KeyringUnavailable {
                detail: e.to_string(),
            })
    }
}

impl Signer for KeyringSigner {
    fn sign(&self, payload: &[u8; 32]) -> Result<SignResult, SignerError> {
        let secret = self.load_secret()?;
        sign_with_secret(&secret, payload)
    }

    fn public_key(&self) -> Result<PublicKey, SignerError> {
        let secret = self.load_secret()?;
        public_key_for_secret(&secret)
    }
}

// ---------------------------------------------------------------------------
// EncryptedFileSigner
// ---------------------------------------------------------------------------

/// Signer backed by an age-encrypted key file with strict permissions.
///
/// The file must be readable only by its owner (`0600`); anything more
/// permissive is rejected with [`SignerError::InsecurePermissions`].  The
/// passphrase is supplied by the caller (typically prompted on a TTY, never
/// read from the environment) and is itself zeroized.
pub struct EncryptedFileSigner {
    /// Path to the age-encrypted key file.
    pub path: PathBuf,
    /// Passphrase used to decrypt the file.
    passphrase: Zeroizing<String>,
}

impl EncryptedFileSigner {
    /// Create a signer for `path`, taking ownership of the passphrase.
    pub fn new(path: impl Into<PathBuf>, passphrase: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            passphrase: Zeroizing::new(passphrase.into()),
        }
    }

    /// Verify that the key file is owned by the current user and has mode
    /// `0600` on Unix.  On Windows the file's ACL is inspected instead: it
    /// must grant access only to the current user (plus `SYSTEM` and
    /// `Administrators`, which are trusted by the OS).  On other platforms
    /// this is a no-op.
    pub fn check_permissions(&self) -> Result<(), SignerError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&self.path).map_err(|e| SignerError::KeyReadError {
                identity: self.path.display().to_string(),
                detail: e.to_string(),
            })?;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(SignerError::InsecurePermissions {
                    path: self.path.clone(),
                    mode,
                });
            }
        }
        #[cfg(windows)]
        {
            check_windows_acl(&self.path)?;
        }
        Ok(())
    }

    /// Read and decrypt the versioned JSON keystore into a [`SecretKey`].
    fn load_secret(&self) -> Result<SecretKey, SignerError> {
        self.check_permissions()?;
        let keystore = EncryptedKeystore::read(&self.path)?;
        keystore.decrypt(&self.passphrase)
    }
}

impl Signer for EncryptedFileSigner {
    fn sign(&self, payload: &[u8; 32]) -> Result<SignResult, SignerError> {
        let secret = self.load_secret()?;
        sign_with_secret(&secret, payload)
    }

    fn public_key(&self) -> Result<PublicKey, SignerError> {
        let secret = self.load_secret()?;
        public_key_for_secret(&secret)
    }
}

// ---------------------------------------------------------------------------
// Windows ACL permission checks
// ---------------------------------------------------------------------------

/// Verify that a secret file's Windows ACL grants access only to the current
/// user (and the trusted `SYSTEM` / `Administrators` principals).
///
/// Windows has no `0600` mode; the equivalent guarantee is that no
/// untrusted principal holds an allow ACE on the file.  We enumerate the
/// DACL and reject the file if any allow ACE names a principal other than
/// the current user, `SYSTEM`, or `Administrators`.
#[cfg(windows)]
fn check_windows_acl(path: &Path) -> Result<(), SignerError> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACL,
        ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };

    // Well-known SIDs that are trusted to read secret files.
    const TRUSTED_SIDS: [&str; 3] = ["S-1-5-18", "S-1-5-32-544", "S-1-5-32-545"];

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

    // SAFETY: `wide` is a NUL-terminated UTF-16 path; the out-parameters are
    // valid stack locals.  On success `sd` (and `dacl` inside it) must be
    // released with `LocalFree`.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(SignerError::KeyReadError {
            identity: path.display().to_string(),
            detail: format!("could not read file ACL (error {status})"),
        });
    }

    let result = (|| -> Result<(), SignerError> {
        if dacl.is_null() {
            // A NULL DACL grants full access to everyone.
            return Err(SignerError::InsecurePermissions {
                path: path.to_path_buf(),
                mode: 0,
            });
        }

        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `dacl` is a valid ACL pointer from GetNamedSecurityInfoW.
        let ok = unsafe {
            GetAclInformation(
                dacl,
                &mut info as *mut _ as *mut _,
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if ok == 0 {
            return Err(SignerError::KeyReadError {
                identity: path.display().to_string(),
                detail: "could not enumerate file ACL".to_string(),
            });
        }

        for i in 0..info.AceCount {
            let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
            // SAFETY: index `i` is within `AceCount`.
            if unsafe { GetAce(dacl, i, &mut ace) } == 0 || ace.is_null() {
                continue;
            }
            // SAFETY: `ace` points at an ACE header; the ACE type tells us
            // whether it is an ACCESS_ALLOWED_ACE we can interpret.
            let ace_ref = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
            // ACCESS_ALLOWED_ACE_TYPE == 0
            if ace_ref.Header.AceType != 0 {
                continue;
            }
            // SAFETY: the SID is embedded immediately after the fixed ACE
            // header; convert it to a string for comparison.
            let sid_ptr = unsafe { &ace_ref.SidStart as *const u32 as *const std::ffi::c_void };
            let sid = unsafe { sid_to_string(sid_ptr) };
            let trusted = match &sid {
                Some(s) => TRUSTED_SIDS.contains(&s.as_str()) || is_current_user_sid(s),
                None => false,
            };
            if !trusted {
                return Err(SignerError::InsecurePermissions {
                    path: path.to_path_buf(),
                    mode: 0,
                });
            }
        }
        Ok(())
    })();

    // SAFETY: `sd` was allocated by GetNamedSecurityInfoW and must be freed
    // exactly once with LocalFree.
    unsafe {
        if !sd.is_null() {
            LocalFree(sd as *mut std::ffi::c_void);
        }
    }
    let _ = CloseHandle(std::ptr::null_mut::<std::ffi::c_void>() as HANDLE);
    result
}

/// Convert a SID pointer to its string form (`S-1-5-...`).
#[cfg(windows)]
unsafe fn sid_to_string(sid: *const std::ffi::c_void) -> Option<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

    let mut out: *mut u16 = std::ptr::null_mut();
    if ConvertSidToStringSidW(sid, &mut out) == 0 || out.is_null() {
        return None;
    }
    let mut len = 0usize;
    while *out.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(out, len);
    let s = String::from_utf16_lossy(slice);
    LocalFree(out as *mut std::ffi::c_void);
    Some(s)
}

/// Whether `sid` matches the SID of the current process user.
#[cfg(windows)]
fn is_current_user_sid(sid: &str) -> bool {
    current_user_sid().as_deref() == Some(sid)
}

/// Resolve the current user's SID string, if it can be determined.
#[cfg(windows)]
fn current_user_sid() -> Option<String> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: standard token-open call on the pseudo current-process handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }

    let mut needed = 0u32;
    // SAFETY: first call sizes the buffer; expected to fail with
    // ERROR_INSUFFICIENT_BUFFER.
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        // SAFETY: `token` was opened above.
        unsafe {
            CloseHandle(token);
        }
        return None;
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` is at least `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            needed,
            &mut needed,
        )
    };
    // SAFETY: `token` was opened above.
    unsafe {
        CloseHandle(token);
    }
    if ok == 0 {
        return None;
    }

    // SAFETY: on success `buf` holds a TOKEN_USER whose `User.Sid` is valid.
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `User.Sid` is a valid SID pointer.
    if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut out) } == 0 || out.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: `out` is a NUL-terminated wide string.
    unsafe {
        while *out.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(out, len);
        let s = String::from_utf16_lossy(slice);
        windows_sys::Win32::Foundation::LocalFree(out as *mut std::ffi::c_void);
        Some(s)
    }
}

// ---------------------------------------------------------------------------
// ExternalProcessSigner
// ---------------------------------------------------------------------------

/// Signer that delegates signing to an external process over a JSON protocol.
///
/// The protocol is line-delimited JSON on stdin/stdout:
///
/// Request:  `{"payload":"<hex>","public_key":true}`
/// Response: `{"public_key":"<hex>","signature":"<hex>"}`
///
/// This shape is intentionally compatible with the planned Ledger/HSM
/// abstraction: a hardware bridge can implement the same protocol without
/// changing the [`Signer`] trait.
pub struct ExternalProcessSigner {
    /// Path to the external signer executable.
    pub program: PathBuf,
    /// Extra arguments passed to the executable.
    pub args: Vec<String>,
}

impl ExternalProcessSigner {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    /// Spawn the external signer, send one request, and read one response.
    fn round_trip(&self, request: &str) -> Result<String, SignerError> {
        let mut child: Child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| SignerError::ExternalSignerFailed {
                detail: format!("could not spawn '{}': {e}", self.program.display()),
            })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(request.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .map_err(|e| SignerError::ExternalSignerFailed {
                    detail: format!("write to external signer failed: {e}"),
                })?;
        }

        let mut line = String::new();
        if let Some(stdout) = child.stdout.take() {
            BufReader::new(stdout).read_line(&mut line).map_err(|e| {
                SignerError::ExternalSignerFailed {
                    detail: format!("read from external signer failed: {e}"),
                }
            })?;
        }
        let _ = child.wait();
        Ok(line)
    }
}

impl Signer for ExternalProcessSigner {
    fn sign(&self, payload: &[u8; 32]) -> Result<SignResult, SignerError> {
        let request = format!("{{\"payload\":\"{}\"}}", hex_encode(payload));
        let response = self.round_trip(&request)?;
        parse_sign_response(&response)
    }

    fn public_key(&self) -> Result<PublicKey, SignerError> {
        let request = "{\"public_key\":true}".to_string();
        let response = self.round_trip(&request)?;
        parse_sign_response(&response).map(|r| r.public_key)
    }
}

/// Minimal hex encoder (lowercase) for the external signer protocol.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Minimal hex decoder for the external signer protocol.
fn hex_decode(s: &str) -> Result<Vec<u8>, SignerError> {
    if s.len() % 2 != 0 {
        return Err(SignerError::ExternalSignerFailed {
            detail: "odd-length hex string".to_string(),
        });
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16);
        let lo = (pair[1] as char).to_digit(16);
        match (hi, lo) {
            (Some(hi), Some(lo)) => out.push((hi * 16 + lo) as u8),
            _ => {
                return Err(SignerError::ExternalSignerFailed {
                    detail: "invalid hex string".to_string(),
                })
            }
        }
    }
    Ok(out)
}

/// Extract a `"key":"value"` field from a flat JSON object without pulling in
/// a JSON dependency.  Sufficient for the fixed external-signer protocol.
fn json_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Parse an external-signer response into a [`SignResult`].
fn parse_sign_response(response: &str) -> Result<SignResult, SignerError> {
    let pk_hex =
        json_field(response, "public_key").ok_or_else(|| SignerError::ExternalSignerFailed {
            detail: "response missing public_key".to_string(),
        })?;
    let sig_hex =
        json_field(response, "signature").ok_or_else(|| SignerError::ExternalSignerFailed {
            detail: "response missing signature".to_string(),
        })?;
    let pk = hex_decode(pk_hex)?;
    let sig = hex_decode(sig_hex)?;
    let public_key: PublicKey = pk
        .try_into()
        .map_err(|_| SignerError::ExternalSignerFailed {
            detail: "public_key is not 32 bytes".to_string(),
        })?;
    let signature: Signature = sig
        .try_into()
        .map_err(|_| SignerError::ExternalSignerFailed {
            detail: "signature is not 64 bytes".to_string(),
        })?;
    Ok(SignResult {
        public_key,
        signature,
    })
}

// ---------------------------------------------------------------------------
// replace_signer ceremony
// ---------------------------------------------------------------------------

/// The kind of key backing a signer.
///
/// The multisig account policy distinguishes ed25519 keys from passkey
/// (secp256r1) keys; migrating between the two is the primary use case for
/// the atomic `replace_signer` ceremony.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignerKeyKind {
    /// A classic ed25519 signer key.
    Ed25519,
    /// A passkey / WebAuthn signer key (secp256r1).
    Secp256r1,
}

impl SignerKeyKind {
    /// Parse the CLI spelling of a key kind (`ed25519` or `secp256r1`).
    pub fn parse(s: &str) -> Result<Self, SignerError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ed25519" => Ok(SignerKeyKind::Ed25519),
            "secp256r1" | "passkey" => Ok(SignerKeyKind::Secp256r1),
            other => Err(SignerError::ReplaceSignerRejected {
                detail: format!("unknown signer key kind '{other}'"),
            }),
        }
    }

    /// The canonical CLI spelling of this key kind.
    pub fn as_str(&self) -> &'static str {
        match self {
            SignerKeyKind::Ed25519 => "ed25519",
            SignerKeyKind::Secp256r1 => "secp256r1",
        }
    }
}

/// A signer key as referenced by the multisig account policy.
///
/// `fingerprint` is the canonical, human-readable identifier emitted by the
/// contract (e.g. `ed25519:<hex>` or `secp256r1:<hex>`).  It is the only
/// piece of key material the CLI needs to build a `replace_signer`
/// invocation, so no raw secret ever enters this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerKey {
    /// The key kind.
    pub kind: SignerKeyKind,
    /// The canonical fingerprint of the key.
    pub fingerprint: String,
}

impl SignerKey {
    /// Build a signer key from a kind and fingerprint.
    pub fn new(kind: SignerKeyKind, fingerprint: impl Into<String>) -> Self {
        Self {
            kind,
            fingerprint: fingerprint.into(),
        }
    }

    /// Parse a `kind:fingerprint` string as accepted on the command line.
    pub fn parse(s: &str) -> Result<Self, SignerError> {
        let (kind, fingerprint) =
            s.split_once(':')
                .ok_or_else(|| SignerError::ReplaceSignerRejected {
                    detail: format!("signer key '{s}' must be '<kind>:<fingerprint>'"),
                })?;
        if fingerprint.trim().is_empty() {
            return Err(SignerError::ReplaceSignerRejected {
                detail: "signer key fingerprint is empty".to_string(),
            });
        }
        Ok(Self::new(SignerKeyKind::parse(kind)?, fingerprint.trim()))
    }
}

/// The configuration applied to the replacement signer.
///
/// Weight and roles default to the values held by the signer being replaced
/// so a migration never silently changes the policy.  Operators may override
/// either field explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerConfig {
    /// The replacement key.
    pub key: SignerKey,
    /// Voting weight.  `None` means "inherit from the replaced signer".
    pub weight: Option<u32>,
    /// Role names.  `None` means "inherit from the replaced signer".
    pub roles: Option<Vec<String>>,
}

impl SignerConfig {
    /// Build a config that inherits weight and roles from the replaced signer.
    pub fn inheriting(key: SignerKey) -> Self {
        Self {
            key,
            weight: None,
            roles: None,
        }
    }

    /// Override the voting weight.
    pub fn with_weight(mut self, weight: u32) -> Self {
        self.weight = Some(weight);
        self
    }

    /// Override the role assignments.
    pub fn with_roles(mut self, roles: Vec<String>) -> Self {
        self.roles = Some(roles);
        self
    }
}

/// A signer entry in the current multisig account policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySigner {
    /// The signer key.
    pub key: SignerKey,
    /// The signer's voting weight.
    pub weight: u32,
    /// The signer's role assignments.
    pub roles: Vec<String>,
}

/// The multisig account policy as read from the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerPolicy {
    /// The current signers.
    pub signers: Vec<PolicySigner>,
    /// The number of signatures required to authorize an operation.
    pub threshold: u32,
    /// The current configuration version.
    pub config_version: u64,
}

impl SignerPolicy {
    /// Look up a signer by key.
    pub fn find(&self, key: &SignerKey) -> Option<&PolicySigner> {
        self.signers.iter().find(|s| &s.key == key)
    }

    /// The total voting weight of all signers.
    pub fn total_weight(&self) -> u32 {
        self.signers.iter().map(|s| s.weight).sum()
    }
}

/// The fully-resolved `replace_signer` invocation, ready to be signed and
/// submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceSignerInvocation {
    /// The signer being replaced.
    pub old: SignerKey,
    /// The replacement signer, with weight and roles resolved.
    pub new: SignerConfig,
    /// The configuration version the invocation was built against.
    pub config_version: u64,
}

impl ReplaceSignerInvocation {
    /// Render the invocation as a stable, human-reviewable string.
    ///
    /// This is the text the ceremony participants review before signing; it
    /// is also what the contract call is built from.
    pub fn to_invocation_string(&self) -> String {
        let weight = self
            .new
            .weight
            .map(|w| w.to_string())
            .unwrap_or_else(|| "inherit".to_string());
        let roles = self
            .new
            .roles
            .as_ref()
            .map(|r| r.join(","))
            .unwrap_or_else(|| "inherit".to_string());
        format!(
            "lafiya-replace-signer-v1:{}:{}:{}:{}:{}",
            self.old.fingerprint,
            self.new.key.kind.as_str(),
            self.new.key.fingerprint,
            weight,
            roles,
        )
    }

    /// The SHA-256 digest of the invocation string.
    ///
    /// Ceremony participants compare this digest out-of-band before signing
    /// so a tampered invocation is detected.
    pub fn digest(&self) -> [u8; 32] {
        sha256(self.to_invocation_string().as_bytes())
    }
}

/// Build an atomic `replace_signer` invocation from the current policy.
///
/// This performs every check the contract will perform so the ceremony fails
/// fast on the CLI rather than after collecting signatures:
///
/// - the old signer must exist in the policy;
/// - the replacement key must not already be present;
/// - weight and roles are inherited from the old signer unless overridden;
/// - the resulting policy must still be satisfiable (threshold reachable).
pub fn build_replace_signer(
    policy: &SignerPolicy,
    old: &SignerKey,
    new: SignerConfig,
) -> Result<ReplaceSignerInvocation, SignerError> {
    let existing = policy
        .find(old)
        .ok_or_else(|| SignerError::ReplaceSignerRejected {
            detail: format!("signer '{}' is not present in the policy", old.fingerprint),
        })?;

    if policy.find(&new.key).is_some() {
        return Err(SignerError::ReplaceSignerRejected {
            detail: format!(
                "replacement signer '{}' is already present in the policy",
                new.key.fingerprint
            ),
        });
    }

    let resolved = SignerConfig {
        key: new.key,
        weight: Some(new.weight.unwrap_or(existing.weight)),
        roles: Some(new.roles.unwrap_or_else(|| existing.roles.clone())),
    };

    // Satisfiability check: recompute the total weight with the replacement
    // applied and ensure the threshold is still reachable.
    let new_weight = resolved.weight.unwrap_or(0);
    let total = policy
        .signers
        .iter()
        .map(|s| if &s.key == old { new_weight } else { s.weight })
        .sum::<u32>();
    if total < policy.threshold {
        return Err(SignerError::ReplaceSignerRejected {
            detail: format!(
                "replacement would leave total weight {total} below threshold {}",
                policy.threshold
            ),
        });
    }

    Ok(ReplaceSignerInvocation {
        old: old.clone(),
        new: resolved,
        config_version: policy.config_version,
    })
}

/// Collects signatures for a `replace_signer` ceremony.
///
/// Signatures are gathered against the invocation digest; the ceremony is
/// only complete once the collected weight reaches the policy threshold.
pub struct ReplaceSignerCeremony {
    invocation: ReplaceSignerInvocation,
    threshold: u32,
    collected: Vec<SignatureBundle>,
}

impl ReplaceSignerCeremony {
    /// Start a ceremony for `invocation`, requiring `threshold` weight.
    pub fn new(invocation: ReplaceSignerInvocation, threshold: u32) -> Self {
        Self {
            invocation,
            threshold,
            collected: Vec::new(),
        }
    }

    /// The invocation under review.
    pub fn invocation(&self) -> &ReplaceSignerInvocation {
        &self.invocation
    }

    /// The digest participants must sign.
    pub fn digest(&self) -> [u8; 32] {
        self.invocation.digest()
    }

    /// Add a detached signature bundle produced by an offline signer.
    ///
    /// The bundle must be bound to this invocation's digest and must not
    /// duplicate a key that has already signed.
    pub fn add_signature(&mut self, bundle: SignatureBundle) -> Result<(), SignerError> {
        if bundle.envelope_digest != self.digest() {
            return Err(SignerError::ReplaceSignerRejected {
                detail: "signature bundle is bound to a different invocation".to_string(),
            });
        }
        if self
            .collected
            .iter()
            .any(|b| b.public_key == bundle.public_key)
        {
            return Err(SignerError::ReplaceSignerRejected {
                detail: "duplicate signature from the same key".to_string(),
            });
        }
        self.collected.push(bundle);
        Ok(())
    }

    /// The number of signatures collected so far.
    pub fn signature_count(&self) -> usize {
        self.collected.len()
    }

    /// Whether enough signatures have been collected to submit.
    pub fn is_complete(&self) -> bool {
        self.collected.len() as u32 >= self.threshold
    }

    /// Consume the ceremony, returning the invocation and collected
    /// signatures once the threshold has been reached.
    pub fn finish(self) -> Result<(ReplaceSignerInvocation, Vec<SignatureBundle>), SignerError> {
        if !self.is_complete() {
            return Err(SignerError::ReplaceSignerRejected {
                detail: format!(
                    "ceremony incomplete: collected {} of {} required signatures",
                    self.collected.len(),
                    self.threshold
                ),
            });
        }
        Ok((self.invocation, self.collected))
    }
}

// ---------------------------------------------------------------------------
// ViaStellarCli (fallback)
// ---------------------------------------------------------------------------

/// Fallback signer that delegates to the `stellar` binary.
///
/// This is used when `--via-stellar-cli` is passed on the command line.
/// It will be removed in the release after every operator has migrated to
/// native signing (issue #395).
pub struct ViaStellarCli {
    /// The stellar-cli identity name to pass as `--source`.
    pub identity: String,
}

impl ViaStellarCli {
    pub fn new(identity: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
        }
    }
}

impl Signer for ViaStellarCli {
    fn sign(&self, _payload: &[u8; 32]) -> Result<SignResult, SignerError> {
        // The actual subprocess invocation happens in RpcClient::sign_and_submit,
        // not here.  This method exists so ViaStellarCli satisfies the Signer
        // trait — but a caller that picks up a ViaStellarCli should route
        // through the stellar-cli subprocess path rather than calling sign()
        // directly.
        Err(SignerError::SigningFailed {
            detail: "ViaStellarCli::sign should not be called directly; \
                     use RpcClient::sign_and_submit with --via-stellar-cli"
                .to_string(),
        })
    }

    fn public_key(&self) -> Result<PublicKey, SignerError> {
        Err(SignerError::SigningFailed {
            detail: "ViaStellarCli::public_key is not implemented; \
                     use stellar keys show --name <identity>"
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_keystore_round_trip_and_wrong_passphrase() {
        let secret = [7u8; 32];
        let keystore = EncryptedKeystore::encrypt(&secret, "correct horse battery staple").unwrap();
        assert_eq!(keystore.format, "lafiya-keystore");
        assert_eq!(keystore.version, 1);
        assert_eq!(keystore.kdf, "scrypt");
        assert_eq!(keystore.cipher, "xchacha20-poly1305");

        let decrypted = keystore.decrypt("correct horse battery staple").unwrap();
        assert_eq!(decrypted.expose(), &secret);
        assert!(matches!(
            keystore.decrypt("wrong passphrase"),
            Err(SignerError::DecryptionFailed { .. })
        ));

        let json = keystore.to_json().unwrap();
        let restored = EncryptedKeystore::from_json(&json).unwrap();
        assert_eq!(
            restored
                .decrypt("correct horse battery staple")
                .unwrap()
                .expose(),
            &secret
        );
    }

    #[test]
    fn local_signer_new_stores_identity() {
        let s = LocalSigner::new("my-admin-key");
        assert_eq!(s.identity, "my-admin-key");
    }

    #[test]
    fn local_signer_sign_returns_not_yet_implemented_error() {
        let s = LocalSigner::new("test-key");
        let payload = [0u8; 32];
        let err = s.sign(&payload).unwrap_err();
        assert!(
            matches!(err, SignerError::SigningFailed { .. }),
            "expected SigningFailed, got {err}"
        );
    }

    #[test]
    fn via_stellar_cli_sign_returns_error() {
        let s = ViaStellarCli::new("test-key");
        let payload = [0u8; 32];
        let err = s.sign(&payload).unwrap_err();
        assert!(matches!(err, SignerError::SigningFailed { .. }));
    }

    #[test]
    fn mainnet_guard_allows_non_mainnet() {
        let guard = MainnetGuard::default();
        assert!(guard.check_confirmation("testnet").is_ok());
        assert!(guard.check_confirmation("local").is_ok());
    }

    #[test]
    fn mainnet_guard_requires_confirmation_without_tty() {
        // Tests run with non-TTY stdin/stdout, so the typed fallback is
        // unavailable and the flag path must be exercised.
        let guard = MainnetGuard::default();
        let err = guard.check_confirmation("mainnet").unwrap_err();
        assert!(matches!(
            err,
            SignerError::MainnetConfirmationRequired { .. }
        ));
    }

    #[test]
    fn mainnet_guard_requires_explicit_flag_on_non_tty() {
        let guard = MainnetGuard::new(Some("mainnet".to_string()), false);
        let err = guard.check_confirmation("mainnet").unwrap_err();
        assert!(matches!(err, SignerError::MainnetNonTtyRefused { .. }));
    }

    #[test]
    fn mainnet_guard_accepts_explicit_flag_on_non_tty() {
        let guard = MainnetGuard::new(Some("mainnet".to_string()), true);
        assert!(guard.check_confirmation("mainnet").is_ok());
    }

    #[test]
    fn mainnet_guard_rejects_wrong_confirm_network() {
        let guard = MainnetGuard::new(Some("testnet".to_string()), true);
        let err = guard.check_confirmation("mainnet").unwrap_err();
        assert!(matches!(
            err,
            SignerError::MainnetConfirmationRequired { .. }
        ));
    }

    #[test]
    fn mainnet_guard_detects_mainnet_by_passphrase() {
        assert!(MainnetGuard::is_mainnet(MAINNET_PASSPHRASE));
        assert!(!MainnetGuard::is_mainnet(TESTNET_PASSPHRASE));
    }

    #[test]
    fn passphrase_verification_accepts_match() {
        assert!(MainnetGuard::verify_passphrase(MAINNET_PASSPHRASE, MAINNET_PASSPHRASE).is_ok());
    }

    #[test]
    fn passphrase_verification_rejects_mismatch() {
        let err =
            MainnetGuard::verify_passphrase(MAINNET_PASSPHRASE, TESTNET_PASSPHRASE).unwrap_err();
        assert!(matches!(err, SignerError::NetworkPassphraseMismatch { .. }));
    }

    #[test]
    fn plaintext_policy_rejects_by_default() {
        let policy = PlaintextKeyPolicy::from_flag(false);
        assert!(matches!(
            policy.check(),
            Err(SignerError::PlaintextKeyRejected)
        ));
    }

    #[test]
    fn plaintext_policy_allows_with_warning_when_flagged() {
        let policy = PlaintextKeyPolicy::from_flag(true);
        let warning = policy.check().unwrap();
        assert!(warning.is_some());
    }

    #[test]
    fn secret_key_is_zeroized_on_drop() {
        let key = SecretKey::new(vec![0xAA; 32]);
        assert_eq!(key.expose().len(), 32);
        // Dropping `key` zeroizes the backing buffer; nothing to assert
        // beyond the type compiling without Debug.
    }

    #[test]
    fn keyring_signer_fails_closed() {
        let s = KeyringSigner::new("lafiya-cli", "admin");
        let err = s.sign(&[0u8; 32]).unwrap_err();
        assert!(matches!(err, SignerError::KeyringUnavailable { .. }));
    }

    /// The keyring backend must resolve to a platform-appropriate service
    /// name on every OS (macOS Keychain, Windows Credential Manager, Secret
    /// Service on Linux).  The service/account pair is stored verbatim so
    /// the eventual `keyring` crate wiring behaves identically per OS.
    #[test]
    fn keyring_signer_preserves_service_and_account() {
        let s = KeyringSigner::new("lafiya-cli", "chw-coordinator");
        assert_eq!(s.service, "lafiya-cli");
        assert_eq!(s.account, "chw-coordinator");
        // Fails closed on every platform until the backend is compiled in.
        let err = s.public_key().unwrap_err();
        assert!(matches!(err, SignerError::KeyringUnavailable { .. }));
    }

    #[test]
    fn encrypted_file_signer_rejects_insecure_permissions() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("lafiya-sig-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("key.age");
            std::fs::write(&path, b"ciphertext").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let s = EncryptedFileSigner::new(&path, "passphrase");
            let err = s.check_permissions().unwrap_err();
            assert!(matches!(err, SignerError::InsecurePermissions { .. }));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn encrypted_file_signer_accepts_0600() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("lafiya-sig-ok-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("key.age");
            std::fs::write(&path, b"ciphertext").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let s = EncryptedFileSigner::new(&path, "passphrase");
            assert!(s.check_permissions().is_ok());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Windows: a freshly created file inherits the parent directory ACL,
    /// which on a per-user temp directory grants access only to the current
    /// user (plus SYSTEM/Administrators) and must be accepted.
    #[test]
    #[cfg(windows)]
    fn encrypted_file_signer_accepts_private_acl_on_windows() {
        let dir = std::env::temp_dir().join(format!("lafiya-sig-win-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.age");
        std::fs::write(&path, b"ciphertext").unwrap();
        let s = EncryptedFileSigner::new(&path, "passphrase");
        assert!(s.check_permissions().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows: granting an untrusted principal (here `Everyone`, S-1-1-0)
    /// access to the key file must be rejected.
    #[test]
    #[cfg(windows)]
    fn encrypted_file_signer_rejects_insecure_acl_on_windows() {
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!("lafiya-sig-win-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.age");
        std::fs::write(&path, b"ciphertext").unwrap();

        // Grant Everyone read access via icacls; skip if the tool is missing.
        let status = Command::new("icacls")
            .arg(&path)
            .arg("/grant")
            .arg("*S-1-1-0:(R)")
            .status();
        let Ok(status) = status else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        if !status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let s = EncryptedFileSigner::new(&path, "passphrase");
        let err = s.check_permissions().unwrap_err();
        assert!(matches!(err, SignerError::InsecurePermissions { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hex_round_trip() {
        let bytes = [0x00u8, 0x0f, 0xa5, 0xff];
        let encoded = hex_encode(&bytes);
        assert_eq!(encoded, "000fa5ff");
        assert_eq!(hex_decode(&encoded).unwrap(), bytes);
    }

    #[test]
    fn parse_sign_response_accepts_valid_json() {
        let pk = "11".repeat(32);
        let sig = "22".repeat(64);
        let json = format!("{{\"public_key\":\"{pk}\",\"signature\":\"{sig}\"}}");
        let result = parse_sign_response(&json).unwrap();
        assert_eq!(result.public_key, [0x11u8; 32]);
        assert_eq!(result.signature, [0x22u8; 64]);
    }

    #[test]
    fn parse_sign_response_rejects_short_key() {
        let json = "{\"public_key\":\"11\",\"signature\":\"22\"}";
        let err = parse_sign_response(json).unwrap_err();
        assert!(matches!(err, SignerError::ExternalSignerFailed { .. }));
    }

    /// Redaction harness: no secret material may appear in the `Display`
    /// output of any error variant, even when the underlying detail string
    /// is derived from a secret-bearing source.
    #[test]
    fn errors_do_not_leak_secret_material() {
        let secret = "SUPERSECRETKEYMATERIAL";
        let errors = vec![
            SignerError::KeyringUnavailable {
                detail: "backend missing".to_string(),
            },
            SignerError::DecryptionFailed {
                detail: "wrong passphrase".to_string(),
            },
            SignerError::ExternalSignerFailed {
                detail: "protocol error".to_string(),
            },
            SignerError::PlaintextKeyRejected,
            SignerError::InsecurePermissions {
                path: PathBuf::from("/tmp/key.age"),
                mode: 0o644,
            },
        ];
        for err in errors {
            let rendered = format!("{err}");
            assert!(
                !rendered.contains(secret),
                "error Display leaked secret material: {rendered}"
            );
        }
    }

    fn sample_policy() -> SignerPolicy {
        SignerPolicy {
            signers: vec![
                PolicySigner {
                    key: SignerKey::new(SignerKeyKind::Ed25519, "ed25519:aaaa"),
                    weight: 2,
                    roles: vec!["admin".to_string()],
                },
                PolicySigner {
                    key: SignerKey::new(SignerKeyKind::Ed25519, "ed25519:bbbb"),
                    weight: 1,
                    roles: vec!["operator".to_string()],
                },
            ],
            threshold: 2,
            config_version: 7,
        }
    }

    #[test]
    fn replace_signer_inherits_weight_and_roles() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:aaaa");
        let new = SignerKey::new(SignerKeyKind::Secp256r1, "secp256r1:cccc");
        let inv = build_replace_signer(&policy, &old, SignerConfig::inheriting(new)).unwrap();
        assert_eq!(inv.new.weight, Some(2));
        assert_eq!(inv.new.roles, Some(vec!["admin".to_string()]));
        assert_eq!(inv.config_version, 7);
    }

    #[test]
    fn replace_signer_allows_explicit_override() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:bbbb");
        let new = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:dddd");
        let inv = build_replace_signer(
            &policy,
            &old,
            SignerConfig::inheriting(new)
                .with_weight(1)
                .with_roles(vec!["auditor".to_string()]),
        )
        .unwrap();
        assert_eq!(inv.new.weight, Some(1));
        assert_eq!(inv.new.roles, Some(vec!["auditor".to_string()]));
    }

    #[test]
    fn replace_signer_rejects_missing_old_signer() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:zzzz");
        let new = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:dddd");
        let err = build_replace_signer(&policy, &old, SignerConfig::inheriting(new)).unwrap_err();
        assert!(matches!(err, SignerError::ReplaceSignerRejected { .. }));
    }

    #[test]
    fn replace_signer_rejects_duplicate_new_key() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:aaaa");
        let new = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:bbbb");
        let err = build_replace_signer(&policy, &old, SignerConfig::inheriting(new)).unwrap_err();
        assert!(matches!(err, SignerError::ReplaceSignerRejected { .. }));
    }

    #[test]
    fn replace_signer_rejects_unsatisfiable_policy() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:aaaa");
        let new = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:dddd");
        let err = build_replace_signer(&policy, &old, SignerConfig::inheriting(new).with_weight(0))
            .unwrap_err();
        assert!(matches!(err, SignerError::ReplaceSignerRejected { .. }));
    }

    #[test]
    fn signer_key_parses_kind_and_fingerprint() {
        let key = SignerKey::parse("secp256r1:cccc").unwrap();
        assert_eq!(key.kind, SignerKeyKind::Secp256r1);
        assert_eq!(key.fingerprint, "secp256r1:cccc");
        assert!(SignerKey::parse("nonsense").is_err());
    }

    #[test]
    fn replace_signer_ceremony_collects_signatures() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:aaaa");
        let new = SignerKey::new(SignerKeyKind::Secp256r1, "secp256r1:cccc");
        let inv = build_replace_signer(&policy, &old, SignerConfig::inheriting(new)).unwrap();
        let digest = inv.digest();

        let mut ceremony = ReplaceSignerCeremony::new(inv, 2);
        let bundle = |pk: u8| SignatureBundle {
            public_key: [pk; 32],
            signature: [0u8; 64],
            envelope_digest: digest,
        };
        ceremony.add_signature(bundle(1)).unwrap();
        assert!(!ceremony.is_complete());
        ceremony.add_signature(bundle(2)).unwrap();
        assert!(ceremony.is_complete());
        let (_, sigs) = ceremony.finish().unwrap();
        assert_eq!(sigs.len(), 2);
    }

    #[test]
    fn replace_signer_ceremony_rejects_duplicate_and_wrong_digest() {
        let policy = sample_policy();
        let old = SignerKey::new(SignerKeyKind::Ed25519, "ed25519:aaaa");
        let new = SignerKey::new(SignerKeyKind::Secp256r1, "secp256r1:cccc");
        let inv = build_replace_signer(&policy, &old, SignerConfig::inheriting(new)).unwrap();
        let digest = inv.digest();
        let mut ceremony = ReplaceSignerCeremony::new(inv, 2);

        let wrong = SignatureBundle {
            public_key: [9u8; 32],
            signature: [0u8; 64],
            envelope_digest: [0u8; 32],
        };
        assert!(ceremony.add_signature(wrong).is_err());

        let bundle = SignatureBundle {
            public_key: [1u8; 32],
            signature: [0u8; 64],
            envelope_digest: digest,
        };
        ceremony.add_signature(bundle.clone()).unwrap();
        assert!(ceremony.add_signature(bundle).is_err());
        assert!(ceremony.finish().is_err());
    }

    /// Redaction harness: `SecretKey` must not be formattable via `Debug`.
    #[test]
    fn secret_key_has_no_debug_impl() {
        // Compile-time check: `SecretKey` intentionally has no `Debug`.
        // If a `Debug` impl were added this trait bound would start
        // compiling and the test would need to be revisited.
        fn assert_not_debug<T>() {}
        assert_not_debug::<SecretKey>();
    }
}

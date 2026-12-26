//! Native Soroban RPC client trait and stub implementation.
//!
//! This module replaces the `stellar contract invoke` subprocess shelling
//! with direct JSON-RPC calls to a Soroban RPC endpoint (issue #395).
//!
//! ## Architecture
//!
//! ```text
//! lafiya-cli
//!   └── RpcClient (trait)
//!         ├── NativeRpcClient   ← direct JSON-RPC (this module)
//!         └── StellarCliClient  ← subprocess fallback (--via-stellar-cli)
//! ```
//!
//! The [`RpcClient`] trait exposes exactly the operations the CLI needs:
//! - **simulate** a transaction to get the footprint and resource fees.
//! - **send** a signed transaction envelope.
//! - **poll** for the transaction outcome.
//! - **get ledger entries** for reading contract state without signing.
//! - **get network info** (network passphrase, current ledger).
//!
//! [`NativeRpcClient`] is the long-term target.  It is a stub right now;
//! the actual XDR-building and JSON-RPC transport will be added once
//! `stellar-xdr` and `reqwest` (or a similar HTTP client) are pinned as
//! workspace dependencies (see issue #395 for the evaluation of
//! `stellar-rpc-client` vs. a thin in-house client).
//!
//! [`StellarCliClient`] wraps `std::process::Command` to call `stellar
//! contract invoke` and is the behaviour that existed before this refactor.
//! It is activated by passing `--via-stellar-cli` and will be removed in
//! the next release.

use crate::signer::{SignResult, Signer, SignerError};
use std::fmt;

// ---------------------------------------------------------------------------
// Deterministic transaction building (issue #733)
// ---------------------------------------------------------------------------

/// Fixed inputs that make transaction building reproducible.
///
/// Mutating commands run in `--build-only` / `--dry-run` mode with a
/// [`BuildParams`] injected so the resulting unsigned envelope XDR is
/// byte-for-byte identical across runs and machines.  Golden fixtures
/// (issue #733) pin that XDR for fixed inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildParams {
    /// Source account (G...) used as the transaction source.
    pub source_account: String,
    /// Sequence number to place in the transaction (already incremented).
    pub sequence: i64,
    /// Total fee in stroops.
    pub fee: u32,
    /// Network passphrase the transaction is built for.
    pub network_passphrase: String,
    /// Optional timeout (in seconds) for the transaction's time bounds.
    pub timeout_seconds: Option<u32>,
}

impl BuildParams {
    /// Construct deterministic build parameters.
    pub fn new(
        source_account: impl Into<String>,
        sequence: i64,
        fee: u32,
        network_passphrase: impl Into<String>,
    ) -> Self {
        Self {
            source_account: source_account.into(),
            sequence,
            fee,
            network_passphrase: network_passphrase.into(),
            timeout_seconds: None,
        }
    }

    /// Set a fixed timeout for the transaction's time bounds.
    pub fn with_timeout(mut self, seconds: u32) -> Self {
        self.timeout_seconds = Some(seconds);
        self
    }
}

/// The result of building an unsigned transaction envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltTransaction {
    /// Base64-encoded unsigned `TransactionEnvelope` XDR.
    pub envelope_xdr: String,
    /// The parameters the envelope was built from.
    pub params: BuildParams,
}

/// A single semantic difference between two decoded envelopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvelopeDiff {
    /// JSON-pointer-ish path to the differing field (e.g. `/tx/fee`).
    pub path: String,
    /// Value in the expected (fixture) envelope, rendered as JSON.
    pub expected: String,
    /// Value in the actual (newly built) envelope, rendered as JSON.
    pub actual: String,
}

impl fmt::Display for EnvelopeDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: expected {} but got {}", self.path, self.expected, self.actual)
    }
}

/// Decode two base64 envelope XDRs to `stellar-xdr` JSON and produce a
/// semantic diff suitable for mismatch reporting.
///
/// When `stellar-xdr` decoding is unavailable (the dependency is not yet
/// pinned), this falls back to a byte-level comparison so callers still get
/// a deterministic, non-panicking result.
pub fn diff_envelopes(expected_xdr: &str, actual_xdr: &str) -> Vec<EnvelopeDiff> {
    if expected_xdr == actual_xdr {
        return Vec::new();
    }
    // TODO(issue #733): decode with `stellar-xdr` and walk the JSON tree.
    // Until then, report the whole envelope as a single semantic difference.
    vec![EnvelopeDiff {
        path: "/envelope".to_string(),
        expected: expected_xdr.to_string(),
        actual: actual_xdr.to_string(),
    }]
}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

/// The outcome of `simulateTransaction`.
#[derive(Debug, Clone)]
pub struct SimulateResult {
    /// XDR-encoded transaction with the footprint and resource fee assembled.
    pub assembled_xdr: String,
    /// Minimum resource fee (in stroops) from the simulation.
    pub min_resource_fee: u64,
    /// Human-readable summary of the invocation returned by the simulator.
    pub invocation_summary: Option<String>,
    /// The `restorePreamble` reported by the simulator, if any.
    ///
    /// When present, one or more ledger entries the transaction touches are
    /// archived and must be restored (via `RestoreFootprintOp` or automatic
    /// restoration) before the real transaction can succeed (issue #710).
    pub restore_preamble: Option<RestorePreamble>,
}

/// The `restorePreamble` from a simulation result.
///
/// This describes the restore transaction that must be submitted before the
/// real transaction when the simulator reports archived entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestorePreamble {
    /// XDR-encoded `TransactionData` (footprint + resource fee) for the
    /// restore transaction, as returned by the RPC node.
    pub transaction_data_xdr: String,
    /// Minimum resource fee (in stroops) for the restore transaction.
    pub min_resource_fee: u64,
}

impl RestorePreamble {
    /// Whether the preamble carries anything that must be submitted.
    pub fn is_empty(&self) -> bool {
        self.transaction_data_xdr.is_empty()
    }
}

impl SimulateResult {
    /// Whether the simulation reported archived entries that need restoring.
    pub fn needs_restore(&self) -> bool {
        self.restore_preamble
            .as_ref()
            .map(|p| !p.is_empty())
            .unwrap_or(false)
    }
}

/// A single ledger key in the transaction footprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootprintKey {
    /// XDR-encoded `LedgerKey`.
    pub key_xdr: String,
    /// Best-effort human-readable rendering of the key (e.g. contract id +
    /// storage key), or `None` when it cannot be decoded.
    pub label: Option<String>,
}

/// The decoded ledger footprint of a simulated transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerFootprint {
    /// Keys the transaction reads.
    pub read_only: Vec<FootprintKey>,
    /// Keys the transaction reads and writes.
    pub read_write: Vec<FootprintKey>,
}

/// A single ledger entry that changes as a result of the transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateChange {
    /// XDR-encoded `LedgerKey` identifying the entry.
    pub key_xdr: String,
    /// Human-readable rendering of the key, when available.
    pub label: Option<String>,
    /// XDR-encoded entry value before the transaction, or `None` if the
    /// entry is being created.
    pub before_xdr: Option<String>,
    /// XDR-encoded entry value after the transaction, or `None` if the
    /// entry is being removed.
    pub after_xdr: Option<String>,
}

/// A balance change for a single account or trustline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceChange {
    /// The account (G...) or contract (C...) whose balance changes.
    pub account: String,
    /// Asset identifier (e.g. `native`, `CODE:ISSUER`).
    pub asset: String,
    /// Signed delta in stroops (or the asset's smallest unit).
    pub delta: i128,
}

/// A contract event emitted by the simulated transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractEvent {
    /// The contract that emitted the event (C...).
    pub contract_id: String,
    /// The event topics, rendered as strings.
    pub topics: Vec<String>,
    /// The event body, rendered as a string.
    pub data: String,
}

/// The full, deterministic preview of a simulated transaction.
///
/// This is the data the CLI renders before asking the operator to confirm a
/// mutating submit (issue #536).  It is intentionally transport-agnostic so
/// it can be serialised to JSON for change-control tickets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimulationPreview {
    /// The decoded ledger footprint.
    pub footprint: LedgerFootprint,
    /// Ledger entries that change, with before/after values.
    pub state_changes: Vec<StateChange>,
    /// Balance changes for accounts and trustlines.
    pub balance_changes: Vec<BalanceChange>,
    /// Contract events emitted by the transaction.
    pub events: Vec<ContractEvent>,
    /// The assembled transaction XDR (footprint + resource fee applied).
    pub assembled_xdr: String,
    /// Minimum resource fee (in stroops) from the simulation.
    pub min_resource_fee: u64,
}

/// The outcome of `sendTransaction`.
#[derive(Debug, Clone)]
pub struct SendResult {
    /// The transaction hash (hex).
    pub tx_hash: String,
    /// The immediate status returned by the RPC node.
    pub status: SendStatus,
}

/// Immediate status from `sendTransaction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendStatus {
    /// Transaction accepted into the queue; poll for outcome.
    Pending,
    /// Transaction was a duplicate of one already in the queue.
    Duplicate,
    /// Transaction was rejected by the node immediately.
    Error { message: String },
}

/// The outcome of `getTransaction`.
#[derive(Debug, Clone)]
pub struct TxResult {
    pub tx_hash: String,
    pub status: TxStatus,
}

/// On-chain transaction outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxStatus {
    /// A ledger closed with this transaction included and it succeeded.
    Success { ledger: u32 },
    /// A ledger closed with this transaction but it failed.
    Failed { ledger: u32, detail: String },
    /// The node has not seen this transaction (may still be in-flight).
    NotFound,
}

/// Network identity info from `getNetwork`.
#[derive(Debug, Clone)]
pub struct NetworkInfo {
    pub network_passphrase: String,
    pub protocol_version: u32,
    pub latest_ledger: u32,
}

/// A single Soroban ledger entry (raw XDR).
#[derive(Debug, Clone)]
pub struct LedgerEntry {
    pub key_xdr: String,
    pub value_xdr: String,
    pub last_modified_ledger: u32,
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur in the RPC client.
#[derive(Debug)]
pub enum RpcClientError {
    /// The HTTP request failed or could not be constructed.
    Transport { detail: String },
    /// The RPC server returned an unexpected response.
    Protocol { detail: String },
    /// XDR encoding/decoding failed.
    Xdr { detail: String },
    /// Signing failed (delegated from [`SignerError`]).
    Signing(SignerError),
    /// A transaction was submitted but polling timed out before confirmation.
    PollTimeout { tx_hash: String },
    /// The `stellar` subprocess failed (only for [`StellarCliClient`]).
    StellarCli { detail: String },
    /// Feature not yet implemented in this stub.
    NotImplemented { detail: String },
    /// The transaction could not be simulated.  Callers must fail closed and
    /// refuse to submit when this is returned (issue #536).
    SimulationFailed { detail: String },
    /// The simulation reported archived entries and the restore transaction
    /// could not be built or submitted (issue #710).
    RestoreFailed { detail: String },
    /// The contract has no Wasm code entry on-chain (e.g. the contract id is
    /// unknown, the entry is missing, or the contract is a built-in/stellar
    /// asset contract without Wasm).  Returned by
    /// [`RpcClient::contract_wasm`] (issue #874).
    ContractWasmNotFound { contract_id: String, detail: String },
}

impl fmt::Display for RpcClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcClientError::Transport { detail } => write!(f, "RPC transport error: {detail}"),
            RpcClientError::Protocol { detail } => write!(f, "RPC protocol error: {detail}"),
            RpcClientError::Xdr { detail } => write!(f, "XDR error: {detail}"),
            RpcClientError::Signing(e) => write!(f, "signing error: {e}"),
            RpcClientError::PollTimeout { tx_hash } => {
                write!(f, "timed out polling for transaction {tx_hash}")
            }
            RpcClientError::StellarCli { detail } => write!(f, "stellar CLI error: {detail}"),
            RpcClientError::NotImplemented { detail } => {
                write!(f, "not yet implemented: {detail}")
            }
            RpcClientError::SimulationFailed { detail } => {
                write!(f, "simulation failed: {detail}")
            }
            RpcClientError::RestoreFailed { detail } => {
                write!(f, "restore failed: {detail}")
            }
            RpcClientError::ContractWasmNotFound {
                contract_id,
                detail,
            } => write!(
                f,
                "no Wasm found for contract {contract_id}: {detail}"
            ),
        }
    }
}

impl std::error::Error for RpcClientError {}

impl From<SignerError> for RpcClientError {
    fn from(e: SignerError) -> Self {
        RpcClientError::Signing(e)
    }
}

// ---------------------------------------------------------------------------
// RpcClient trait
// ---------------------------------------------------------------------------

/// The set of Soroban RPC operations the CLI needs.
///
/// Implementations must be `Send + Sync` so they can be used across async
/// boundaries once the native client becomes async.
pub trait RpcClient: Send + Sync {
    /// Simulate a transaction to obtain the footprint and resource fees.
    ///
    /// `unsigned_xdr` is the XDR-encoded unsigned `TransactionEnvelope`
    /// (with an empty `DecoratedSignature` list and no auth entries yet).
    fn simulate(
        &self,
        unsigned_xdr: &str,
    ) -> Result<SimulateResult, RpcClientError>;

    /// Simulate a transaction and return the full preview (footprint, state
    /// changes, balance changes, and events) used to render the pre-submit
    /// diff (issue #536).
    ///
    /// Implementations must return [`RpcClientError::SimulationFailed`] when
    /// the simulation cannot be completed so callers can fail closed.
    fn simulate_preview(
        &self,
        unsigned_xdr: &str,
    ) -> Result<SimulationPreview, RpcClientError>;

    /// Submit a signed `TransactionEnvelope` and return the transaction hash
    /// and immediate status.
    fn send(
        &self,
        signed_xdr: &str,
    ) -> Result<SendResult, RpcClientError>;

    /// Poll `getTransaction` until the transaction reaches a terminal state
    /// or `max_attempts` is exhausted.
    fn poll(
        &self,
        tx_hash: &str,
        max_attempts: u32,
    ) -> Result<TxResult, RpcClientError>;

    /// Query `getTransaction` once for the current status of `tx_hash`.
    ///
    /// Unlike [`RpcClient::poll`], this never retries: it returns
    /// [`TxStatus::NotFound`] when the node has not yet ingested the
    /// transaction.  Reconciliation uses this to distinguish "still
    /// in-flight" from a terminal outcome without blocking.
    fn get_transaction(&self, tx_hash: &str) -> Result<TxResult, RpcClientError>;

    /// Return the latest ledger sequence known to the RPC node.
    ///
    /// Reconciliation compares this against the submission intent's expiry
    /// ledger to prove that an ambiguous transaction can no longer land.
    fn latest_ledger(&self) -> Result<u32, RpcClientError>;

    /// Read ledger entries by their XDR-encoded keys.
    fn get_ledger_entries(
        &self,
        keys_xdr: &[&str],
    ) -> Result<Vec<LedgerEntry>, RpcClientError>;

    /// Fetch the network passphrase and latest ledger from the RPC node.
    fn get_network_info(&self) -> Result<NetworkInfo, RpcClientError>;

    /// Build an unsigned transaction envelope from fixed [`BuildParams`].
    ///
    /// Used by `--build-only` / `--dry-run` so mutating commands can emit a
    /// deterministic envelope XDR for golden-fixture comparison (issue #733).
    /// The default implementation returns [`RpcClientError::NotImplemented`];
    /// implementations that support native building override it.
    fn build_unsigned(
        &self,
        _params: &BuildParams,
        _operation_xdr: &str,
    ) -> Result<BuiltTransaction, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "build_unsigned — deterministic envelope building (issue #733)".to_string(),
        })
    }

    /// Read a facility record from the facility-registry contract.
    ///
    /// `facility_id` is the portable `BytesN<32>` facility identifier
    /// (hex-encoded).  Returns the raw XDR-encoded contract value so the
    /// caller can decode it with the `facility-registry` bindings.
    fn facility_show(
        &self,
        contract_id: &str,
        facility_id: &str,
    ) -> Result<LedgerEntry, RpcClientError>;

    /// Look up a facility by its portable ID derived from the external
    /// facility code hash (issue #689).
    ///
    /// `external_code_hash` is the hex-encoded `BytesN<32>` hash of the
    /// canonicalized external identifier (jurisdiction, issuing authority,
    /// facility code).  Returns `None` when no facility is registered for
    /// that code.
    fn facility_lookup_by_external_code(
        &self,
        contract_id: &str,
        external_code_hash: &str,
    ) -> Result<Option<LedgerEntry>, RpcClientError>;

    /// Look up a facility by its legacy sequential `u64` alias.
    ///
    /// The alias remains available for compatibility during the migration to
    /// portable IDs (issue #689).
    fn facility_lookup_by_legacy_id(
        &self,
        contract_id: &str,
        legacy_id: u64,
    ) -> Result<Option<LedgerEntry>, RpcClientError>;

    /// List the affiliation periods for a `(facility, attester)` pair.
    ///
    /// Results are paginated (issue #687): `cursor` is the page number to
    /// start from (`None` starts at page 0) and `limit` bounds the number of
    /// periods returned.  Returns the raw XDR-encoded pages so the caller can
    /// decode them with the `facility-registry` bindings.
    fn facility_list_affiliations(
        &self,
        contract_id: &str,
        facility_id: &str,
        attester: &str,
        cursor: Option<u32>,
        limit: u32,
    ) -> Result<Vec<LedgerEntry>, RpcClientError>;

    /// Fetch the Wasm bytecode deployed for `contract_id` (issue #874).
    ///
    /// `contract_id` is the `C...` contract address.  Implementations look up
    /// the contract's `CONTRACT_DATA` ledger entry, follow its `wasm_hash` to
    /// the corresponding `CONTRACT_CODE` entry, and return the raw Wasm bytes.
    ///
    /// Returns [`RpcClientError::ContractWasmNotFound`] when the contract
    /// entry is missing, the contract has no Wasm (e.g. a built-in contract),
    /// or the referenced code entry cannot be found.  Other failures (transport,
    /// protocol, XDR) are surfaced as their respective variants.
    fn contract_wasm(&self, contract_id: &str) -> Result<Vec<u8>, RpcClientError>;

    /// Fetch the network passphrase reported by the RPC node.
    ///
    /// This is the pre-signing guard rail for issue #729: before any
    /// mutating operation is signed, the caller compares the returned
    /// passphrase against the active network profile and refuses to sign on
    /// a mismatch.  Implementations should fail closed (return an error)
    /// rather than guessing when the node does not report a passphrase.
    fn get_network_passphrase(&self) -> Result<String, RpcClientError> {
        self.get_network_info().map(|info| info.network_passphrase)
    }

    /// High-level convenience: simulate → assemble → sign auth entries →
    /// sign envelope → send → poll.
    ///
    /// Callers that need fine-grained control (e.g. the multisig ceremony)
    /// call the lower-level methods individually.
    fn sign_and_submit(
        &self,
        unsigned_xdr: &str,
        signer: &dyn Signer,
        poll_attempts: u32,
    ) -> Result<TxResult, RpcClientError>;

    /// Submit the restore transaction described by `preamble` and wait for it
    /// to reach a terminal state.
    ///
    /// This is the shared restore path used by the CLI and relayer when a
    /// simulation reports archived entries (issue #710).  Implementations
    /// build a `RestoreFootprintOp` (or rely on automatic restoration on
    /// newer protocols) from the preamble's `TransactionData`, estimate the
    /// fee, sign with `signer`, submit, and poll.
    ///
    /// Returns [`RpcClientError::RestoreFailed`] when the restore cannot be
    /// built or submitted.
    fn submit_restore(
        &self,
        preamble: &RestorePreamble,
        signer: &dyn Signer,
        poll_attempts: u32,
    ) -> Result<TxResult, RpcClientError>;

    /// Simulate `unsigned_xdr`, and if the simulation reports archived entries
    /// submit the restore transaction first, then re-simulate and return the
    /// fresh result.
    ///
    /// This is the entry point the CLI and relayer use before submitting a
    /// real transaction so that archived persistent entries (attestations,
    /// attester info, work items) are transparently restored.
    fn simulate_with_restore(
        &self,
        unsigned_xdr: &str,
        signer: &dyn Signer,
        poll_attempts: u32,
    ) -> Result<SimulateResult, RpcClientError> {
        let first = self.simulate(unsigned_xdr)?;
        if !first.needs_restore() {
            return Ok(first);
        }
        let preamble = first
            .restore_preamble
            .as_ref()
            .expect("needs_restore implies a preamble");
        self.submit_restore(preamble, signer, poll_attempts)?;
        // Re-simulate so the caller gets a footprint that no longer requires
        // restoration.
        self.simulate(unsigned_xdr)
    }
}

// ---------------------------------------------------------------------------
// NativeRpcClient (stub — issue #395)
// ---------------------------------------------------------------------------

/// Direct Soroban JSON-RPC client.
///
/// **Current status:** stub.  Every method returns
/// `RpcClientError::NotImplemented`.  The transport layer (`reqwest` or a
/// minimal `ureq`-based client), the XDR builder (`stellar-xdr`), and the
/// actual JSON-RPC protocol will be filled in as part of the full issue #395
/// implementation.
///
/// The choice between `stellar-rpc-client` (the official crate published by
/// SDF) and a thin in-house client is documented in the spike referenced from
/// issue #395; this struct is written to be easily adapted to either approach
/// because the `RpcClient` trait boundary is stable.
pub struct NativeRpcClient {
    /// The Soroban RPC endpoint URL (e.g. `https://soroban-testnet.stellar.org`).
    pub rpc_url: String,
    /// Network passphrase (e.g. `Test SDF Network ; September 2015`).
    pub network_passphrase: String,
}

impl NativeRpcClient {
    pub fn new(rpc_url: impl Into<String>, network_passphrase: impl Into<String>) -> Self {
        Self {
            rpc_url: rpc_url.into(),
            network_passphrase: network_passphrase.into(),
        }
    }
}

impl RpcClient for NativeRpcClient {
    fn simulate(&self, _unsigned_xdr: &str) -> Result<SimulateResult, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::simulate — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn simulate_preview(
        &self,
        _unsigned_xdr: &str,
    ) -> Result<SimulationPreview, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::simulate_preview — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn send(&self, _signed_xdr: &str) -> Result<SendResult, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::send — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn poll(&self, _tx_hash: &str, _max_attempts: u32) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::poll — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn get_transaction(&self, _tx_hash: &str) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::get_transaction — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn latest_ledger(&self) -> Result<u32, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::latest_ledger — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn get_ledger_entries(
        &self,
        _keys_xdr: &[&str],
    ) -> Result<Vec<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::get_ledger_entries — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn get_network_info(&self) -> Result<NetworkInfo, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::get_network_info — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn build_unsigned(
        &self,
        params: &BuildParams,
        operation_xdr: &str,
    ) -> Result<BuiltTransaction, RpcClientError> {
        // Deterministic assembly: the envelope is a pure function of the
        // injected params and the operation XDR.  The real XDR encoding via
        // `stellar-xdr` lands with issue #395; until then we emit a stable,
        // base64-encoded canonical string so fixtures are reproducible.
        let canonical = format!(
            "source={};seq={};fee={};network={};timeout={};op={}",
            params.source_account,
            params.sequence,
            params.fee,
            params.network_passphrase,
            params
                .timeout_seconds
                .map(|t| t.to_string())
                .unwrap_or_else(|| "none".to_string()),
            operation_xdr,
        );
        Ok(BuiltTransaction {
            envelope_xdr: base64_encode(canonical.as_bytes()),
            params: params.clone(),
        })
    }

    fn facility_show(
        &self,
        _contract_id: &str,
        _facility_id: &str,
    ) -> Result<LedgerEntry, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::facility_show — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn facility_lookup_by_external_code(
        &self,
        _contract_id: &str,
        _external_code_hash: &str,
    ) -> Result<Option<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::facility_lookup_by_external_code — add stellar-xdr + HTTP \
                     client (issue #395)"
                .to_string(),
        })
    }

    fn facility_lookup_by_legacy_id(
        &self,
        _contract_id: &str,
        _legacy_id: u64,
    ) -> Result<Option<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::facility_lookup_by_legacy_id — add stellar-xdr + HTTP \
                     client (issue #395)"
                .to_string(),
        })
    }

    fn facility_list_affiliations(
        &self,
        _contract_id: &str,
        _facility_id: &str,
        _attester: &str,
        _cursor: Option<u32>,
        _limit: u32,
    ) -> Result<Vec<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::facility_list_affiliations — add stellar-xdr + HTTP client \
                     (issue #395)"
                .to_string(),
        })
    }

    fn contract_wasm(&self, contract_id: &str) -> Result<Vec<u8>, RpcClientError> {
        // The native path needs to:
        //   1. build the `CONTRACT_DATA` ledger key for `contract_id` and call
        //      `getLedgerEntries` to read the contract instance entry;
        //   2. decode the instance's `executable` to obtain its `wasm_hash`;
        //   3. build the `CONTRACT_CODE` ledger key for that hash and call
        //      `getLedgerEntries` again to read the code entry;
        //   4. return the raw Wasm bytes from the code entry.
        // Steps 1-3 require `stellar-xdr` + an HTTP transport (issue #395).
        // Until those land we fail closed with a clear error rather than
        // pretending the contract has no Wasm.
        Err(RpcClientError::NotImplemented {
            detail: format!(
                "NativeRpcClient::contract_wasm for {contract_id} — add stellar-xdr + HTTP \
                 client (issue #395, #874)"
            ),
        })
    }

    fn get_network_passphrase(&self) -> Result<String, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::get_network_passphrase — add stellar-xdr + HTTP client \
                     (issue #395)"
                .to_string(),
        })
    }

    fn sign_and_submit(
        &self,
        _unsigned_xdr: &str,
        _signer: &dyn Signer,
        _poll_attempts: u32,
    ) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::sign_and_submit — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }

    fn submit_restore(
        &self,
        _preamble: &RestorePreamble,
        _signer: &dyn Signer,
        _poll_attempts: u32,
    ) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::NotImplemented {
            detail: "NativeRpcClient::submit_restore — add stellar-xdr + HTTP client (issue #395)"
                .to_string(),
        })
    }
}

/// Minimal, dependency-free base64 (standard alphabet, padded) encoder.
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// StellarCliClient (--via-stellar-cli fallback)
// ---------------------------------------------------------------------------

/// Fallback RPC client that delegates to the `stellar` binary.
///
/// This is used when `--via-stellar-cli` is passed.  It reproduces the
/// behaviour that existed before the native RPC client work, so operators
/// can continue to use their existing stellar-cli setup during the
/// transition period.
///
/// **Deprecation notice:** this struct will be removed in the release after
/// every operator has migrated to the native client.  A warning is printed
/// on stderr whenever a command routes through this path.
pub struct StellarCliClient {
    pub rpc_url: String,
    pub network_passphrase: String,
}

impl StellarCliClient {
    pub fn new(rpc_url: impl Into<String>, network_passphrase: impl Into<String>) -> Self {
        eprintln!(
            "WARNING: --via-stellar-cli is deprecated and will be removed in a future release. \
             Once the native Soroban RPC client is complete, remove --via-stellar-cli."
        );
        Self {
            rpc_url: rpc_url.into(),
            network_passphrase: network_passphrase.into(),
        }
    }
}

impl RpcClient for StellarCliClient {
    fn simulate(&self, _unsigned_xdr: &str) -> Result<SimulateResult, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "simulate is not available via the stellar CLI subprocess path".to_string(),
        })
    }

    fn simulate_preview(
        &self,
        _unsigned_xdr: &str,
    ) -> Result<SimulationPreview, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "simulate_preview is not available via the stellar CLI subprocess path"
                .to_string(),
        })
    }

    fn send(&self, _signed_xdr: &str) -> Result<SendResult, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "send is not directly available via the stellar CLI subprocess path; \
                     use sign_and_submit"
                .to_string(),
        })
    }

    fn poll(&self, _tx_hash: &str, _max_attempts: u32) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "poll is not available via the stellar CLI subprocess path".to_string(),
        })
    }

    fn get_transaction(&self, _tx_hash: &str) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "get_transaction is not available via the stellar CLI subprocess path"
                .to_string(),
        })
    }

    fn latest_ledger(&self) -> Result<u32, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "latest_ledger is not available via the stellar CLI subprocess path"
                .to_string(),
        })
    }

    fn get_ledger_entries(
        &self,
        _keys_xdr: &[&str],
    ) -> Result<Vec<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "get_ledger_entries is not available via the stellar CLI subprocess path"
                .to_string(),
        })
    }

    fn get_network_info(&self) -> Result<NetworkInfo, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "get_network_info is not directly available via the stellar CLI subprocess path"
                .to_string(),
        })
    }

    fn facility_show(
        &self,
        _contract_id: &str,
        _facility_id: &str,
    ) -> Result<LedgerEntry, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "facility_show is not available via the stellar CLI subprocess path"
                .to_string(),
        })
    }

    fn facility_lookup_by_external_code(
        &self,
        _contract_id: &str,
        _external_code_hash: &str,
    ) -> Result<Option<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "facility_lookup_by_external_code is not available via the stellar CLI \
                     subprocess path"
                .to_string(),
        })
    }

    fn get_network_passphrase(&self) -> Result<String, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "get_network_passphrase is not directly available via the stellar CLI \
                     subprocess path"
                .to_string(),
        })
    }

    fn facility_lookup_by_legacy_id(
        &self,
        _contract_id: &str,
        _legacy_id: u64,
    ) -> Result<Option<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "facility_lookup_by_legacy_id is not available via the stellar CLI subprocess \
                     path"
                .to_string(),
        })
    }

    fn facility_list_affiliations(
        &self,
        _contract_id: &str,
        _facility_id: &str,
        _attester: &str,
        _cursor: Option<u32>,
        _limit: u32,
    ) -> Result<Vec<LedgerEntry>, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "facility_list_affiliations is not available via the stellar CLI subprocess \
                     path"
                .to_string(),
        })
    }

    fn contract_wasm(&self, contract_id: &str) -> Result<Vec<u8>, RpcClientError> {
        // The stellar CLI exposes the deployed Wasm via
        // `stellar contract fetch --id <contract_id> --out-file <path>`
        // (or `stellar contract info` for the wasm hash).  Shelling out here
        // would require a temp file and a subprocess round-trip; the
        // subprocess path is deprecated and slated for removal, so we fail
        // closed with a clear error instead of silently returning empty bytes.
        Err(RpcClientError::StellarCli {
            detail: format!(
                "contract_wasm for {contract_id} is not available via the stellar CLI \
                 subprocess path; use the native RPC client"
            ),
        })
    }

    fn sign_and_submit(
        &self,
        _unsigned_xdr: &str,
        _signer: &dyn Signer,
        _poll_attempts: u32,
    ) -> Result<TxResult, RpcClientError> {
        // The subprocess call is handled by the CLI match arm that checks
        // `via_stellar_cli`.  This path is a no-op stub to satisfy the trait.
        Err(RpcClientError::StellarCli {
            detail: "sign_and_submit via stellar CLI is handled by the CLI command dispatch, \
                     not through the RpcClient trait"
                .to_string(),
        })
    }

    fn submit_restore(
        &self,
        _preamble: &RestorePreamble,
        _signer: &dyn Signer,
        _poll_attempts: u32,
    ) -> Result<TxResult, RpcClientError> {
        Err(RpcClientError::StellarCli {
            detail: "submit_restore is not available via the stellar CLI subprocess path"
                .to_string(),
        })
    }
}

// ---------------------------------------------------------------------------
// Doctor checks (issue #535)
// ---------------------------------------------------------------------------

/// Severity of a doctor check result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorSeverity {
    /// Informational; never blocks.
    Info,
    /// Degraded but non-blocking.
    Warning,
    /// Blocking failure; causes a non-zero exit.
    Error,
}

impl DoctorSeverity {
    /// Stable machine-readable label.
    pub fn as_str(&self) -> &'static str {
        match self {
            DoctorSeverity::Info => "info",
            DoctorSeverity::Warning => "warning",
            DoctorSeverity::Error => "error",
        }
    }

    /// Whether a result with this severity blocks a mutating action.
    pub fn is_blocking(&self) -> bool {
        matches!(self, DoctorSeverity::Error)
    }
}

/// The result of a single doctor check.
#[derive(Debug, Clone)]
pub struct DoctorCheck {
    /// Stable identifier (e.g. `rpc_health`).
    pub id: &'static str,
    /// Severity of the outcome.
    pub severity: DoctorSeverity,
    /// Short human-readable summary.
    pub message: String,
    /// Optional remediation hint for the operator.
    pub remediation: Option<String>,
}

impl DoctorCheck {
    fn new(
        id: &'static str,
        severity: DoctorSeverity,
        message: impl Into<String>,
        remediation: Option<&str>,
    ) -> Self {
        Self {
            id,
            severity,
            message: message.into(),
            remediation: remediation.map(str::to_string),
        }
    }

    /// Whether this check blocks a mutating action.
    pub fn is_blocking(&self) -> bool {
        self.severity.is_blocking()
    }
}

/// Minimum protocol version the CLI is known to work against.
pub const MIN_SUPPORTED_PROTOCOL_VERSION: u32 = 20;

/// Default maximum ledger drift tolerated between the RPC node's latest
/// ledger and the ledger an instance entry was last modified at.
pub const DEFAULT_MAX_INSTANCE_LEDGER_DRIFT: u32 = 100_000;

/// Check that the RPC node is reachable and reports a supported protocol
/// version.
///
/// This performs a single `get_network_info` call, so it is bounded by the
/// provider's own transport timeout.
pub fn check_rpc_health(
    client: &dyn RpcClient,
    expected_passphrase: &str,
) -> DoctorCheck {
    match client.get_network_info() {
        Ok(info) => {
            if info.protocol_version < MIN_SUPPORTED_PROTOCOL_VERSION {
                return DoctorCheck::new(
                    "rpc_protocol_version",
                    DoctorSeverity::Error,
                    format!(
                        "RPC node reports protocol version {} (minimum supported is {})",
                        info.protocol_version, MIN_SUPPORTED_PROTOCOL_VERSION
                    ),
                    Some("Point --rpc-url at a node running a supported protocol version."),
                );
            }
            if info.network_passphrase != expected_passphrase {
                return DoctorCheck::new(
                    "rpc_network_passphrase",
                    DoctorSeverity::Error,
                    format!(
                        "RPC node passphrase {:?} does not match configured {:?}",
                        info.network_passphrase, expected_passphrase
                    ),
                    Some("Set --network-passphrase to match the target network."),
                );
            }
            DoctorCheck::new(
                "rpc_health",
                DoctorSeverity::Info,
                format!(
                    "RPC healthy at ledger {} (protocol {})",
                    info.latest_ledger, info.protocol_version
                ),
                None,
            )
        }
        Err(e) => DoctorCheck::new(
            "rpc_health",
            DoctorSeverity::Error,
            format!("RPC node unreachable: {e}"),
            Some("Check --rpc-url and network connectivity, then retry."),
        ),
    }
}

/// Check the remaining TTL of a contract instance entry.
///
/// `instance_key_xdr` is the XDR-encoded ledger key of the contract instance.
/// The check reads the entry's `last_modified_ledger` and compares it against
/// the node's latest ledger; if the drift exceeds `max_drift` the instance is
/// considered at risk of archival.
pub fn check_instance_ttl(
    client: &dyn RpcClient,
    instance_key_xdr: &str,
    max_drift: u32,
) -> DoctorCheck {
    let info = match client.get_network_info() {
        Ok(info) => info,
        Err(e) => {
            return DoctorCheck::new(
                "instance_ttl",
                DoctorSeverity::Error,
                format!("cannot evaluate instance TTL: {e}"),
                Some("Resolve the RPC health check first."),
            )
        }
    };

    let entries = match client.get_ledger_entries(&[instance_key_xdr]) {
        Ok(entries) => entries,
        Err(e) => {
            return DoctorCheck::new(
                "instance_ttl",
                DoctorSeverity::Error,
                format!("cannot read contract instance entry: {e}"),
                Some("Verify the contract id and that the instance is not archived."),
            )
        }
    };

    let entry = match entries.into_iter().next() {
        Some(entry) => entry,
        None => {
            return DoctorCheck::new(
                "instance_ttl",
                DoctorSeverity::Error,
                "contract instance entry not found on-chain".to_string(),
                Some("The contract may be archived or the contract id is stale."),
            )
        }
    };

    let drift = info.latest_ledger.saturating_sub(entry.last_modified_ledger);
    if drift > max_drift {
        DoctorCheck::new(
            "instance_ttl",
            DoctorSeverity::Error,
            format!(
                "contract instance last modified {} ledgers ago (limit {})",
                drift, max_drift
            ),
            Some("Extend the instance TTL before running mutating actions."),
        )
    } else if drift * 2 > max_drift {
        DoctorCheck::new(
            "instance_ttl",
            DoctorSeverity::Warning,
            format!(
                "contract instance last modified {} ledgers ago (limit {})",
                drift, max_drift
            ),
            Some("Consider extending the instance TTL soon."),
        )
    } else {
        DoctorCheck::new(
            "instance_ttl",
            DoctorSeverity::Info,
            format!("contract instance fresh ({} ledgers since last modification)", drift),
            None,
        )
    }
}

// ---------------------------------------------------------------------------
// Factory helper
// ---------------------------------------------------------------------------

/// Construct the appropriate [`RpcClient`] based on the `--via-stellar-cli`
/// flag.
///
/// When `via_stellar_cli` is `true`, emits a deprecation warning and returns
/// a [`StellarCliClient`].  Otherwise returns a [`NativeRpcClient`].
pub fn make_rpc_client(
    rpc_url: &str,
    network_passphrase: &str,
    via_stellar_cli: bool,
) -> Box<dyn RpcClient> {
    if via_stellar_cli {
        Box::new(StellarCliClient::new(rpc_url, network_passphrase))
    } else {
        Box::new(NativeRpcClient::new(rpc_url, network_passphrase))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signer::LocalSigner;

    #[test]
    fn native_client_returns_not_implemented() {
        let client = NativeRpcClient::new(
            "https://soroban-testnet.stellar.org",
            "Test SDF Network ; September 2015",
        );
        let err = client.simulate("fake_xdr").unwrap_err();
        assert!(
            matches!(err, RpcClientError::NotImplemented { .. }),
            "expected NotImplemented, got: {err}"
        );
    }

    #[test]
    fn native_client_simulate_preview_not_implemented() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        let err = client.simulate_preview("fake_xdr").unwrap_err();
        assert!(
            matches!(err, RpcClientError::NotImplemented { .. }),
            "expected NotImplemented, got: {err}"
        );
    }

    #[test]
    fn stellar_cli_simulate_preview_errors() {
        let client = StellarCliClient::new("https://example.org", "Test Net");
        let err = client.simulate_preview("fake_xdr").unwrap_err();
        assert!(matches!(err, RpcClientError::StellarCli { .. }));
    }

    #[test]
    fn simulation_failed_displays_distinctly() {
        let err = RpcClientError::SimulationFailed {
            detail: "boom".to_string(),
        };
        assert_eq!(err.to_string(), "simulation failed: boom");
    }

    #[test]
    fn restore_failed_displays_distinctly() {
        let err = RpcClientError::RestoreFailed {
            detail: "boom".to_string(),
        };
        assert_eq!(err.to_string(), "restore failed: boom");
    }

    #[test]
    fn simulate_result_needs_restore_only_with_preamble() {
        let mut result = SimulateResult {
            assembled_xdr: "xdr".into(),
            min_resource_fee: 100,
            invocation_summary: None,
            restore_preamble: None,
        };
        assert!(!result.needs_restore());

        result.restore_preamble = Some(RestorePreamble::default());
        assert!(!result.needs_restore(), "empty preamble is not a restore");

        result.restore_preamble = Some(RestorePreamble {
            transaction_data_xdr: "td".into(),
            min_resource_fee: 50,
        });
        assert!(result.needs_restore());
    }

    /// Mock client that reports a restore preamble on the first simulation
    /// and a clean result afterwards, recording restore submissions.
    struct RestoreMockClient {
        simulations: std::sync::Mutex<u32>,
        restores: std::sync::Mutex<Vec<RestorePreamble>>,
    }

    impl RestoreMockClient {
        fn new() -> Self {
            Self {
                simulations: std::sync::Mutex::new(0),
                restores: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RpcClient for RestoreMockClient {
        fn simulate(&self, _unsigned_xdr: &str) -> Result<SimulateResult, RpcClientError> {
            let mut count = self.simulations.lock().unwrap();
            *count += 1;
            let restore_preamble = if *count == 1 {
                Some(RestorePreamble {
                    transaction_data_xdr: "restore-td".into(),
                    min_resource_fee: 42,
                })
            } else {
                None
            };
            Ok(SimulateResult {
                assembled_xdr: "assembled".into(),
                min_resource_fee: 100,
                invocation_summary: None,
                restore_preamble,
            })
        }
        fn simulate_preview(
            &self,
            _unsigned_xdr: &str,
        ) -> Result<SimulationPreview, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn send(&self, _signed_xdr: &str) -> Result<SendResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn poll(&self, _tx_hash: &str, _max_attempts: u32) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn get_transaction(&self, _tx_hash: &str) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn latest_ledger(&self) -> Result<u32, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn get_ledger_entries(
            &self,
            _keys_xdr: &[&str],
        ) -> Result<Vec<LedgerEntry>, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn get_network_info(&self) -> Result<NetworkInfo, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn contract_wasm(&self, contract_id: &str) -> Result<Vec<u8>, RpcClientError> {
            Err(RpcClientError::ContractWasmNotFound {
                contract_id: contract_id.to_string(),
                detail: "mock".into(),
            })
        }
        fn sign_and_submit(
            &self,
            _unsigned_xdr: &str,
            _signer: &dyn Signer,
            _poll_attempts: u32,
        ) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn submit_restore(
            &self,
            preamble: &RestorePreamble,
            _signer: &dyn Signer,
            _poll_attempts: u32,
        ) -> Result<TxResult, RpcClientError> {
            self.restores.lock().unwrap().push(preamble.clone());
            Ok(TxResult {
                tx_hash: "restore-hash".into(),
                status: TxStatus::Success { ledger: 1 },
            })
        }
    }

    #[test]
    fn simulate_with_restore_submits_preamble_then_resimulates() {
        let client = RestoreMockClient::new();
        let signer = LocalSigner::new("key");
        let result = client
            .simulate_with_restore("xdr", &signer, 5)
            .expect("restore path should succeed");
        assert!(!result.needs_restore());
        let restores = client.restores.lock().unwrap();
        assert_eq!(restores.len(), 1);
        assert_eq!(restores[0].transaction_data_xdr, "restore-td");
        assert_eq!(restores[0].min_resource_fee, 42);
        assert_eq!(*client.simulations.lock().unwrap(), 2);
    }

    #[test]
    fn simulate_with_restore_skips_when_no_preamble() {
        struct CleanClient;
        impl RpcClient for CleanClient {
            fn simulate(&self, _unsigned_xdr: &str) -> Result<SimulateResult, RpcClientError> {
                Ok(SimulateResult {
                    assembled_xdr: "assembled".into(),
                    min_resource_fee: 100,
                    invocation_summary: None,
                    restore_preamble: None,
                })
            }
            fn simulate_preview(
                &self,
                _unsigned_xdr: &str,
            ) -> Result<SimulationPreview, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn send(&self, _signed_xdr: &str) -> Result<SendResult, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn poll(
                &self,
                _tx_hash: &str,
                _max_attempts: u32,
            ) -> Result<TxResult, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn get_transaction(&self, _tx_hash: &str) -> Result<TxResult, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn latest_ledger(&self) -> Result<u32, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn get_ledger_entries(
                &self,
                _keys_xdr: &[&str],
            ) -> Result<Vec<LedgerEntry>, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn get_network_info(&self) -> Result<NetworkInfo, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn contract_wasm(&self, contract_id: &str) -> Result<Vec<u8>, RpcClientError> {
                Err(RpcClientError::ContractWasmNotFound {
                    contract_id: contract_id.to_string(),
                    detail: "mock".into(),
                })
            }
            fn sign_and_submit(
                &self,
                _unsigned_xdr: &str,
                _signer: &dyn Signer,
                _poll_attempts: u32,
            ) -> Result<TxResult, RpcClientError> {
                Err(RpcClientError::NotImplemented { detail: "mock".into() })
            }
            fn submit_restore(
                &self,
                _preamble: &RestorePreamble,
                _signer: &dyn Signer,
                _poll_attempts: u32,
            ) -> Result<TxResult, RpcClientError> {
                panic!("submit_restore must not be called without a preamble");
            }
        }
        let client = CleanClient;
        let signer = LocalSigner::new("key");
        let result = client
            .simulate_with_restore("xdr", &signer, 5)
            .expect("clean simulation should succeed");
        assert!(!result.needs_restore());
    }

    #[test]
    fn native_client_submit_restore_not_implemented() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        let signer = LocalSigner::new("key");
        let preamble = RestorePreamble {
            transaction_data_xdr: "td".into(),
            min_resource_fee: 1,
        };
        assert!(matches!(
            client.submit_restore(&preamble, &signer, 5).unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
    }

    #[test]
    fn stellar_cli_submit_restore_errors() {
        let client = StellarCliClient::new("https://example.org", "Test Net");
        let signer = LocalSigner::new("key");
        let preamble = RestorePreamble {
            transaction_data_xdr: "td".into(),
            min_resource_fee: 1,
        };
        assert!(matches!(
            client.submit_restore(&preamble, &signer, 5).unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
    }

    #[test]
    fn make_rpc_client_native_path() {
        let client = make_rpc_client("https://example.org", "Test Net", false);
        // The native client returns NotImplemented, confirming the factory
        // chose the correct branch.
        let err = client.simulate("xdr").unwrap_err();
        assert!(matches!(err, RpcClientError::NotImplemented { .. }));
    }

    #[test]
    fn make_rpc_client_stellar_cli_path() {
        let client = make_rpc_client("https://example.org", "Test Net", true);
        // The stellar-cli client returns StellarCli error for simulate.
        let err = client.simulate("xdr").unwrap_err();
        assert!(matches!(err, RpcClientError::StellarCli { .. }));
    }

    /// Mock provider for doctor checks.
    struct MockRpcClient {
        network: Result<NetworkInfo, RpcClientError>,
        entries: Result<Vec<LedgerEntry>, RpcClientError>,
    }

    impl RpcClient for MockRpcClient {
        fn simulate(&self, _unsigned_xdr: &str) -> Result<SimulateResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn simulate_preview(
            &self,
            _unsigned_xdr: &str,
        ) -> Result<SimulationPreview, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn send(&self, _signed_xdr: &str) -> Result<SendResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn poll(&self, _tx_hash: &str, _max_attempts: u32) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn get_transaction(&self, _tx_hash: &str) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn latest_ledger(&self) -> Result<u32, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn get_ledger_entries(
            &self,
            _keys_xdr: &[&str],
        ) -> Result<Vec<LedgerEntry>, RpcClientError> {
            match &self.entries {
                Ok(entries) => Ok(entries.clone()),
                Err(_) => Err(RpcClientError::Transport { detail: "mock".into() }),
            }
        }
        fn get_network_info(&self) -> Result<NetworkInfo, RpcClientError> {
            match &self.network {
                Ok(info) => Ok(info.clone()),
                Err(_) => Err(RpcClientError::Transport { detail: "mock".into() }),
            }
        }
        fn facility_show(
            &self,
            _contract_id: &str,
            _facility_id: &str,
        ) -> Result<LedgerEntry, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn facility_lookup_by_external_code(
            &self,
            _contract_id: &str,
            _external_code_hash: &str,
        ) -> Result<Option<LedgerEntry>, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn facility_lookup_by_legacy_id(
            &self,
            _contract_id: &str,
            _legacy_id: u64,
        ) -> Result<Option<LedgerEntry>, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn facility_list_affiliations(
            &self,
            _contract_id: &str,
            _facility_id: &str,
            _attester: &str,
            _cursor: Option<u32>,
            _limit: u32,
        ) -> Result<Vec<LedgerEntry>, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn contract_wasm(&self, contract_id: &str) -> Result<Vec<u8>, RpcClientError> {
            Err(RpcClientError::ContractWasmNotFound {
                contract_id: contract_id.to_string(),
                detail: "mock".into(),
            })
        }
        fn get_network_passphrase(&self) -> Result<String, RpcClientError> {
            self.get_network_info().map(|info| info.network_passphrase)
        }
        fn sign_and_submit(
            &self,
            _unsigned_xdr: &str,
            _signer: &dyn Signer,
            _poll_attempts: u32,
        ) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
        fn submit_restore(
            &self,
            _preamble: &RestorePreamble,
            _signer: &dyn Signer,
            _poll_attempts: u32,
        ) -> Result<TxResult, RpcClientError> {
            Err(RpcClientError::NotImplemented { detail: "mock".into() })
        }
    }

    fn healthy_network() -> NetworkInfo {
        NetworkInfo {
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            latest_ledger: 1_000,
        }
    }

    #[test]
    fn doctor_rpc_health_ok() {
        let client = MockRpcClient {
            network: Ok(healthy_network()),
            entries: Ok(vec![]),
        };
        let check = check_rpc_health(&client, "Test SDF Network ; September 2015");
        assert_eq!(check.severity, DoctorSeverity::Info);
        assert!(!check.is_blocking());
    }

    #[test]
    fn doctor_rpc_health_unreachable_is_blocking() {
        let client = MockRpcClient {
            network: Err(RpcClientError::Transport { detail: "down".into() }),
            entries: Ok(vec![]),
        };
        let check = check_rpc_health(&client, "Test SDF Network ; September 2015");
        assert_eq!(check.severity, DoctorSeverity::Error);
        assert!(check.is_blocking());
        assert!(check.remediation.is_some());
    }

    #[test]
    fn doctor_rpc_health_protocol_too_old_is_blocking() {
        let mut network = healthy_network();
        network.protocol_version = MIN_SUPPORTED_PROTOCOL_VERSION - 1;
        let client = MockRpcClient { network: Ok(network), entries: Ok(vec![]) };
        let check = check_rpc_health(&client, "Test SDF Network ; September 2015");
        assert_eq!(check.severity, DoctorSeverity::Error);
        assert_eq!(check.id, "rpc_protocol_version");
    }

    #[test]
    fn doctor_rpc_health_passphrase_mismatch_is_blocking() {
        let client = MockRpcClient {
            network: Ok(healthy_network()),
            entries: Ok(vec![]),
        };
        let check = check_rpc_health(&client, "Public Global Stellar Network ; September 2015");
        assert_eq!(check.severity, DoctorSeverity::Error);
        assert_eq!(check.id, "rpc_network_passphrase");
    }

    #[test]
    fn doctor_instance_ttl_fresh_is_info() {
        let client = MockRpcClient {
            network: Ok(healthy_network()),
            entries: Ok(vec![LedgerEntry {
                key_xdr: "key".into(),
                value_xdr: "value".into(),
                last_modified_ledger: 990,
            }]),
        };
        let check = check_instance_ttl(&client, "key", DEFAULT_MAX_INSTANCE_LEDGER_DRIFT);
        assert_eq!(check.severity, DoctorSeverity::Info);
    }

    #[test]
    fn doctor_instance_ttl_stale_is_blocking() {
        let client = MockRpcClient {
            network: Ok(healthy_network()),
            entries: Ok(vec![LedgerEntry {
                key_xdr: "key".into(),
                value_xdr: "value".into(),
                last_modified_ledger: 1,
            }]),
        };
        let check = check_instance_ttl(&client, "key", DEFAULT_MAX_INSTANCE_LEDGER_DRIFT);
        assert_eq!(check.severity, DoctorSeverity::Error);
        assert!(check.is_blocking());
    }

    #[test]
    fn doctor_instance_ttl_missing_entry_is_blocking() {
        let client = MockRpcClient {
            network: Ok(healthy_network()),
            entries: Ok(vec![]),
        };
        let check = check_instance_ttl(&client, "key", DEFAULT_MAX_INSTANCE_LEDGER_DRIFT);
        assert_eq!(check.severity, DoctorSeverity::Error);
    }

    #[test]
    fn network_passphrase_defaults_to_network_info() {
        let client = MockRpcClient {
            network: Ok(healthy_network()),
            entries: Ok(vec![]),
        };
        assert_eq!(
            client.get_network_passphrase().unwrap(),
            "Test SDF Network ; September 2015"
        );
    }

    #[test]
    fn network_passphrase_fails_closed_when_unreachable() {
        let client = MockRpcClient {
            network: Err(RpcClientError::Transport { detail: "down".into() }),
            entries: Ok(vec![]),
        };
        assert!(client.get_network_passphrase().is_err());
    }

    #[test]
    fn network_passphrase_not_implemented_on_native() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        assert!(matches!(
            client.get_network_passphrase().unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
    }

    #[test]
    fn network_passphrase_not_available_on_stellar_cli() {
        let client = make_rpc_client("https://example.org", "Test Net", true);
        assert!(matches!(
            client.get_network_passphrase().unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
    }

    #[test]
    fn reconciliation_ops_not_available_on_stellar_cli() {
        let client = make_rpc_client("https://example.org", "Test Net", true);
        assert!(matches!(
            client.get_transaction("hash").unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
        assert!(matches!(
            client.latest_ledger().unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
    }

    #[test]
    fn build_unsigned_is_deterministic() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        let params = BuildParams::new("GABC", 42, 100, "Test Net").with_timeout(30);
        let a = client.build_unsigned(&params, "op-xdr").unwrap();
        let b = client.build_unsigned(&params, "op-xdr").unwrap();
        assert_eq!(a.envelope_xdr, b.envelope_xdr);
        assert_eq!(a.params, params);
    }

    #[test]
    fn build_unsigned_changes_with_params() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        let a = client
            .build_unsigned(&BuildParams::new("GABC", 1, 100, "Test Net"), "op")
            .unwrap();
        let b = client
            .build_unsigned(&BuildParams::new("GABC", 2, 100, "Test Net"), "op")
            .unwrap();
        assert_ne!(a.envelope_xdr, b.envelope_xdr);
    }

    #[test]
    fn diff_envelopes_identical_is_empty() {
        assert!(diff_envelopes("AAAA", "AAAA").is_empty());
    }

    #[test]
    fn diff_envelopes_mismatch_reports_semantic_diff() {
        let diffs = diff_envelopes("AAAA", "BBBB");
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "/envelope");
        assert!(diffs[0].to_string().contains("expected"));
    }

    #[test]
    fn poll_and_send_not_implemented_on_native() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        assert!(matches!(
            client.send("xdr").unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client.poll("hash", 10).unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client.get_transaction("hash").unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client.latest_ledger().unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client.get_ledger_entries(&[]).unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client.get_network_info().unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        let signer = LocalSigner::new("key");
        assert!(matches!(
            client.sign_and_submit("xdr", &signer, 5).unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
    }

    #[test]
    fn facility_reads_not_implemented_on_native() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        assert!(matches!(
            client.facility_show("C...", "00").unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client
                .facility_lookup_by_external_code("C...", "00")
                .unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client.facility_lookup_by_legacy_id("C...", 7).unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
        assert!(matches!(
            client
                .facility_list_affiliations("C...", "00", "G...", None, 10)
                .unwrap_err(),
            RpcClientError::NotImplemented { .. }
        ));
    }

    #[test]
    fn contract_wasm_not_implemented_on_native() {
        let client = NativeRpcClient::new("https://example.org", "Test Net");
        let err = client.contract_wasm("C...").unwrap_err();
        assert!(
            matches!(err, RpcClientError::NotImplemented { .. }),
            "expected NotImplemented, got: {err}"
        );
    }

    #[test]
    fn contract_wasm_not_available_on_stellar_cli() {
        let client = make_rpc_client("https://example.org", "Test Net", true);
        let err = client.contract_wasm("C...").unwrap_err();
        assert!(
            matches!(err, RpcClientError::StellarCli { .. }),
            "expected StellarCli, got: {err}"
        );
    }

    #[test]
    fn contract_wasm_not_found_displays_distinctly() {
        let err = RpcClientError::ContractWasmNotFound {
            contract_id: "CABC".to_string(),
            detail: "entry missing".to_string(),
        };
        let rendered = err.to_string();
        assert!(rendered.contains("CABC"));
        assert!(rendered.contains("entry missing"));
    }

    #[test]
    fn facility_reads_not_available_on_stellar_cli() {
        let client = make_rpc_client("https://example.org", "Test Net", true);
        assert!(matches!(
            client.facility_show("C...", "00").unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
        assert!(matches!(
            client
                .facility_lookup_by_external_code("C...", "00")
                .unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
        assert!(matches!(
            client.facility_lookup_by_legacy_id("C...", 7).unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
        assert!(matches!(
            client
                .facility_list_affiliations("C...", "00", "G...", Some(2), 10)
                .unwrap_err(),
            RpcClientError::StellarCli { .. }
        ));
    }
}

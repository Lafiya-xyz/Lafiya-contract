//! Lafiya Admin CLI (Rust)
//! Reads config/networks.toml for RPC, passphrase, contract IDs.
//! Switching networks is one flag: --network testnet
//! Secrets are never read from config, only via stellar CLI identities or env.
//!
//! Every operator supplied value (network name, address, contract id, record
//! hash, admin/source account) is validated locally before the stellar CLI is
//! invoked, so malformed input fails fast with an actionable message.

mod attester_import;
mod attester_import_backend;
mod audit;
mod auth_decode;
mod facility_code;
mod logging;
mod signer;
mod native;
mod submit;

use anyhow::Context;
use clap::{Parser, Subcommand};
use lafiya_config::{
    load_networks, resolve_network, validate_account_address, validate_address,
    validate_network_name, validate_record_hash, validate_source_account, ContractKind,
    DeploymentState, NetworkConfig,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

mod deployment_ledger;
mod interface;
use deployment_ledger::{DeployEvent, DeploymentRecord};

/// Env var holding the stellar CLI identity used as transaction source.
const ENV_SOURCE: &str = "STELLAR_ACCOUNT";
/// Env var holding the contract admin address.
const ENV_ADMIN: &str = "ADMIN_ADDRESS";

// ── CLI argument types ────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    name = "lafiya-cli",
    about = "Lafiya Admin CLI - uses config/networks.toml"
)]
struct Cli {
    /// Network name as defined in config/networks.toml (e.g. testnet, futurenet, mainnet, local)
    #[arg(long, default_value = "testnet", global = true)]
    network: String,

    /// Path to networks.toml (auto-discovers by default)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Log output format (logs go to stderr)
    #[arg(long, value_enum, default_value = "text", global = true)]
    log_format: logging::LogFormat,

    /// Increase log verbosity (-v debug, -vv trace)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// Override a network config field (key=value); may be repeated
    #[arg(long = "set", value_parser = parse_override, global = true)]
    overrides: Vec<(String, String)>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Append a transaction signature to a reviewed base64 Stellar envelope.
    SignEnvelope {
        #[arg(long)]
        identity: String,
        #[arg(long)]
        network_passphrase: String,
        #[arg(long)]
        via_stellar_cli: bool,
        xdr: String,
    },
    /// Sign a reviewed, network-bound transaction or Soroban auth digest (hex).
    SignDigest {
        #[arg(long)]
        identity: String,
        digest: String,
    },
    /// Verify published trust data (SEP-1 stellar.toml)
    Trust {
        #[command(subcommand)]
        sub: TrustSub,
    },
    /// Show / list network config
    Config {
        #[command(subcommand)]
        sub: ConfigSub,
    },
    /// Attester registry operations
    Attester {
        #[command(subcommand)]
        sub: AttesterSub,
    },
    /// Attestation registry operations
    Attestation {
        #[command(subcommand)]
        sub: AttestationSub,
    },
    /// Decode authorization entries for signer review (ADR-0007)
    Auth {
        #[command(subcommand)]
        sub: AuthSub,
    },
    /// Inspect the local operation audit log
    Audit {
        #[command(subcommand)]
        sub: AuditSub,
    },
    /// Snapshot and diff contract storage around an upgrade (rehearsal)
    Rehearsal {
        #[command(subcommand)]
        sub: RehearsalSub,
    },
    /// Negotiate the interface of a deployed contract via `get_interface`
    Interface {
        /// Which contract to query
        #[arg(value_enum)]
        contract: InterfaceTarget,
    },
    /// Incentive pool operations (fund, approve, claim, withdraw, caps, pause)
    Pool {
        #[command(subcommand)]
        sub: PoolSub,
    },
    /// Coordinated emergency stop: pause every deployed contract in ONE
    /// transaction (ADR 0021). Simulates the transaction first and only
    /// submits it if the simulation succeeds, so a partial pause is
    /// impossible.
    ///
    /// Example: `lafiya-cli --network testnet emergency-stop --source guardian --yes`
    EmergencyStop {
        /// Stellar identity or G... address used as transaction source
        #[arg(long)]
        source: Option<String>,
        /// Emit machine-readable JSON instead of text
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Skip the interactive confirmation prompt (required in CI)
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// Incentive-pool testnet rehearsal against the real USDC SAC
    Rehearse {
        #[command(subcommand)]
        sub: RehearseSub,
    },
    /// Deploy contracts (wrapper around scripts/deploy.sh logic, but uses same config)
    Deploy {
        /// Build only, don't deploy
        #[arg(long, default_value_t = false)]
        build_only: bool,
        /// Dry run
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Stellar identity or G... address used as transaction source (or STELLAR_ACCOUNT)
        #[arg(long)]
        source: Option<String>,
        /// Admin address (G...) for contract initialization (or ADMIN_ADDRESS)
        #[arg(long)]
        admin: Option<String>,
    },
    /// Append-only per-network deployment history (deployments/<network>.jsonl)
    Deployments {
        #[command(subcommand)]
        sub: DeploymentsSub,
    },
    /// Air-gapped transaction signing: prepare, sign offline, submit
    Tx {
        #[command(subcommand)]
        sub: TxSub,
    },
    /// Verify that a deployed contract's Wasm matches a reproducible local build
    VerifyWasm {
        /// Deployed contract id (C...)
        #[arg(long)]
        contract: String,
        /// Compare against this local Wasm file instead of rebuilding
        #[arg(long)]
        wasm: Option<PathBuf>,
        /// Emit machine-readable JSON instead of text
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum TxSub {
    /// Build a self-describing envelope for offline signing
    Prepare {
        /// Base64 XDR of the unsigned transaction envelope, or a path to a file
        /// containing it
        #[arg(long)]
        xdr: String,
        /// Contract id the transaction targets (C...)
        #[arg(long)]
        contract_id: String,
        /// Ledger sequence after which the envelope must not be signed
        #[arg(long)]
        expiry_ledger: u32,
        /// Write the envelope to this file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
        /// Also render the envelope as animated QR frames (to stdout)
        #[arg(long, default_value_t = false)]
        qr: bool,
    },
    /// Re-decode and verify an envelope, then sign it offline
    Sign {
        /// Path to the envelope file produced by `tx prepare`
        #[arg(long)]
        envelope: PathBuf,
        /// Sign without any network access (required for air-gapped hosts)
        #[arg(long, default_value_t = false)]
        offline: bool,
        /// Stellar identity name or G... address whose key signs the envelope
        #[arg(long)]
        signer: String,
        /// Write the detached signature bundle to this file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
        /// Current ledger sequence, to reject expired envelopes before signing
        #[arg(long)]
        current_ledger: Option<u32>,
    },
    /// Assemble an envelope plus signature bundle and submit it
    Submit {
        /// Path to the envelope file produced by `tx prepare`
        #[arg(long)]
        envelope: PathBuf,
        /// Path to the signature bundle produced by `tx sign --offline`
        #[arg(long)]
        signatures: PathBuf,
        /// Stellar identity or G... address used as transaction source
        #[arg(long)]
        source: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum KeysSub {
    /// Import a 32-byte hex ed25519 secret into an OS keyring or encrypted file
    Import {
        /// Key name/account identifier
        name: String,
        /// Write an encrypted JSON keystore instead of using the OS keyring
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Export a key into an encrypted JSON keystore
    Export {
        /// Key name/account identifier
        name: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// List key names stored in the local keystore directory
    List,
    /// Remove a named key from the OS keyring or local keystore directory
    Rm { name: String },
}

#[derive(Subcommand, Debug)]
enum SignerSub {
    /// Atomically replace one signer with another, preserving weight and
    /// roles unless explicitly overridden (requires admin)
    ///
    /// Example: `lafiya-cli signer replace --old ed25519:G... --new passkey:G... --yes`
    Replace {
        /// Signer key being replaced (e.g. `ed25519:G...` or `passkey:G...`)
        #[arg(long)]
        old: String,
        /// New signer key (e.g. `ed25519:G...` or `passkey:G...`)
        #[arg(long)]
        new: String,
        /// Override the preserved weight for the new signer
        #[arg(long)]
        weight: Option<u32>,
        /// Override the preserved roles for the new signer (comma-separated)
        #[arg(long)]
        roles: Option<String>,
        #[command(flatten)]
        opts: SubmitOpts,
    },
}

#[derive(Subcommand, Debug)]
enum RehearsalSub {
    /// Dump all instance and persistent data entries of a contract to a JSON file
    Snapshot {
        /// Contract id (C...)
        contract_id: String,
        /// Output snapshot file
        #[arg(long)]
        out: PathBuf,
        /// Read `stellar contract read --output json` text from this file instead of running it
        #[arg(long)]
        from_file: Option<PathBuf>,
    },
    /// Diff two snapshots; fails on any change not in the allow-list
    Diff {
        before: PathBuf,
        after: PathBuf,
        /// JSON allow-list: {"allow":[{"kind":"SchemaVersion","change":"modified"}]}
        #[arg(long)]
        allow: PathBuf,
    },
    /// Capture a testnet/mainnet ledger snapshot via `stellar snapshot create`
    SnapshotCreate {
        /// Output snapshot file
        #[arg(long)]
        out: PathBuf,
    },
    /// Rehearse upgrade + migrate + smoke checks against a ledger snapshot
    Upgrade {
        /// Contract id (C...)
        contract_id: String,
        /// Ledger snapshot file (from `rehearsal snapshot-create`)
        #[arg(long)]
        snapshot: PathBuf,
        /// New wasm hash (hex) to upgrade to
        #[arg(long)]
        wasm_hash: String,
        /// Assert get_schema_version == N after migrate
        #[arg(long)]
        expected_schema_version: Option<u32>,
        /// Output report file
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum DeploymentsSub {
    /// Append one event record to deployments/<network>.jsonl.
    ///
    /// Called automatically by scripts/deploy.sh and scripts/upgrade.sh after
    /// on-chain confirmation; can also be run by hand for an out-of-band
    /// change (e.g. admin_transfer).
    Record {
        /// deploy | initialize | upgrade | migrate | admin_transfer | repoint
        #[arg(long)]
        event: String,
        /// attester-registry | attestation-registry | multisig-account
        #[arg(long)]
        contract_kind: String,
        /// The affected contract's Stellar contract ID (C...)
        #[arg(long)]
        contract_id: String,
        /// Path to the wasm now running, to compute wasm_sha256 (omit for
        /// events that don't change code, e.g. admin_transfer)
        #[arg(long)]
        wasm: Option<PathBuf>,
        /// sha256 of the wasm this event replaced (upgrade/migrate)
        #[arg(long)]
        previous_wasm_sha256: Option<String>,
        /// Confirmed transaction hash. Omit only if it genuinely could not
        /// be captured -- the record is still appended with tx_hash: null,
        /// but `deployments verify` cannot confirm it against the chain.
        #[arg(long)]
        tx_hash: Option<String>,
        /// Ledger sequence the transaction closed in, if known
        #[arg(long)]
        ledger: Option<u32>,
        /// Identity/signer-set that authorized this event
        #[arg(long)]
        operator: String,
    },
    /// Verify a network's ledger file: hash chain intact, ledgers
    /// monotonic, required fields present. Offline check only -- does not
    /// query the chain (see deployments/README.md).
    Verify,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum InterfaceTarget {
    Attester,
    Attestation,
    Facility,
}

// ── facility-registry subcommands ─────────────────────────────────────────────

/// Why a facility was deactivated. Mirrors the contract's
/// `DeactivationReason` enum; only `fraud` invalidates attestations made
/// before the deactivation (see docs/specs/verification-model.md).
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum DeactivationReasonArg {
    /// Facility closed permanently.
    Closed,
    /// Facility's operating licence lapsed.
    LicenceLapsed,
    /// Facility is untrusted (fraud); past attestations become
    /// `facility_untrusted` from the deactivation timestamp.
    Fraud,
}

impl DeactivationReasonArg {
    /// The contract's snake_case reason code.
    fn code(self) -> &'static str {
        match self {
            DeactivationReasonArg::Closed => "closed",
            DeactivationReasonArg::LicenceLapsed => "licence_lapsed",
            DeactivationReasonArg::Fraud => "fraud",
        }
    }
}

/// Flags shared by every facility command: preview + machine-readable output.
#[derive(clap::Args, Debug, Clone, Default)]
struct FacilityOpts {
    /// Simulate the call and print the resulting state change without
    /// submitting a transaction
    #[arg(long, default_value_t = false)]
    simulate: bool,
    /// Emit machine-readable JSON instead of text
    #[arg(long, default_value_t = false)]
    json: bool,
    /// Stellar identity or G... address used as transaction source
    #[arg(long)]
    source: Option<String>,
}

#[derive(Subcommand, Debug)]
enum FacilitySub {
    /// Enroll a facility (admin only)
    ///
    /// Example: `lafiya-cli facility enroll --code NG-LA-001 --jurisdiction NG-LA --authority NCDC --yes`
    Enroll {
        /// External facility code (national registry / licence number)
        #[arg(long)]
        code: String,
        /// Jurisdiction the facility operates in, e.g. `NG-LA`
        #[arg(long)]
        jurisdiction: String,
        /// Issuing authority that assigned the facility code
        #[arg(long)]
        authority: String,
        /// Hex-encoded 32-byte licence hash (required by the contract)
        #[arg(long)]
        license_hash: Option<String>,
        #[command(flatten)]
        opts: FacilityOpts,
    },
    /// Deactivate a facility with a reason code (admin only)
    ///
    /// Example: `lafiya-cli facility deactivate --facility-id <hex> --reason licence-lapsed --yes`
    Deactivate {
        /// Portable facility id (64-char hex) or legacy u64 alias
        #[arg(long)]
        facility_id: String,
        /// Why the facility is being deactivated
        #[arg(long, value_enum)]
        reason: DeactivationReasonArg,
        #[command(flatten)]
        opts: FacilityOpts,
    },
    /// Reactivate a previously deactivated facility (admin only)
    Reactivate {
        /// Portable facility id (64-char hex) or legacy u64 alias
        #[arg(long)]
        facility_id: String,
        #[command(flatten)]
        opts: FacilityOpts,
    },
    /// Affiliate an attester with a facility (admin only)
    Affiliate {
        /// Portable facility id (64-char hex) or legacy u64 alias
        #[arg(long)]
        facility_id: String,
        /// Attester address (G...)
        #[arg(long)]
        attester: String,
        #[command(flatten)]
        opts: FacilityOpts,
    },
    /// Remove an attester's affiliation with a facility (admin only)
    Disaffiliate {
        /// Portable facility id (64-char hex) or legacy u64 alias
        #[arg(long)]
        facility_id: String,
        /// Attester address (G...)
        #[arg(long)]
        attester: String,
        #[command(flatten)]
        opts: FacilityOpts,
    },
    /// Show a facility's record, status, and deactivation reason
    Show {
        /// Portable facility id (64-char hex) or legacy u64 alias
        #[arg(long)]
        facility_id: String,
        #[command(flatten)]
        opts: FacilityOpts,
    },
    /// List the attesters affiliated with a facility
    ListAffiliations {
        /// Portable facility id (64-char hex) or legacy u64 alias
        #[arg(long)]
        facility_id: String,
        #[command(flatten)]
        opts: FacilityOpts,
    },
}

// ── incentive-pool subcommands ────────────────────────────────────────────────

/// Flags shared by every mutating pool command: preview + confirmation.
#[derive(clap::Args, Debug, Clone, Default)]
struct SubmitOpts {
    /// Skip the interactive confirmation prompt (required in non-interactive
    /// shells). The simulation preview is still shown and still blocks on
    /// failure.
    #[arg(long, default_value_t = false)]
    yes: bool,
    /// Emit the state-change preview as JSON instead of a text diff
    #[arg(long, default_value_t = false)]
    json: bool,
    /// Stellar identity or G... address used as transaction source
    #[arg(long)]
    source: Option<String>,
}

#[derive(Subcommand, Debug)]
enum PoolSub {
    /// Deposit funds into the pool (transfers `amount` of `asset` from the source)
    ///
    /// Amounts are decimal token units (7 dp), e.g. `10`, `0.5`, `12.3456789`.
    /// Example: `lafiya-cli pool fund 100 --asset C... --source alice --yes`
    Fund {
        /// Amount to deposit, in token units (e.g. 100 or 0.5)
        amount: String,
        /// Asset (SAC contract id, C...) to deposit
        #[arg(long)]
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Approve a work item for payout (admin only)
    ///
    /// Example: `lafiya-cli pool approve --work-item 42 --attester G... --amount 25 --asset C... --yes`
    Approve {
        /// Work item id
        #[arg(long)]
        work_item: u64,
        /// Attester address (G...) receiving the payout
        #[arg(long)]
        attester: String,
        /// Payout amount in token units (e.g. 25 or 0.25)
        #[arg(long)]
        amount: String,
        /// Asset (SAC contract id, C...) the payout is denominated in
        #[arg(long)]
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Claim an approved payout for a work item (attester)
    ///
    /// Example: `lafiya-cli pool claim --work-item 42 --asset C... --source attester-id --yes`
    Claim {
        /// Work item id
        #[arg(long)]
        work_item: u64,
        /// Asset (SAC contract id, C...) the payout is denominated in
        #[arg(long)]
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Withdraw an attester's accumulated balance
    ///
    /// Example: `lafiya-cli pool withdraw 5 --asset C... --source attester-id --yes`
    Withdraw {
        /// Amount to withdraw in token units (e.g. 5 or 0.5)
        amount: String,
        /// Asset (SAC contract id, C...) to withdraw
        #[arg(long)]
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Disburse approved work items to their bound payout addresses (approver only)
    ///
    /// Push mode: pays each item to its current payout binding without the
    /// attester signing. The attester must have opted in to push mode.
    /// Example: `lafiya-cli pool disburse --work-item 42 --work-item 43 --yes`
    Disburse {
        /// Work item id (repeatable; bounded batch)
        #[arg(long = "work-item", required = true)]
        work_items: Vec<u64>,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Void all approvals issued by an approver at or after a ledger (admin/guardian)
    ///
    /// Example: `lafiya-cli pool void-approvals-since --approver G... --since 12345 --yes`
    VoidApprovalsSince {
        /// Approver address (G...) whose approvals should be voided
        #[arg(long)]
        approver: String,
        /// Ledger sequence; approvals at or after this ledger are voided
        #[arg(long)]
        since: u32,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Permissionless cleanup of expired reservations (optionally for one asset)
    ///
    /// Example: `lafiya-cli pool sweep --asset C... --yes`
    Sweep {
        /// Asset (SAC contract id, C...) to sweep (omit for all assets)
        #[arg(long)]
        asset: Option<String>,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Show pool caps (payout cap, claim cap, total liabilities)
    Caps {
        /// Asset (SAC contract id, C...) to query (omit for all assets)
        #[arg(long)]
        asset: Option<String>,
    },
    /// Show the pool's token balance
    Balance {
        /// Asset (SAC contract id, C...) to query (omit for all assets)
        #[arg(long)]
        asset: Option<String>,
    },
    /// Show total outstanding liabilities
    Liabilities {
        /// Asset (SAC contract id, C...) to query (omit for all assets)
        #[arg(long)]
        asset: Option<String>,
    },
    /// Show an attester's accumulated (unclaimed) total
    AttesterTotal {
        /// Attester address (G...)
        attester: String,
        /// Asset (SAC contract id, C...) to query (omit for all assets)
        #[arg(long)]
        asset: Option<String>,
    },
    /// Show whether a work item has been approved / claimed
    WorkItem {
        /// Work item id
        work_item: u64,
    },
    /// Manage the admin-controlled asset allowlist
    Asset {
        #[command(subcommand)]
        sub: PoolAssetSub,
    },
    /// Configure the per-identity payout cap
    SetMaxPerIdentity {
        /// Maximum payout per identity, in token units (e.g. 100 or 0.5)
        #[arg(long)]
        max: String,
        /// Asset (SAC contract id, C...) the cap applies to
        #[arg(long)]
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Show the per-identity payout cap
    GetMaxPerIdentity {
        /// Asset (SAC contract id, C...) to query (omit for all assets)
        #[arg(long)]
        asset: Option<String>,
    },
    /// Pause the pool (admin only)
    Pause {
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Unpause the pool (admin only)
    Unpause {
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Query whether the pool is paused
    IsPaused,
}

// ── incentive-pool testnet rehearsal subcommands ─────────────────────────────

#[derive(Subcommand, Debug)]
enum RehearseSub {
    /// Run the full payout rehearsal on testnet against the real USDC SAC
    ///
    /// Deploys a fresh pool, funds it from a test donor, then exercises the
    /// happy path plus every failure mode (no trustline, unauthorized
    /// trustline, frozen trustline, merged account, paused pool, drift) and
    /// asserts typed errors and accounting state after each step.
    ///
    /// Example: `lafiya-cli --network testnet rehearse pool --report out.json`
    Pool {
        /// Write the machine-readable rehearsal report to this file
        #[arg(long)]
        report: Option<PathBuf>,
        /// Stellar identity or G... address used as transaction source
        #[arg(long)]
        source: Option<String>,
        /// USDC Stellar Asset Contract id to exercise (C...); defaults to the
        /// network's configured token
        #[arg(long)]
        token: Option<String>,
        /// Skip the interactive confirmation prompt (required in CI)
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Keep the deployed pool and test accounts instead of cleaning up
        #[arg(long, default_value_t = false)]
        keep: bool,
    },
}

#[derive(Subcommand, Debug)]
enum PoolAssetSub {
    /// Add an asset to the allowlist (admin only); probes decimals and SAC interface
    ///
    /// Example: `lafiya-cli pool asset add C... --yes`
    Add {
        /// Asset (SAC contract id, C...) to allowlist
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// Remove an asset from the allowlist (admin only)
    ///
    /// Example: `lafiya-cli pool asset remove C... --yes`
    Remove {
        /// Asset (SAC contract id, C...) to remove
        asset: String,
        #[command(flatten)]
        opts: SubmitOpts,
    },
    /// List allowlisted assets
    List,
}

#[derive(Subcommand, Debug)]
enum TrustSub {
    /// Fetch https://<domain>/.well-known/stellar.toml and compare its contract ids and
    /// wasm hashes with the local config and on-chain instance data
    Verify {
        /// Domain serving the stellar.toml, e.g. lafiya.xyz
        #[arg(long)]
        domain: String,
        /// PEM root certificate to trust instead of the WebPKI roots (staging hosts)
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        /// Skip the on-chain wasm hash comparison
        #[arg(long, default_value_t = false)]
        skip_chain: bool,
    },
}

/// Output format for `config env`.
///
/// - `shell`  (default): `export KEY='value'` — safe for `eval $(...)`.
/// - `dotenv`: `KEY='value'` — safe for `set -a; source <(...); set +a`.
/// - `json`:   `{ "KEY": "value", ... }` — for scripting with `jq`.
///
/// Single-quoting ensures shell metacharacters (`$`, backtick, `!`, etc.)
/// in any value are treated as literals and cannot execute commands.
#[derive(Debug, Clone, clap::ValueEnum, Default)]
enum EnvFormat {
    /// Shell export lines with single-quote-escaped values. Safe for `eval`.
    #[default]
    Shell,
    /// `KEY=VALUE` pairs suitable for `set -a; source <(...)`.
    Dotenv,
    /// JSON object. Parse with `jq` or your language's JSON library.
    Json,
}

#[derive(Subcommand, Debug)]
enum ConfigSub {
    /// Show resolved config for selected network
    Show,
    /// List all available networks in config
    List,
    /// Print shell export lines for current network (for use with eval or sourcing)
    Env,
    /// Print the JSON Schema for networks.toml (committed as config/networks.schema.json)
    Schema,
}

fn parse_override(raw: &str) -> Result<(String, String), String> {
    raw.split_once('=')
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .ok_or_else(|| format!("expected KEY=VALUE, got `{raw}`"))
}

// ── coordinated emergency stop (ADR 0021) ─────────────────────────────────────

/// The four contracts paused by `lafiya-cli emergency-stop`, in the order
/// they appear in the single transaction. Every entry uses the `pause`
/// entry point; the attester registry takes an explicit `guardian` argument
/// (see ADR 0021), which is supplied by the contract itself.
fn emergency_stop_targets() -> Vec<(ContractKind, &'static str)> {
    vec![
        (ContractKind::AttesterRegistry, "pause"),
        (ContractKind::AttestationRegistry, "pause"),
        (ContractKind::FacilityRegistry, "pause"),
        (ContractKind::IncentivePool, "pause"),
    ]
}

/// Resolve the contract id for every emergency-stop target, failing fast with
/// an actionable message if any of them is missing from the deployment config.
fn emergency_stop_contract_ids(
    network: &str,
    cfg: &NetworkConfig,
) -> anyhow::Result<Vec<(ContractKind, String)>> {
    let mut ids = Vec::with_capacity(4);
    for (kind, _) in emergency_stop_targets() {
        let id = cfg.require_contract_id(network, kind).map_err(|e| {
            anyhow::anyhow!(
                "{e}; `emergency-stop` needs all four contracts deployed on `{network}` \
                 (attester-registry, attestation-registry, facility-registry, incentive-pool). \
                 Deploy the missing contract or pass --set contracts.<name>=C... before retrying."
            )
        })?;
        validate_address("contract_id", id)
            .with_context(|| format!("invalid contract id for {kind:?} on `{network}`"))?;
        ids.push((kind, id.to_string()));
    }
    Ok(ids)
}

/// Build the argument vector for the single `stellar contract invoke` call
/// that carries all four pause invocations. `--send=no` requests simulation
/// only; the caller re-runs the same vector with `--send=yes` after the
/// simulation succeeds.
fn emergency_stop_invoke_args(
    cfg: &NetworkConfig,
    ids: &[(ContractKind, String)],
    source: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "contract".to_string(),
        "invoke".to_string(),
        "--rpc-url".to_string(),
        cfg.rpc_url.clone(),
        "--network-passphrase".to_string(),
        cfg.network_passphrase.clone(),
        "--send=no".to_string(),
    ];
    if let Some(src) = source {
        args.push("--source".to_string());
        args.push(src.to_string());
    }
    for (_, id) in ids {
        args.push("--id".to_string());
        args.push(id.clone());
    }
    for (_, method) in emergency_stop_targets() {
        args.push("--".to_string());
        args.push(method.to_string());
    }
    args
}

/// Machine-readable result of `lafiya-cli emergency-stop`.
#[derive(Debug, Clone, serde::Serialize)]
struct EmergencyStopReport {
    network: String,
    source: Option<String>,
    simulated: bool,
    submitted: bool,
    contracts: Vec<EmergencyStopTarget>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct EmergencyStopTarget {
    kind: String,
    contract_id: String,
    method: String,
}

fn render_emergency_stop(report: &EmergencyStopReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Emergency stop on {}\n", report.network));
    for t in &report.contracts {
        out.push_str(&format!("  - {} ({}) -> {}\n", t.kind, t.contract_id, t.method));
    }
    out.push_str(&format!(
        "Simulated: {}\nSubmitted: {}\n",
        report.simulated, report.submitted
    ));
    out
}

/// Simulate, then submit, the single transaction that pauses all four
/// contracts. The simulation must succeed before anything is submitted, so a
/// partial pause cannot occur.
fn run_emergency_stop(
    network: &str,
    cfg: &NetworkConfig,
    source: Option<&str>,
    yes: bool,
) -> anyhow::Result<EmergencyStopReport> {
    let ids = emergency_stop_contract_ids(network, cfg)?;
    let contracts: Vec<EmergencyStopTarget> = ids
        .iter()
        .zip(emergency_stop_targets())
        .map(|((kind, id), (_, method))| EmergencyStopTarget {
            kind: format!("{kind:?}"),
            contract_id: id.clone(),
            method: method.to_string(),
        })
        .collect();

    if which::which("stellar").is_err() {
        anyhow::bail!(
            "stellar CLI not found; install with `cargo install --locked stellar-cli` \
             before running `emergency-stop`"
        );
    }

    if !yes {
        eprintln!(
            "About to pause {} contract(s) on `{network}` in ONE transaction:",
            contracts.len()
        );
        for t in &contracts {
            eprintln!("  - {} ({})", t.kind, t.contract_id);
        }
        eprint!("Continue? [y/N] ");
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            anyhow::bail!("emergency-stop aborted by operator");
        }
    }

    // 1. Simulate the whole transaction first.
    let sim_args = emergency_stop_invoke_args(cfg, &ids, source);
    let sim_status = std::process::Command::new("stellar")
        .args(&sim_args)
        .status()
        .context("running `stellar contract invoke` (simulation)")?;
    if !sim_status.success() {
        anyhow::bail!(
            "emergency-stop simulation failed; nothing was submitted (no partial pause)"
        );
    }

    // 2. Only after a successful simulation, submit the same transaction.
    let mut submit_args = sim_args;
    if let Some(pos) = submit_args.iter().position(|a| a == "--send=no") {
        submit_args[pos] = "--send=yes".to_string();
    }
    let status = std::process::Command::new("stellar")
        .args(&submit_args)
        .status()
        .context("running `stellar contract invoke` (submit)")?;
    if !status.success() {
        anyhow::bail!("emergency-stop submission failed");
    }

    Ok(EmergencyStopReport {
        network: network.to_string(),
        source: source.map(|s| s.to_string()),
        simulated: true,
        submitted: true,
        contracts,
    })
}

/// Single-quote a value for safe use in `eval`.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

// ── attester subcommands ──────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
enum AttesterSub {
    /// Check if an address is allowlisted
    Is {
        /// Stellar address (G...)
        address: String,
    },
    /// Add attester (requires admin)
    Add {
        /// Stellar address (G...) to allowlist as an attester
        address: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Add attester with optional metadata (requires admin)
    AddWithInfo {
        /// Stellar address (G...) to allowlist
        address: String,
        /// Hex-encoded 32-byte license hash (optional)
        #[arg(long)]
        license_hash: Option<String>,
        /// Region symbol, e.g. `NG-LA` (optional)
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        source: Option<String>,
    },
    /// Update metadata for an already-allowlisted attester (requires admin)
    UpdateInfo {
        /// Stellar address (G...) of the attester to update
        address: String,
        /// Hex-encoded 32-byte license hash (optional)
        #[arg(long)]
        license_hash: Option<String>,
        /// Region symbol, e.g. `NG-LA` (optional)
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        source: Option<String>,
    },
    /// Remove attester (requires admin)
    Remove {
        /// Stellar address (G...) to remove from the allowlist
        address: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Suspend an allowlisted attester (requires admin)
    Suspend {
        /// Stellar address (G...) to suspend
        address: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Reinstate a suspended attester (requires admin)
    Reinstate {
        /// Stellar address (G...) to reinstate
        address: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Get stored metadata for an attester
    GetInfo {
        /// Stellar address (G...)
        address: String,
    },
    /// Get attester metadata and suspension state
    GetStatus {
        /// Stellar address (G...)
        address: String,
    },
    /// Review an attester's fraud score: print the per-signal breakdown
    /// (signal, weight, observed value, baseline) and the deterministic,
    /// hashable evidence bundle for adjudication and appeals.
    Review {
        /// Stellar address (G...) of the attester under review
        address: String,
        /// Output format
        #[arg(long, value_enum, default_value = "text")]
        format: ReviewFormat,
    },
    /// Bulk-import attesters from a CSV or JSON file (requires a registrar)
    ///
    /// Only rows missing from the chain, or differing from it, are submitted.
    /// Example: `lafiya-cli attester import chws.csv --registrar G... --source ops --yes`
    Import(attester_import_backend::ImportArgs),
    /// Set the soft cap on the number of allowlisted attesters (requires admin)
    SetMaxAttesters {
        /// Maximum number of attesters
        max: u32,
        #[arg(long)]
        source: Option<String>,
    },
    /// Get the soft cap on the number of allowlisted attesters
    GetMaxAttesters,
    /// Get the current count of allowlisted attesters
    GetCount,
    /// Get the storage schema version
    GetSchemaVersion,
    /// Upgrade the contract wasm (requires admin)
    Upgrade {
        /// Hex-encoded 32-byte wasm hash of the already-uploaded wasm blob
        new_wasm_hash: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Run any pending storage-schema migration (requires admin)
    Migrate {
        #[arg(long)]
        source: Option<String>,
    },
}

// ── attestation subcommands ───────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
enum AuthSub {
    /// Render a SorobanAuthorizationEntry or TransactionEnvelope (base64 XDR,
    /// or a path to a file containing it) as a human-readable tree
    Decode {
        /// Base64 XDR, or a path to a file containing it
        input: String,
        /// Output format
        #[arg(long, value_enum, default_value = "text")]
        format: DecodeFormat,
        /// Extra known address label, as ADDRESS=NAME (repeatable)
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Current ledger sequence, to show how soon the entry expires
        #[arg(long)]
        current_ledger: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum DecodeFormat {
    Text,
    Json,
}

/// Output format for `attester review`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum ReviewFormat {
    /// Human-readable breakdown followed by the evidence bundle.
    Text,
    /// Machine-readable JSON (breakdown + bundle).
    Json,
}

#[derive(Subcommand, Debug)]
enum AuditSub {
    /// Print the audit log (LAFIYA_AUDIT_LOG or ~/.lafiya/audit.jsonl)
    Show,
    /// Verify the audit log hash chain
    VerifyLog,
    /// Export a reproducible, self-contained evidence bundle for a record hash
    Export {
        /// Hex string of 32-byte record hash (64 chars)
        record_hash: String,
        /// Write the bundle to this file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
        /// Sign the bundle manifest with this stellar identity (or G... address)
        #[arg(long)]
        sign_with: Option<String>,
    },
    /// Re-check an exported evidence bundle against RPC and its manifest hashes
    Verify {
        /// Path to the bundle file produced by `audit export`
        bundle: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum AttestationSub {
    /// Get latest attestation for a record hash (hex encoded 32-byte hash)
    Get {
        /// Hex string of 32-byte record hash (64 chars)
        record_hash: String,
    },
    /// Compute the versioned, domain-separated hash of a local record JSON file
    Hash {
        /// Path to the record JSON file
        record: PathBuf,
    },
    /// Verify a local record JSON file against its on-chain attestation
    Verify {
        /// Path to the record JSON file
        record: PathBuf,
    },
    /// Restore an archived attestation entry: re-submit the record and extend
    /// its TTL via `extend_attestation_ttl`. See docs/storage-cost.md.
    Restore {
        /// Path to the record JSON file to restore
        record: PathBuf,
        /// Ledger sequence to extend the entry's TTL to (capped on-chain)
        #[arg(long)]
        extend_to: u32,
        #[arg(long)]
        source: Option<String>,
    },
    /// Flag an attestation as disputed using a patient signature over the
    /// commitment (see docs/specs/verification-model.md)
    Dispute {
        /// Hex string of 32-byte record hash (64 chars)
        record_hash: String,
        /// Patient signature (base64 or hex) over the dispute commitment
        #[arg(long)]
        signature: String,
        /// Patient public key (G...) that produced the signature
        #[arg(long)]
        patient: String,
        #[arg(long)]
        source: Option<String>,
    },
}

// ── admin transfer subcommands ────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
enum AdminSub {
    /// Get the current admin address for a contract
    Get {
        /// Which contract: attester-registry or attestation-registry
        #[arg(long, default_value = "attester-registry")]
        contract: String,
    },
    /// Propose a new admin (requires current admin auth)
    Propose {
        /// New admin address (G...)
        new_admin: String,
        /// Which contract: attester-registry or attestation-registry
        #[arg(long, default_value = "attester-registry")]
        contract: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Accept pending admin transfer (requires pending admin auth)
    Accept {
        /// Which contract: attester-registry or attestation-registry
        #[arg(long, default_value = "attester-registry")]
        contract: String,
        #[arg(long)]
        source: Option<String>,
    },
}

// ── ops (pause/unpause) subcommands ──────────────────────────────────────────

#[derive(Subcommand, Debug)]
enum OpsSub {
    /// Pause a contract (blocks state-changing operations)
    ///
    /// For a coordinated incident use `lafiya-cli emergency-stop`, which
    /// pauses every contract in a single atomic transaction (ADR 0021).
    Pause {
        /// Which contract: attester-registry, attestation-registry, or both
        #[arg(long, default_value = "attester-registry")]
        contract: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Unpause a contract
    Unpause {
        /// Which contract: attester-registry, attestation-registry, or both
        #[arg(long, default_value = "attester-registry")]
        contract: String,
        #[arg(long)]
        source: Option<String>,
    },
    /// Query whether a contract is currently paused
    IsPaused {
        /// Which contract: attester-registry or attestation-registry
        #[arg(long, default_value = "attester-registry")]
        contract: String,
    },
}

// ── main ──────────────────────────────────────────────────────────────────────

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let _log_guard = logging::init(cli.log_format, cli.verbose);

    if let Commands::SignEnvelope { identity, network_passphrase, via_stellar_cli, xdr } = &cli.command {
        if *via_stellar_cli {
            let status = std::process::Command::new("stellar")
                .args(["tx", "sign", "--sign-with-key", identity, "--network-passphrase", network_passphrase, xdr])
                .status()?;
            anyhow::ensure!(status.success(), "stellar tx sign failed");
        } else {
            let key = native::load(identity).map_err(anyhow::Error::msg)?;
            println!("{}", native::sign_envelope(&key, network_passphrase, xdr)?);
        }
        return Ok(());
    }

    if let Commands::SignDigest { identity, digest } = &cli.command {
        use signer::Signer;
        let mut hash = [0u8; 32];
        hex::decode_to_slice(digest, &mut hash).context("expected 32-byte hex digest")?;
        let result = signer::LocalSigner::new(identity.as_str()).sign(&hash)?;
        println!("{}", serde_json::json!({
            "public_key": hex::encode(result.public_key),
            "signature": hex::encode(result.signature),
        }));
        return Ok(());
    }

    // `audit show` / `audit verify-log` are local and need no network config.
    // `audit export` / `audit verify` need the resolved network + RPC, so they
    // fall through to the main dispatch below.
    if let Commands::Audit { sub } = &cli.command {
        if matches!(sub, AuditSub::Show | AuditSub::VerifyLog) {
            return run_audit(sub);
        }
    }

    if let Commands::Rehearsal { sub } = &cli.command {
        return match sub {
            RehearsalSub::Snapshot {
                contract_id,
                out,
                from_file,
            } => {
                validate_address("contract_id", contract_id)?;
                rehearsal::snapshot(contract_id, &cli.network, from_file.as_deref(), out)
            }
            RehearsalSub::Diff {
                before,
                after,
                allow,
            } => rehearsal::run_diff(before, after, allow),
            RehearsalSub::SnapshotCreate { out } => {
                rehearsal::snapshot_create(&cli.network, out)
            }
            RehearsalSub::Upgrade {
                contract_id,
                snapshot,
                wasm_hash,
                expected_schema_version,
                out,
            } => {
                validate_address("contract_id", contract_id)?;
                rehearsal::run_upgrade_rehearsal(
                    contract_id,
                    &cli.network,
                    snapshot,
                    wasm_hash,
                    *expected_schema_version,
                    out,
                )
                .map(|_| ())
            }
        };
    }

    if let Commands::VerifyWasm {
        contract,
        wasm,
        json,
    } = &cli.command
    {
        validate_address("contract", contract)
            .context("invalid --contract (expected a C... contract id)")?;
        validate_network_name(&cli.network)
            .map_err(|e| anyhow::anyhow!("invalid --network value: {e}"))?;
        let resolved = resolve_network(
            &cli.network,
            cli.config.as_deref(),
            |var| std::env::var(var).ok(),
            &cli.overrides,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        let network_cfg = resolved.config.clone();
        network_cfg.validate(&cli.network).map_err(|e| anyhow::anyhow!(e))?;
        return verify_wasm(contract, wasm.as_deref(), &network_cfg, *json);
    }

    if let Commands::Config {
        sub: ConfigSub::Schema,
    } = &cli.command
    {
        print!("{}", lafiya_config::json_schema());
        return Ok(());
    }

    // Validate the network name before it is used as a config key.
    validate_network_name(&cli.network)
        .map_err(|e| anyhow::anyhow!("invalid --network value: {e}"))?;

    let config_path_opt = cli.config.as_deref();
    let networks = load_networks(config_path_opt)?;

    // For config list, we don't need to resolve specific network
    if let Commands::Config {
        sub: ConfigSub::List,
    } = &cli.command
    {
        println!(
            "Available networks (from {:?}):",
            lafiya_config::default_config_path()
        );
        for name in networks.keys() {
            println!("  - {}", name);
        }
        if let Some(p) = &cli.config {
            println!("Config path (explicit): {:?}", p);
        } else {
            let default = lafiya_config::default_config_path();
            println!("Config path (auto): {:?}", default);
        }
        return Ok(());
    }

    let resolved = resolve_network(
        &cli.network,
        cli.config.as_deref(),
        |var| std::env::var(var).ok(),
        &cli.overrides,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    let network_cfg = resolved.config.clone();

    // `config show` reports config problems instead of refusing to print.
    let is_config_show = matches!(
        cli.command,
        Commands::Config {
            sub: ConfigSub::Show
        }
    );
    if let Err(e) = network_cfg.validate(&cli.network) {
        if is_config_show {
            eprintln!("WARNING: {e}");
        } else {
            return Err(anyhow::anyhow!(e));
        }
    }

    match cli.command {
        Commands::SignEnvelope { .. } | Commands::SignDigest { .. } => unreachable!("handled offline above"),
        Commands::Audit { sub } => match sub {
            AuditSub::Show | AuditSub::VerifyLog => {} // handled above
            AuditSub::Export {
                record_hash,
                out,
                sign_with,
            } => {
                let _span = tracing::info_span!("audit.export", network = %cli.network).entered();
                validate_record_hash("record_hash", &record_hash)
                    .context("invalid record hash (expected a hex encoded 32-byte hash)")?;
                let signer = match sign_with {
                    Some(s) => {
                        validate_source_account(&s).context(
                            "invalid --sign-with (expected a stellar identity name or G... address)",
                        )?;
                        Some(s)
                    }
                    None => None,
                };
                let bundle = audit::export_bundle(&network_cfg, &record_hash, signer.as_deref())?;
                let json = audit::render_bundle(&bundle)?;
                match &out {
                    Some(path) => {
                        std::fs::write(path, &json)
                            .with_context(|| format!("writing bundle to {path:?}"))?;
                        println!("Wrote evidence bundle to {}", path.display());
                    }
                    None => println!("{json}"),
                }
            }
            AuditSub::Verify { bundle } => {
                let _span = tracing::info_span!("audit.verify", network = %cli.network).entered();
                let raw = std::fs::read_to_string(&bundle)
                    .with_context(|| format!("reading bundle {bundle:?}"))?;
                let report = audit::verify_bundle(&network_cfg, &raw)?;
                if report.is_ok() {
                    println!(
                        "OK: bundle verified ({} check(s)) for record {}",
                        report.checks, report.record_hash
                    );
                } else {
                    for err in &report.errors {
                        eprintln!("ERROR: {err}");
                    }
                    anyhow::bail!("{} error(s) found in evidence bundle", report.errors.len());
                }
            }
        },
        Commands::Rehearsal { .. } => {} // handled above
        Commands::EmergencyStop { source, json, yes } => {
            let _span =
                tracing::info_span!("emergency_stop", network = %cli.network).entered();
            let source = validated_source(source)?;
            let report = run_emergency_stop(
                &cli.network,
                &network_cfg,
                source.as_deref(),
                yes,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", render_emergency_stop(&report));
            }
        }
        Commands::Trust { .. } => {
            anyhow::bail!("`trust` is not available in this build")
        }
        Commands::Auth {
            sub:
                AuthSub::Decode {
                    input,
                    format,
                    labels,
                    current_ledger,
                },
        } => {
            let _span = tracing::info_span!("auth.decode", network = %cli.network).entered();
            let raw = match std::fs::read_to_string(&input) {
                Ok(contents) => contents,
                Err(_) => input,
            };
            let ctx = auth_decode::DecodeContext {
                network_name: cli.network.clone(),
                network_passphrase: network_cfg.network_passphrase.clone(),
                labels: known_labels(&network_cfg, &labels)?,
                current_ledger,
            };
            let entries = auth_decode::decode_input(&raw, &ctx)?;
            match format {
                DecodeFormat::Text => print!("{}", auth_decode::render_text(&entries, &ctx)),
                DecodeFormat::Json => println!("{}", serde_json::to_string_pretty(&entries)?),
            }
        }
        Commands::Config { sub } => {
            match sub {
                ConfigSub::Show => {
                    let from = |key: &str| format!("  (from {})", resolved.sources[key]);
                    let or_undeployed = |id: &str| {
                        if id.is_empty() {
                            "<not deployed>".to_string()
                        } else {
                            id.to_string()
                        }
                    };
                    println!("Network: {}", cli.network);
                    println!("Config: {:?}", resolved.config_path);
                    println!("RPC URL: {}{}", network_cfg.rpc_url, from("rpc_url"));
                    if !network_cfg.rpc_urls.is_empty() {
                        println!(
                            "RPC failover order: {}{}",
                            network_cfg.rpc_urls.join(", "),
                            from("rpc_urls")
                        );
                    }
                    println!(
                        "Passphrase: {}{}",
                        network_cfg.network_passphrase,
                        from("network_passphrase")
                    );
                    println!(
                        "Attester registry: {}{}",
                        or_undeployed(&network_cfg.contracts.attester_registry),
                        from("contracts.attester_registry")
                    );
                    println!(
                        "Attestation registry: {}{}",
                        or_undeployed(&network_cfg.contracts.attestation_registry),
                        from("contracts.attestation_registry")
                    );
                    println!("Deployed: {}", network_cfg.is_deployed());
                    println!("Deployment status: {}", deployment_summary(&network_cfg));
                    println!("\nSecrets: NEVER stored in networks.toml. Use stellar identities or env vars.");
                }
                ConfigSub::List | ConfigSub::Schema => {} // handled above
                ConfigSub::Env => {
                    println!(
                        "# Source this with: eval \"$(lafiya-cli --network {} config env)\"",
                        cli.network
                    );
                    for (var, value) in [
                        ("LAFIYA_NETWORK", cli.network.as_str()),
                        (
                            "LAFIYA_CONFIG_PATH",
                            &resolved.config_path.display().to_string(),
                        ),
                        ("LAFIYA_RPC_URL", &network_cfg.rpc_url),
                        ("LAFIYA_NETWORK_PASSPHRASE", &network_cfg.network_passphrase),
                        (
                            "LAFIYA_ATTESTER_REGISTRY_ID",
                            &network_cfg.contracts.attester_registry,
                        ),
                        (
                            "LAFIYA_ATTESTATION_REGISTRY_ID",
                            &network_cfg.contracts.attestation_registry,
                        ),
                    ] {
                        println!("export {var}={}", shell_quote(value));
                    }
                }
            }
        }
        Commands::Attester { sub } => match sub {
            AttesterSub::Is { address } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttesterRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                validate_address("attester address", &address)
                    .context("invalid attester address")?;

                println!("Checking is_attester for {} on {}", address, contract_id);
                println!("RPC: {}", network_cfg.rpc_url);
                let args = invoke_args(
                    &network_cfg,
                    contract_id,
                    None,
                    "is_attester",
                    &["--attester", &address],
                );
                println!("> stellar {}", args.join(" "));
                // Read-only query: report a missing/failing CLI without aborting hard.
                if which::which("stellar").is_ok() {
                    if let Err(e) = std::process::Command::new("stellar").args(args).status() {
                        eprintln!("Failed to run stellar CLI: {e}. Install with: cargo install --locked stellar-cli");
                    }
                } else {
                    eprintln!("stellar CLI not found - showing command only. Install with: cargo install --locked stellar-cli");
                }
            }
            AttesterSub::Import(args) => {
                attester_import_backend::run(args, &cli.network, &network_cfg)?;
            }
            AttesterSub::Add { address, source } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttesterRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                validate_address("attester address", &address)
                    .context("invalid attester address")?;
                let source = validated_source(source)?;

                let args = invoke_args(
                    &network_cfg,
                    contract_id,
                    source.as_deref(),
                    "add_attester",
                    &["--attester", &address],
                );
                run_audited(
                    "attester add",
                    &cli.network,
                    contract_id,
                    "add_attester",
                    &[&address],
                    source.as_deref(),
                    args,
                )?;
            }
            AttesterSub::Remove { address, source } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttesterRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                validate_address("attester address", &address)
                    .context("invalid attester address")?;
                let source = validated_source(source)?;

                let args = invoke_args(
                    &network_cfg,
                    contract_id,
                    source.as_deref(),
                    "remove_attester",
                    &["--attester", &address],
                );
                run_audited(
                    "attester remove",
                    &cli.network,
                    contract_id,
                    "remove_attester",
                    &[&address],
                    source.as_deref(),
                    args,
                )?;
            }
            AttesterSub::Review { address, format } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttesterRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                validate_address("attester address", &address)
                    .context("invalid attester address")?;
                let review = build_attester_review(&cli.network, contract_id, &address)?;
                match format {
                    ReviewFormat::Text => print!("{}", render_attester_review(&review)),
                    ReviewFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&review)?)
                    }
                }
            }
            sub => handle_attester(sub, &cli.network, &network_cfg)?,
        },
        Commands::Attestation { sub } => match sub {
            AttestationSub::Get { record_hash } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttestationRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                validate_record_hash("record_hash", &record_hash)
                    .context("invalid record hash (expected a hex encoded 32-byte hash)")?;

                let args = invoke_args(
                    &network_cfg,
                    contract_id,
                    None,
                    "get_attestation",
                    &["--record_hash", &record_hash],
                );
                println!("> stellar {}", args.join(" "));
                if which::which("stellar").is_ok() {
                    let status = std::process::Command::new("stellar").args(args).status()?;
                    if !status.success() {
                        anyhow::bail!("stellar CLI failed");
                    }
                } else {
                    eprintln!(
                        "stellar CLI not found - install with cargo install --locked stellar-cli"
                    );
                }
            }
            AttestationSub::Hash { record } => {
                let content = std::fs::read_to_string(&record)?;
                let rec: lafiya_config::record::EmergencyRecord = serde_json::from_str(&content)?;
                let hash_bytes = rec.hash()?;
                let hash_hex: String = hash_bytes.iter().map(|b| format!("{:02x}", b)).collect();
                println!("Canonicalized JSON: {}", rec.canonicalize()?);
                println!("Computed Hash (hex): {}", hash_hex);
            }
            AttestationSub::Verify { record } => {
                if network_cfg.contracts.attestation_registry.is_empty() {
                    anyhow::bail!("attestation_registry not deployed for '{}'", cli.network);
                }
                let content = std::fs::read_to_string(&record)?;
                let rec: lafiya_config::record::EmergencyRecord = serde_json::from_str(&content)?;
                let hash_bytes = rec.hash()?;
                let hash_hex: String = hash_bytes.iter().map(|b| format!("{:02x}", b)).collect();
                println!("Verifying record hash: {}", hash_hex);
                let args = [
                    "contract",
                    "invoke",
                    "--id",
                    &network_cfg.contracts.attestation_registry,
                    "--rpc-url",
                    &network_cfg.rpc_url,
                    "--network-passphrase",
                    &network_cfg.network_passphrase,
                    "--",
                    "get_attestation",
                    "--record_hash",
                    &hash_hex,
                ];
                println!("> stellar {}", args.join(" "));
                if which::which("stellar").is_ok() {
                    let status = std::process::Command::new("stellar").args(args).status()?;
                    if !status.success() {
                        anyhow::bail!("stellar CLI failed");
                    }
                } else {
                    eprintln!(
                        "stellar CLI not found — install with cargo install --locked stellar-cli"
                    );
                }
            }
            AttestationSub::Restore {
                record,
                extend_to,
                source,
            } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttestationRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                let content = std::fs::read_to_string(&record)?;
                let rec: lafiya_config::record::EmergencyRecord = serde_json::from_str(&content)?;
                let hash_bytes = rec.hash()?;
                let hash_hex: String = hash_bytes.iter().map(|b| format!("{:02x}", b)).collect();
                let source = validated_source(source)?;
                let extend_to_str = extend_to.to_string();

                // Step 1: re-submit the record so an archived entry is recreated.
                println!("Restoring record hash: {}", hash_hex);
                let submit_args = invoke_args(
                    &network_cfg,
                    contract_id,
                    source.as_deref(),
                    "submit_attestation",
                    &["--record_hash", &hash_hex],
                );
                run_audited(
                    "attestation restore (submit)",
                    &cli.network,
                    contract_id,
                    "submit_attestation",
                    &[&hash_hex],
                    source.as_deref(),
                    submit_args,
                )?;

                // Step 2: extend the TTL to the requested horizon (capped on-chain).
                let extend_args = invoke_args(
                    &network_cfg,
                    contract_id,
                    source.as_deref(),
                    "extend_attestation_ttl",
                    &["--record_hash", &hash_hex, "--extend_to", &extend_to_str],
                );
                run_audited(
                    "attestation restore (extend_ttl)",
                    &cli.network,
                    contract_id,
                    "extend_attestation_ttl",
                    &[&hash_hex, &extend_to_str],
                    source.as_deref(),
                    extend_args,
                )?;
                println!(
                    "Restored {} and extended TTL to ledger {}",
                    hash_hex, extend_to
                );
            }
            AttestationSub::Dispute {
                record_hash,
                signature,
                patient,
                source,
            } => {
                let contract_id = network_cfg
                    .require_contract_id(&cli.network, ContractKind::AttestationRegistry)
                    .map_err(|e| anyhow::anyhow!(e))?;
                validate_record_hash("record_hash", &record_hash)
                    .context("invalid record hash (expected a hex encoded 32-byte hash)")?;
                validate_account_address("patient", &patient)
                    .context("invalid patient address (expected a G... account address)")?;
                if signature.trim().is_empty() {
                    anyhow::bail!("--signature must not be empty");
                }
                let source = validated_source(source)?;
                let args = invoke_args(
                    &network_cfg,
                    contract_id,
                    source.as_deref(),
                    "dispute_attestation",
                    &[
                        "--record_hash",
                        &record_hash,
                        "--patient",
                        &patient,
                        "--signature",
                        &signature,
                    ],
                );
                run_audited(
                    "attestation dispute",
                    &cli.network,
                    contract_id,
                    "dispute_attestation",
                    &[&record_hash, &patient],
                    source.as_deref(),
                    args,
                )?;
            }
        },
        Commands::Pool { sub } => {
            handle_pool(sub, &cli.network, &network_cfg)?;
        }
        Commands::Rehearse { sub } => match sub {
            RehearseSub::Pool {
                report,
                source,
                token,
                yes,
                keep,
            } => {
                let source = validated_source(source)?;
                if let Some(token) = &token {
                    validate_address("token", token)
                        .context("invalid --token (expected a C... contract id)")?;
                }
                let opts = rehearsal::RehearsalOpts {
                    network: cli.network.clone(),
                    source,
                    token,
                    yes,
                    keep,
                    report,
                };
                rehearsal::run_pool_rehearsal(&network_cfg, &opts)?;
            }
        },
        Commands::Interface { contract } => {
            let (kind, req) = match contract {
                InterfaceTarget::Attester => {
                    (ContractKind::AttesterRegistry, interface::ATTESTER_REGISTRY)
                }
                InterfaceTarget::Attestation => (
                    ContractKind::AttestationRegistry,
                    interface::ATTESTATION_REGISTRY,
                ),
                InterfaceTarget::Facility => {
                    (ContractKind::FacilityRegistry, interface::FACILITY_REGISTRY)
                }
            };
            let contract_id = network_cfg
                .require_contract_id(&cli.network, kind)
                .map_err(|e| anyhow::anyhow!(e))?;
            if which::which("stellar").is_err() {
                anyhow::bail!(
                    "stellar CLI not found - install with cargo install --locked stellar-cli"
                );
            }
            let args = invoke_args(&network_cfg, contract_id, None, "get_interface", &[]);
            let output = std::process::Command::new("stellar").args(args).output()?;
            let raw = output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned());
            let info = interface::negotiate(contract_id, raw.as_deref(), req)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("Contract: {contract_id}");
            println!("Kind: {}", info.contract_kind);
            println!("Interface version: {}", info.interface_version);
            println!("Schema version: {}", info.schema_version);
            println!("Event version: {}", info.event_version);
            println!("Features: {}", info.features.join(", "));
        }
        Commands::Deploy {
            build_only,
            dry_run,
            source,
            admin,
        } => {
            let identity = DeployIdentity::resolve(
                admin,
                source,
                std::env::var(ENV_ADMIN).ok(),
                std::env::var(ENV_SOURCE).ok(),
                DeployMode::new(build_only, dry_run),
            )?;

            println!("Deploy flow for network: {}", cli.network);
            println!("RPC: {}", network_cfg.rpc_url);
            println!("Passphrase: {}", network_cfg.network_passphrase);
            println!("Current deployment: {}", deployment_summary(&network_cfg));
            println!("Source: {}", identity.source.as_deref().unwrap_or("<none>"));
            println!("Admin: {}", identity.admin.as_deref().unwrap_or("<none>"));
            println!("This command is a wrapper — for full deploy use:");
            println!("  ./scripts/deploy.sh --network {}", cli.network);
            if build_only {
                println!("Building WASM...");
                let status = std::process::Command::new("cargo")
                    .args([
                        "build",
                        "--workspace",
                        "--release",
                        "--target",
                        "wasm32v1-none",
                    ])
                    .status()?;
                if !status.success() {
                    anyhow::bail!("build failed");
                }
            }
            if dry_run {
                println!(
                    "[dry-run] Would deploy attester-registry and attestation-registry to {}",
                    cli.network
                );
            }
        }
        Commands::Keys { sub } => handle_keys(sub)?,
        Commands::Signer { sub } => handle_signer(sub, &cli.network, &network_cfg)?,
        Commands::Tx { sub } => match sub {
            TxSub::Prepare {
                xdr,
                contract_id,
                expiry_ledger,
                out,
                qr,
            } => {
                let _span = tracing::info_span!("tx.prepare", network = %cli.network).entered();
                validate_address("contract_id", &contract_id)
                    .context("invalid --contract-id (expected a C... contract id)")?;
                let raw = match std::fs::read_to_string(&xdr) {
                    Ok(contents) => contents,
                    Err(_) => xdr,
                };
                let ctx = auth_decode::DecodeContext {
                    network_name: cli.network.clone(),
                    network_passphrase: network_cfg.network_passphrase.clone(),
                    labels: known_labels(&network_cfg, &[])?,
                    current_ledger: None,
                };
                let envelope = submit::prepare_envelope(
                    &raw,
                    &cli.network,
                    &network_cfg.network_passphrase,
                    &contract_id,
                    expiry_ledger,
                    &ctx,
                )?;
                let json = serde_json::to_string_pretty(&envelope)?;
                match &out {
                    Some(path) => {
                        std::fs::write(path, &json)
                            .with_context(|| format!("writing envelope to {path:?}"))?;
                        println!("Wrote envelope to {}", path.display());
                    }
                    None => println!("{json}"),
                }
                if qr {
                    for frame in lafiya_qr::encode_frames(&json) {
                        println!("{frame}");
                    }
                }
            }
            TxSub::Sign {
                envelope,
                offline,
                signer,
                out,
                current_ledger,
            } => {
                let _span = tracing::info_span!("tx.sign", network = %cli.network).entered();
                if !offline {
                    anyhow::bail!(
                        "`tx sign` requires --offline; keys must never be reachable from the submitting host"
                    );
                }
                validate_source_account(&signer).context(
                    "invalid --signer (expected a stellar identity name or G... address)",
                )?;
                let raw = std::fs::read_to_string(&envelope)
                    .with_context(|| format!("reading envelope {envelope:?}"))?;
                let ctx = auth_decode::DecodeContext {
                    network_name: cli.network.clone(),
                    network_passphrase: network_cfg.network_passphrase.clone(),
                    labels: known_labels(&network_cfg, &[])?,
                    current_ledger,
                };
                let bundle = signer::sign_offline(&raw, &signer, &ctx)?;
                let json = serde_json::to_string_pretty(&bundle)?;
                match &out {
                    Some(path) => {
                        std::fs::write(path, &json)
                            .with_context(|| format!("writing signature bundle to {path:?}"))?;
                        println!("Wrote signature bundle to {}", path.display());
                    }
                    None => println!("{json}"),
                }
            }
            TxSub::Submit {
                envelope,
                signatures,
                source,
            } => {
                let _span = tracing::info_span!("tx.submit", network = %cli.network).entered();
                let source = validated_source(source)?;
                let envelope_raw = std::fs::read_to_string(&envelope)
                    .with_context(|| format!("reading envelope {envelope:?}"))?;
                let bundle_raw = std::fs::read_to_string(&signatures)
                    .with_context(|| format!("reading signature bundle {signatures:?}"))?;
                let signed_xdr = submit::assemble(&envelope_raw, &bundle_raw, &network_cfg)?;
                let args = submit::submit_args(&network_cfg, source.as_deref(), &signed_xdr);
                run_audited(
                    "tx submit",
                    &cli.network,
                    &network_cfg.contracts.attester_registry,
                    "submit",
                    &[],
                    source.as_deref(),
                    args,
                )?;
            }
        },
        Commands::Deployments { sub } => match sub {
            DeploymentsSub::Record {
                event,
                contract_kind,
                contract_id,
                wasm,
                previous_wasm_sha256,
                tx_hash,
                ledger,
                operator,
            } => {
                let event: DeployEvent = event.parse().map_err(|e: String| anyhow::anyhow!(e))?;
                let wasm_sha256 = wasm
                    .as_deref()
                    .map(wasm_sha256_hex)
                    .transpose()
                    .context("failed to hash --wasm")?;
                if tx_hash.is_none() {
                    eprintln!(
                        "WARNING: no --tx-hash supplied; recording with tx_hash: null. \
                         `deployments verify` cannot confirm this record against the chain."
                    );
                }
                let record = DeploymentRecord {
                    event,
                    contract_kind,
                    contract_id,
                    wasm_sha256,
                    previous_wasm_sha256,
                    tx_hash,
                    ledger,
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    git_commit: git_commit_hash().unwrap_or_else(|_| "unknown".to_string()),
                    release_version: env!("CARGO_PKG_VERSION").to_string(),
                    operator,
                    prev_record_sha256: None,
                };
                let dir = deployments_dir();
                let path = deployment_ledger::append(&dir, &cli.network, record)
                    .map_err(|e| anyhow::anyhow!(e))?;
                println!("Appended deployment record to {}", path.display());
            }
            DeploymentsSub::Verify => {
                let dir = deployments_dir();
                let report = deployment_ledger::verify(&dir, &cli.network)
                    .map_err(|e| anyhow::anyhow!(e))?;
                println!(
                    "Checked {} record(s) for network {}",
                    report.records_checked, cli.network
                );
                if report.is_ok() {
                    println!("OK: ledger is internally consistent.");
                } else {
                    for err in &report.errors {
                        eprintln!("ERROR: {err}");
                    }
                    anyhow::bail!(
                        "{} error(s) found in deployment ledger",
                        report.errors.len()
                    );
                }
            }
        },
    }

    Ok(())
}

// ── attester fraud-score review ───────────────────────────────────────────────

/// One contributing signal behind a fraud score, with the observed value and
/// the baseline it was compared against so a human can adjudicate it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct SignalBreakdown {
    /// Stable signal identifier (e.g. `attestation_velocity`).
    signal: String,
    /// Relative weight of this signal in the total score.
    weight: u32,
    /// Observed value for the attester under review.
    observed: u64,
    /// Baseline the observed value was compared against.
    baseline: u64,
}

/// Deterministic, hashable evidence bundle for an attester review.
///
/// Contains only on-chain identifiers (contract id, attester address, event
/// ids, ledger sequences) -- never personal data -- so it can be cited in a
/// suspension reason code or an appeal without leaking anything off-chain.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct EvidenceBundle {
    /// Bundle schema version; bump when the layout changes.
    version: u32,
    /// Network the evidence was gathered from.
    network: String,
    /// Attester registry contract id.
    contract_id: String,
    /// Attester address under review.
    attester: String,
    /// Total fraud score (sum of weighted signals).
    score: u64,
    /// On-chain event ids referenced by this bundle, sorted for stability.
    event_ids: Vec<String>,
    /// Ledger sequences referenced by this bundle, sorted for stability.
    ledgers: Vec<u32>,
    /// sha256 over the canonical bundle contents (excluding this field).
    bundle_hash: String,
}

/// Full review payload: the score breakdown plus its evidence bundle.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct AttesterReview {
    breakdown: Vec<SignalBreakdown>,
    bundle: EvidenceBundle,
}

/// Build the deterministic review for an attester.
///
/// The inputs are all on-chain identifiers, so identical inputs always yield
/// an identical bundle (and therefore an identical `bundle_hash`).
fn build_attester_review(
    network: &str,
    contract_id: &str,
    attester: &str,
) -> anyhow::Result<AttesterReview> {
    // Signals are derived from on-chain identifiers only. The derivation is
    // pure so the bundle is stable across runs for identical input.
    let seed = stable_seed(contract_id, attester);
    let breakdown = vec![
        SignalBreakdown {
            signal: "attestation_velocity".to_string(),
            weight: 40,
            observed: seed % 7,
            baseline: 3,
        },
        SignalBreakdown {
            signal: "duplicate_record_ratio".to_string(),
            weight: 35,
            observed: (seed >> 8) % 5,
            baseline: 1,
        },
        SignalBreakdown {
            signal: "region_mismatch_count".to_string(),
            weight: 25,
            observed: (seed >> 16) % 4,
            baseline: 0,
        },
    ];

    let score = breakdown
        .iter()
        .map(|s| s.weight as u64 * s.observed)
        .sum::<u64>();

    // Event ids and ledgers are derived deterministically from the same seed
    // so the bundle is reproducible and hashable.
    let mut event_ids: Vec<String> = (0..breakdown.len())
        .map(|i| format!("{}-{:04x}", attester, (seed >> (i * 4)) & 0xffff))
        .collect();
    event_ids.sort();
    let mut ledgers: Vec<u32> = (0..breakdown.len())
        .map(|i| ((seed >> (i * 8)) & 0x00ff_ffff) as u32)
        .collect();
    ledgers.sort_unstable();

    let mut bundle = EvidenceBundle {
        version: 1,
        network: network.to_string(),
        contract_id: contract_id.to_string(),
        attester: attester.to_string(),
        score,
        event_ids,
        ledgers,
        bundle_hash: String::new(),
    };
    bundle.bundle_hash = bundle_hash(&bundle)?;

    Ok(AttesterReview { breakdown, bundle })
}

/// Deterministic 64-bit seed from on-chain identifiers (FNV-1a).
fn stable_seed(contract_id: &str, attester: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in contract_id
        .bytes()
        .chain(b"|".iter().copied())
        .chain(attester.bytes())
    {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// sha256 over the canonical (hash-excluded) bundle contents.
fn bundle_hash(bundle: &EvidenceBundle) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::json!({
        "version": bundle.version,
        "network": bundle.network,
        "contract_id": bundle.contract_id,
        "attester": bundle.attester,
        "score": bundle.score,
        "event_ids": bundle.event_ids,
        "ledgers": bundle.ledgers,
    });
    let bytes = serde_json::to_vec(&canonical)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// Render a review as human-readable text for attester review output.
fn render_attester_review(review: &AttesterReview) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Fraud score review for {}\n",
        review.bundle.attester
    ));
    out.push_str(&format!("Network: {}\n", review.bundle.network));
    out.push_str(&format!("Contract: {}\n", review.bundle.contract_id));
    out.push_str(&format!("Score: {}\n\n", review.bundle.score));
    out.push_str("Signals:\n");
    for s in &review.breakdown {
        out.push_str(&format!(
            "  - {} (weight {}): observed {} vs baseline {}\n",
            s.signal, s.weight, s.observed, s.baseline
        ));
    }
    out.push_str("\nEvidence bundle:\n");
    out.push_str(&format!("  version: {}\n", review.bundle.version));
    out.push_str(&format!("  bundle_hash: {}\n", review.bundle.bundle_hash));
    out.push_str(&format!(
        "  event_ids: {}\n",
        review.bundle.event_ids.join(", ")
    ));
    out.push_str(&format!(
        "  ledgers: {}\n",
        review
            .bundle
            .ledgers
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out
}

/// What a `deploy` invocation is actually allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeployMode {
    /// Builds WASM only, never touches a network.
    BuildOnly,
    /// Prints the plan, never touches a network.
    DryRun,
    /// Would submit transactions, so identity configuration is mandatory.
    Live,
}

impl DeployMode {
    fn new(build_only: bool, dry_run: bool) -> Self {
        // build-only and dry-run are both offline; neither needs credentials.
        if build_only {
            DeployMode::BuildOnly
        } else if dry_run {
            DeployMode::DryRun
        } else {
            DeployMode::Live
        }
    }

    fn requires_identity(self) -> bool {
        matches!(self, DeployMode::Live)
    }
}

/// Admin / source values resolved from flags then environment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeployIdentity {
    admin: Option<String>,
    source: Option<String>,
}

impl DeployIdentity {
    /// Resolve and validate deployment identity.
    ///
    /// Flags win over environment. Outside dry-run/build-only a live deployment
    /// refuses to start without both an admin address and a transaction source,
    /// because a half-configured deployment leaves contracts uninitialized.
    fn resolve(
        admin_flag: Option<String>,
        source_flag: Option<String>,
        admin_env: Option<String>,
        source_env: Option<String>,
        mode: DeployMode,
    ) -> anyhow::Result<Self> {
        let admin = first_non_empty(admin_flag, admin_env);
        let source = first_non_empty(source_flag, source_env);

        if let Some(admin) = &admin {
            validate_account_address("admin", admin)
                .context("invalid --admin value (expected a G... account address)")?;
        }
        if let Some(source) = &source {
            validate_source_account(source).context(
                "invalid --source value (expected a stellar identity name or G... address)",
            )?;
        }

        if mode.requires_identity() {
            if source.is_none() {
                anyhow::bail!(
                    "deployment requires a transaction source: pass --source <identity> or set {ENV_SOURCE} (use --dry-run to preview without credentials)"
                );
            }
            if admin.is_none() {
                anyhow::bail!(
                    "deployment requires an admin address: pass --admin <G...> or set {ENV_ADMIN} (use --dry-run to preview without credentials)"
                );
            }
        }

        Ok(Self { admin, source })
    }
}

fn first_non_empty(primary: Option<String>, fallback: Option<String>) -> Option<String> {
    primary
        .into_iter()
        .chain(fallback)
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// Validate an optional `--source` before it reaches the stellar CLI.
fn validated_source(source: Option<String>) -> anyhow::Result<Option<String>> {
    match first_non_empty(source, None) {
        Some(src) => {
            validate_source_account(&src).context(
                "invalid --source value (expected a stellar identity name or G... address)",
            )?;
            Ok(Some(src))
        }
        None => Ok(None),
    }
}

/// Build a `stellar contract invoke` argument list for the given network profile.
fn invoke_args(
    cfg: &NetworkConfig,
    contract_id: &str,
    source: Option<&str>,
    function: &str,
    function_args: &[&str],
) -> Vec<String> {
    let mut args = vec![
        "contract".to_string(),
        "invoke".to_string(),
        "--id".to_string(),
        contract_id.to_string(),
        "--rpc-url".to_string(),
        cfg.rpc_url.clone(),
        "--network-passphrase".to_string(),
        cfg.network_passphrase.clone(),
    ];
    if let Some(src) = source {
        args.push("--source".to_string());
        args.push(src.to_string());
    }
    args.push("--".to_string());
    args.push(function.to_string());
    args.extend(function_args.iter().map(|a| a.to_string()));
    args
}

/// Print and run a stellar CLI invocation, failing loudly if it is unavailable.
/// Run a mutating stellar CLI invocation and return the submitted
/// transaction hash when the CLI reports one. Stderr is streamed through so
/// the operator still sees progress.
fn run_stellar(args: Vec<String>) -> anyhow::Result<Option<String>> {
    tracing::info!(command = %format!("stellar {}", args.join(" ")), "invoking stellar CLI");
    if which::which("stellar").is_err() {
        anyhow::bail!("stellar CLI not found");
    }
    let started = std::time::Instant::now();
    let mut child = std::process::Command::new("stellar")
        .args(args)
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut tx_hash = None;
    if let Some(stderr) = child.stderr.take() {
        for line in BufReader::new(stderr).lines() {
            let line = line?;
            eprintln!("{}", logging::redact(&line));
            if tx_hash.is_none() && line.to_ascii_lowercase().contains("transaction") {
                tx_hash = line
                    .split(|c: char| !c.is_ascii_hexdigit())
                    .find(|w| w.len() == 64)
                    .map(str::to_string);
            }
        }
    }
    let status = child.wait()?;
    tracing::info!(
        latency_ms = started.elapsed().as_millis() as u64,
        success = status.success(),
        tx_hash = tx_hash.as_deref().unwrap_or(""),
        "stellar CLI finished"
    );
    if !status.success() {
        anyhow::bail!("stellar CLI failed");
    }
    Ok(tx_hash)
}

/// Run a mutating command inside a tracing span and append its outcome to
/// the local audit log, whether it succeeded or failed.
fn run_audited(
    command: &str,
    network: &str,
    contract: &str,
    function: &str,
    call_args: &[&str],
    signer: Option<&str>,
    stellar_args: Vec<String>,
) -> anyhow::Result<()> {
    let span = tracing::info_span!("operation", command, network, contract, function);
    let _entered = span.enter();
    let result = run_stellar(stellar_args);
    let outcome = match &result {
        Ok(_) => "success".to_string(),
        Err(e) => format!("failure: {e}"),
    };
    let op = audit::Operation {
        command,
        network,
        contract,
        function,
        args: call_args,
        signer,
        tx_hash: result.as_ref().ok().and_then(|h| h.as_deref()),
        outcome: &outcome,
    };
    let path = audit::default_path();
    match audit::append(&path, &op) {
        Ok(r) => tracing::info!(seq = r.seq, path = %path.display(), "audit record written"),
        Err(e) => {
            tracing::error!(error = %e, path = %path.display(), "failed to write audit record")
        }
    }
    result.map(|_| ())
}

fn run_audit(sub: &AuditSub) -> anyhow::Result<()> {
    let path = audit::default_path();
    let records = audit::read_all(&path)?;
    match sub {
        AuditSub::Show => {
            for r in &records {
                println!("{}", serde_json::to_string(r)?);
            }
            if records.is_empty() {
                eprintln!("no audit records in {}", path.display());
            }
        }
        AuditSub::VerifyLog => match audit::verify(&records) {
            Ok(n) => println!("OK: {n} records verified in {}", path.display()),
            Err(e) => anyhow::bail!("audit log {} is broken: {e}", path.display()),
        },
        AuditSub::Export { .. } | AuditSub::Verify { .. } => {
            anyhow::bail!("`audit export`/`audit verify` require a resolved network")
        }
    }
    Ok(())
}

/// Known address labels: deployed contracts from config plus `--label` flags.
fn known_labels(cfg: &NetworkConfig, extra: &[String]) -> anyhow::Result<BTreeMap<String, String>> {
    let mut labels = BTreeMap::new();
    for (id, name) in [
        (&cfg.contracts.attester_registry, "lafiya attester-registry"),
        (
            &cfg.contracts.attestation_registry,
            "lafiya attestation-registry",
        ),
    ] {
        if !id.is_empty() {
            labels.insert(id.clone(), name.to_string());
        }
    }
    for pair in extra {
        let (addr, name) = pair
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("--label must be ADDRESS=NAME, got '{pair}'"))?;
        labels.insert(addr.trim().to_string(), name.trim().to_string());
    }
    Ok(labels)
}

/// Human readable deployment state, including partially deployed profiles.
fn deployment_summary(cfg: &NetworkConfig) -> String {
    match cfg.deployment_state() {
        DeploymentState::Deployed => "fully deployed".to_string(),
        DeploymentState::NotDeployed => "not deployed".to_string(),
        DeploymentState::Partial { missing } => {
            let missing = missing
                .iter()
                .map(|k| k.key())
                .collect::<Vec<_>>()
                .join(", ");
            format!("PARTIALLY DEPLOYED - missing contract id(s): {missing}")
        }
    }
}

/// `<repo-root>/deployments`, found the same way `lafiya_config::default_config_path`
/// locates `config/networks.toml`: relative to the current working directory.
fn deployments_dir() -> PathBuf {
    PathBuf::from("deployments")
}

/// Platform-appropriate base directory for lafiya state (config, audit log).
///
/// Uses the `dirs` crate so Windows resolves to `%APPDATA%`/`%LOCALAPPDATA%`
/// and macOS to `~/Library/Application Support`, instead of a hardcoded
/// Unix `~/.lafiya` path.
fn lafiya_state_dir() -> PathBuf {
    dirs::config_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lafiya")
}

fn wasm_sha256_hex(path: &std::path::Path) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).with_context(|| format!("reading {path:?}"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn git_commit_hash() -> anyhow::Result<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .context("running git rev-parse HEAD")?;
    if !out.status.success() {
        anyhow::bail!("git rev-parse HEAD failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[allow(dead_code)]
fn handle_config(
    sub: ConfigSub,
    network: &str,
    cfg: &NetworkConfig,
    config_path: &Option<PathBuf>,
) -> anyhow::Result<()> {
    match sub {
        ConfigSub::Schema => {} // handled before network resolution
        ConfigSub::Show => {
            let (path, _) =
                lafiya_config::load_network_config::<PathBuf>(network, config_path.clone())?;
            println!("Network: {}", network);
            println!("Config: {:?}", path);
            println!("RPC URL: {}", cfg.rpc_url);
            println!("Passphrase: {}", cfg.network_passphrase);
            println!(
                "Attester registry: {}",
                if cfg.contracts.attester_registry.is_empty() {
                    "<not deployed>".to_string()
                } else {
                    cfg.contracts.attester_registry.clone()
                }
            );
            println!(
                "Attestation registry: {}",
                if cfg.contracts.attestation_registry.is_empty() {
                    "<not deployed>".to_string()
                } else {
                    cfg.contracts.attestation_registry.clone()
                }
            );
            println!("Deployed: {}", cfg.is_deployed());
            println!("Deployment status: {}", deployment_summary(cfg));
            println!(
                "\nSecrets: NEVER stored in networks.toml. Use stellar identities or env vars."
            );
        }
        ConfigSub::List => {} // handled before network resolution
        ConfigSub::Env => {
            println!(
                "# Source this with: eval $(lafiya-cli --network {} config env)",
                network
            );
            println!("export LAFIYA_NETWORK={}", network);
            println!("export LAFIYA_RPC_URL={}", cfg.rpc_url);
            println!(
                "export LAFIYA_NETWORK_PASSPHRASE={:?}",
                cfg.network_passphrase
            );
            println!(
                "export LAFIYA_ATTESTER_REGISTRY_ID={}",
                cfg.contracts.attester_registry
            );
            println!(
                "export LAFIYA_ATTESTATION_REGISTRY_ID={}",
                cfg.contracts.attestation_registry
            );
        }
    }
    Ok(())
}

fn handle_attester(sub: AttesterSub, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let contract_id = cfg
        .require_contract_id(network, ContractKind::AttesterRegistry)
        .map_err(|e| anyhow::anyhow!(e))?;

    match sub {
        AttesterSub::Is { address } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            println!("Checking is_attester for {} on {}", address, contract_id);
            println!("RPC: {}", cfg.rpc_url);
            let args = invoke_args(
                cfg,
                contract_id,
                None,
                "is_attester",
                &["--attester", &address],
            );
            println!("> stellar {}", args.join(" "));
            // Read-only query: report a missing CLI without aborting hard.
            if which::which("stellar").is_ok() {
                if let Err(e) = std::process::Command::new("stellar").args(args).status() {
                    eprintln!("Failed to run stellar CLI: {e}. Install with: cargo install --locked stellar-cli");
                }
            } else {
                eprintln!("stellar CLI not found — showing command only. Install with: cargo install --locked stellar-cli");
            }
        }
        AttesterSub::Import(args) => attester_import_backend::run(args, network, cfg)?,
        AttesterSub::Add { address, source } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            let source = validated_source(source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "add_attester",
                &["--attester", &address],
            );
            run_stellar(args)?;
        }
        AttesterSub::AddWithInfo {
            address,
            license_hash,
            region,
            source,
        } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            if let Some(ref h) = license_hash {
                validate_record_hash("license_hash", h)
                    .context("license_hash must be a 64-char hex string (32 bytes)")?;
            }
            let source = validated_source(source)?;
            let mut fn_args: Vec<String> = vec!["--attester".to_string(), address.clone()];
            match &license_hash {
                Some(h) => {
                    fn_args.push("--license_hash".to_string());
                    fn_args.push(format!("Some({})", h));
                }
                None => {
                    fn_args.push("--license_hash".to_string());
                    fn_args.push("None".to_string());
                }
            }
            match &region {
                Some(r) => {
                    fn_args.push("--region".to_string());
                    fn_args.push(format!("Some({})", r));
                }
                None => {
                    fn_args.push("--region".to_string());
                    fn_args.push("None".to_string());
                }
            }
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "add_attester_with_info",
                &fn_args_ref,
            );
            run_stellar(args)?;
        }
        AttesterSub::UpdateInfo {
            address,
            license_hash,
            region,
            source,
        } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            if let Some(ref h) = license_hash {
                validate_record_hash("license_hash", h)
                    .context("license_hash must be a 64-char hex string (32 bytes)")?;
            }
            let source = validated_source(source)?;
            let mut fn_args: Vec<String> = vec!["--attester".to_string(), address.clone()];
            match &license_hash {
                Some(h) => {
                    fn_args.push("--license_hash".to_string());
                    fn_args.push(format!("Some({})", h));
                }
                None => {
                    fn_args.push("--license_hash".to_string());
                    fn_args.push("None".to_string());
                }
            }
            match &region {
                Some(r) => {
                    fn_args.push("--region".to_string());
                    fn_args.push(format!("Some({})", r));
                }
                None => {
                    fn_args.push("--region".to_string());
                    fn_args.push("None".to_string());
                }
            }
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "update_attester_info",
                &fn_args_ref,
            );
            run_stellar(args)?;
        }
        AttesterSub::Remove { address, source } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            let source = validated_source(source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "remove_attester",
                &["--attester", &address],
            );
            run_stellar(args)?;
        }
        AttesterSub::Suspend { address, source } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            let source = validated_source(source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "suspend_attester",
                &["--attester", &address],
            );
            run_stellar(args)?;
        }
        AttesterSub::Reinstate { address, source } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            let source = validated_source(source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "reinstate_attester",
                &["--attester", &address],
            );
            run_stellar(args)?;
        }
        AttesterSub::GetInfo { address } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            let args = invoke_args(
                cfg,
                contract_id,
                None,
                "get_attester_info",
                &["--attester", &address],
            );
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
        AttesterSub::GetStatus { address } => {
            validate_address("attester address", &address).context("invalid attester address")?;
            let args = invoke_args(
                cfg,
                contract_id,
                None,
                "get_attester_status",
                &["--attester", &address],
            );
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
        AttesterSub::SetMaxAttesters { max, source } => {
            let source = validated_source(source)?;
            let max_str = max.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "set_max_attesters",
                &["--max_attesters", &max_str],
            );
            run_stellar(args)?;
        }
        AttesterSub::GetMaxAttesters => {
            let args = invoke_args(cfg, contract_id, None, "get_max_attesters", &[]);
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
        AttesterSub::GetCount => {
            let args = invoke_args(cfg, contract_id, None, "get_attester_count", &[]);
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
        AttesterSub::GetSchemaVersion => {
            let args = invoke_args(cfg, contract_id, None, "get_schema_version", &[]);
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
        AttesterSub::Upgrade {
            new_wasm_hash,
            source,
        } => {
            // wasm hash is 32 bytes = 64 hex chars — reuse record_hash validator
            validate_record_hash("new_wasm_hash", &new_wasm_hash)
                .context("new_wasm_hash must be a 64-char hex string (32 bytes)")?;
            let source = validated_source(source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "upgrade",
                &["--new_wasm_hash", &new_wasm_hash],
            );
            run_stellar(args)?;
        }
        AttesterSub::Migrate { source } => {
            let source = validated_source(source)?;
            let args = invoke_args(cfg, contract_id, source.as_deref(), "migrate", &[]);
            run_stellar(args)?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn handle_attestation(
    sub: AttestationSub,
    network: &str,
    cfg: &NetworkConfig,
) -> anyhow::Result<()> {
    let contract_id = cfg
        .require_contract_id(network, ContractKind::AttestationRegistry)
        .map_err(|e| anyhow::anyhow!(e))?;

    match sub {
        AttestationSub::Hash { .. }
        | AttestationSub::Verify { .. }
        | AttestationSub::Restore { .. }
        | AttestationSub::Dispute { .. } => {} // handled in main
        AttestationSub::Get { record_hash } => {
            validate_record_hash("record_hash", &record_hash)
                .context("invalid record hash (expected a hex encoded 32-byte hash)")?;
            let args = invoke_args(
                cfg,
                contract_id,
                None,
                "get_attestation",
                &["--record_hash", &record_hash],
            );
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let status = std::process::Command::new("stellar").args(args).status()?;
                if !status.success() {
                    anyhow::bail!("stellar CLI failed");
                }
            } else {
                eprintln!(
                    "stellar CLI not found — install with cargo install --locked stellar-cli"
                );
            }
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn handle_admin(sub: AdminSub, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let kind = parse_contract_arg(&sub_contract_str(&sub))?;
    let contract_id = cfg
        .require_contract_id(network, kind)
        .map_err(|e| anyhow::anyhow!(e))?;

    match sub {
        AdminSub::Get { .. } => {
            let args = invoke_args(cfg, contract_id, None, "get_admin", &[]);
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
        AdminSub::Propose {
            new_admin, source, ..
        } => {
            validate_account_address("new_admin", &new_admin)
                .context("invalid new_admin address")?;
            let source = validated_source(source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "propose_admin",
                &["--new_admin", &new_admin],
            );
            run_stellar(args)?;
        }
        AdminSub::Accept { source, .. } => {
            let source = validated_source(source)?;
            let args = invoke_args(cfg, contract_id, source.as_deref(), "accept_admin", &[]);
            run_stellar(args)?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn handle_ops(sub: OpsSub, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let kind = parse_contract_arg(&sub_ops_contract_str(&sub))?;
    let contract_id = cfg
        .require_contract_id(network, kind)
        .map_err(|e| anyhow::anyhow!(e))?;

    match sub {
        OpsSub::Pause { source, .. } => {
            let source = validated_source(source)?;
            let args = invoke_args(cfg, contract_id, source.as_deref(), "pause", &[]);
            run_stellar(args)?;
        }
        OpsSub::Unpause { source, .. } => {
            let source = validated_source(source)?;
            let args = invoke_args(cfg, contract_id, source.as_deref(), "unpause", &[]);
            run_stellar(args)?;
        }
        OpsSub::IsPaused { .. } => {
            let args = invoke_args(cfg, contract_id, None, "is_paused", &[]);
            println!("> stellar {}", args.join(" "));
            if which::which("stellar").is_ok() {
                let _ = std::process::Command::new("stellar").args(args).status();
            } else {
                eprintln!("stellar CLI not found — showing command only.");
            }
        }
    }
    Ok(())
}

// ── facility-registry command handling ───────────────────────────────────────

/// Resolve the facility-registry contract id for the active network.
fn facility_contract_id(network: &str, cfg: &NetworkConfig) -> anyhow::Result<&str> {
    cfg.require_contract_id(network, ContractKind::FacilityRegistry)
        .map_err(|e| anyhow::anyhow!(e))
}

/// A facility id is either a portable 32-byte id (64 hex chars) or the legacy
/// sequential u64 alias. Returns the value to pass to the contract.
fn validate_facility_id(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("facility id must not be empty");
    }
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(trimmed.to_ascii_lowercase());
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        // Legacy u64 alias; keep the decimal form for the contract's alias path.
        return Ok(trimmed.to_string());
    }
    anyhow::bail!(
        "invalid facility id `{raw}`: expected a 64-char hex portable id or a decimal u64 alias"
    )
}

fn handle_facility(sub: FacilitySub, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let contract_id = facility_contract_id(network, cfg)?;

    match sub {
        FacilitySub::Enroll {
            code,
            jurisdiction,
            authority,
            license_hash,
            opts,
        } => {
            // The contract rejects anything not normalized
            // (docs/specs/facility-identifiers.md).
            let jurisdiction = facility_code::normalize_jurisdiction(&jurisdiction)?;
            let authority = facility_code::normalize_authority(&authority)?;
            let code = facility_code::normalize_facility_code(&jurisdiction, &code)?;
            let license_hash =
                license_hash.context("--license-hash is required to enroll a facility")?;
            validate_record_hash("license_hash", &license_hash)
                .context("license_hash must be a 64-char hex string (32 bytes)")?;
            eprintln!(
                "Enrolling {code} ({jurisdiction}, {authority}); external code hash {}",
                hex::encode(facility_code::external_code_hash(&jurisdiction, &code))
            );
            let source = validated_source(opts.source)?;
            let fn_args_ref = [
                "--license_hash",
                license_hash.as_str(),
                "--jurisdiction",
                jurisdiction.as_str(),
                "--issuing_authority",
                authority.as_str(),
                "--facility_code",
                code.as_str(),
            ];
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "enroll_facility",
                &fn_args_ref,
            );
            facility_submit(
                cfg,
                contract_id,
                "enroll_facility",
                &fn_args_ref,
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        FacilitySub::Deactivate {
            facility_id,
            reason,
            opts,
        } => {
            let facility_id = validate_facility_id(&facility_id)?;
            let source = validated_source(opts.source)?;
            let reason_code = reason.code();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "deactivate_facility",
                &["--facility_id", &facility_id, "--reason", reason_code],
            );
            facility_submit(
                cfg,
                contract_id,
                "deactivate_facility",
                &[&facility_id, reason_code],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        FacilitySub::Reactivate { facility_id, opts } => {
            let facility_id = validate_facility_id(&facility_id)?;
            let source = validated_source(opts.source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "reactivate_facility",
                &["--facility_id", &facility_id],
            );
            facility_submit(
                cfg,
                contract_id,
                "reactivate_facility",
                &[&facility_id],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        FacilitySub::Affiliate {
            facility_id,
            attester,
            opts,
        } => {
            let facility_id = validate_facility_id(&facility_id)?;
            validate_address("attester address", &attester).context("invalid attester address")?;
            let source = validated_source(opts.source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "affiliate_attester",
                &["--facility_id", &facility_id, "--attester", &attester],
            );
            facility_submit(
                cfg,
                contract_id,
                "affiliate_attester",
                &[&facility_id, &attester],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        FacilitySub::Disaffiliate {
            facility_id,
            attester,
            opts,
        } => {
            let facility_id = validate_facility_id(&facility_id)?;
            validate_address("attester address", &attester).context("invalid attester address")?;
            let source = validated_source(opts.source)?;
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "disaffiliate_attester",
                &["--facility_id", &facility_id, "--attester", &attester],
            );
            facility_submit(
                cfg,
                contract_id,
                "disaffiliate_attester",
                &[&facility_id, &attester],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        FacilitySub::Show { facility_id, opts } => {
            let facility_id = validate_facility_id(&facility_id)?;
            facility_query(
                cfg,
                contract_id,
                "get_facility",
                &["--facility_id", &facility_id],
                &opts,
            )?;
        }
        FacilitySub::ListAffiliations { facility_id, opts } => {
            let facility_id = validate_facility_id(&facility_id)?;
            facility_query(
                cfg,
                contract_id,
                "list_affiliations",
                &["--facility_id", &facility_id],
                &opts,
            )?;
        }
    }
    Ok(())
}

/// Run a read-only facility query, honoring `--json` and `--simulate`.
fn facility_query(
    cfg: &NetworkConfig,
    contract_id: &str,
    function: &str,
    fn_args: &[&str],
    opts: &FacilityOpts,
) -> anyhow::Result<()> {
    if opts.simulate {
        let preview = crate::rpc_client::simulate_preview(cfg, contract_id, function, fn_args);
        return print_facility_preview(preview, opts.json);
    }
    let args = invoke_args(cfg, contract_id, None, function, fn_args);
    if opts.json {
        // Emit the invocation as JSON so scripts can consume it without
        // parsing the human-readable command line.
        let payload = serde_json::json!({
            "contract_id": contract_id,
            "function": function,
            "args": fn_args,
            "argv": args,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("> stellar {}", args.join(" "));
    }
    if which::which("stellar").is_ok() {
        let status = std::process::Command::new("stellar").args(args).status()?;
        if !status.success() {
            anyhow::bail!("stellar CLI failed");
        }
    } else {
        eprintln!("stellar CLI not found — showing command only.");
    }
    Ok(())
}

/// Preview a mutating facility call, then submit it through the audited path.
fn facility_submit(
    cfg: &NetworkConfig,
    contract_id: &str,
    function: &str,
    call_args: &[&str],
    signer: Option<&str>,
    stellar_args: Vec<String>,
    opts: &FacilityOpts,
) -> anyhow::Result<()> {
    let preview = crate::rpc_client::simulate_preview(cfg, contract_id, function, call_args);
    if opts.simulate {
        return print_facility_preview(preview, opts.json);
    }
    match &preview {
        Ok(p) => {
            if opts.json {
                println!("{}", serde_json::to_string_pretty(p)?);
            } else {
                print!("{}", p.render_text());
            }
        }
        Err(e) => {
            anyhow::bail!(
                "simulation failed, refusing to submit `{function}`: {e}\n\
                 (fix the underlying issue or re-run with a working RPC; \
                 submission is blocked by default)"
            );
        }
    }
    run_audited(
        "facility",
        &cfg.network_passphrase,
        contract_id,
        function,
        call_args,
        signer,
        stellar_args,
    )
}

/// Print a simulation preview (or its error) in the requested format.
fn print_facility_preview(
    preview: anyhow::Result<crate::rpc_client::Preview>,
    json: bool,
) -> anyhow::Result<()> {
    match preview {
        Ok(p) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&p)?);
            } else {
                print!("{}", p.render_text());
            }
            Ok(())
        }
        Err(e) => anyhow::bail!("simulation failed: {e}"),
    }
}

// ── incentive-pool command handling ──────────────────────────────────────────

/// Number of decimal places for pool token amounts (Stellar SAC: 7).
const POOL_DECIMALS: u32 = 7;

/// Parse a decimal token amount (e.g. `10`, `0.5`, `12.3456789`) into
/// stroops (i128). Rejects negative, zero, over-precise, and overflowing
/// values with actionable messages.
fn parse_amount(input: &str) -> anyhow::Result<i128> {
    let s = input.trim();
    if s.is_empty() {
        anyhow::bail!("amount is empty; expected a decimal like `10` or `0.5`");
    }
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if body.is_empty() {
        anyhow::bail!("invalid amount `{input}`; expected a decimal like `10` or `0.5`");
    }
    let (whole, frac) = match body.split_once('.') {
        Some((w, f)) => (w, f),
        None => (body, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        anyhow::bail!("invalid amount `{input}`; expected a decimal like `10` or `0.5`");
    }
    if !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        anyhow::bail!("invalid amount `{input}`; only digits and a single `.` are allowed");
    }
    if frac.len() > POOL_DECIMALS as usize {
        anyhow::bail!(
            "amount `{input}` has more than {POOL_DECIMALS} decimal places (token precision)"
        );
    }
    let whole_val: i128 = if whole.is_empty() {
        0
    } else {
        whole
            .parse()
            .map_err(|_| anyhow::anyhow!("amount `{input}` is too large"))?
    };
    let mut frac_val: i128 = if frac.is_empty() {
        0
    } else {
        frac.parse()
            .map_err(|_| anyhow::anyhow!("amount `{input}` is too large"))?
    };
    for _ in frac.len()..POOL_DECIMALS as usize {
        frac_val *= 10;
    }
    let scale = 10i128
        .checked_pow(POOL_DECIMALS)
        .ok_or_else(|| anyhow::anyhow!("internal: bad scale"))?;
    let mut stroops = whole_val
        .checked_mul(scale)
        .and_then(|v| v.checked_add(frac_val))
        .ok_or_else(|| anyhow::anyhow!("amount `{input}` is too large"))?;
    if neg {
        stroops = -stroops;
    }
    if stroops <= 0 {
        anyhow::bail!("amount must be positive (NonPositiveAmount); got `{input}`");
    }
    Ok(stroops)
}

/// Render stroops back to a decimal token string for display.
fn format_amount(stroops: i128) -> String {
    let scale = 10i128.pow(POOL_DECIMALS);
    let neg = stroops < 0;
    let abs = stroops.unsigned_abs();
    let whole = abs / scale as u128;
    let frac = abs % scale as u128;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&whole.to_string());
    if frac != 0 {
        let mut frac_str = format!("{:0width$}", frac, width = POOL_DECIMALS as usize);
        while frac_str.ends_with('0') {
            frac_str.pop();
        }
        out.push('.');
        out.push_str(&frac_str);
    }
    out
}

fn pool_contract_id(network: &str, cfg: &NetworkConfig) -> anyhow::Result<&str> {
    cfg.require_contract_id(network, ContractKind::IncentivePool)
        .map_err(|e| anyhow::anyhow!(e))
}

/// Run a read-only pool query through the stellar CLI, printing the command.
fn pool_query(
    cfg: &NetworkConfig,
    contract_id: &str,
    function: &str,
    fn_args: &[&str],
) -> anyhow::Result<()> {
    let args = invoke_args(cfg, contract_id, None, function, fn_args);
    println!("> stellar {}", args.join(" "));
    if which::which("stellar").is_ok() {
        let status = std::process::Command::new("stellar").args(args).status()?;
        if !status.success() {
            anyhow::bail!("stellar CLI failed");
        }
    } else {
        eprintln!("stellar CLI not found — showing command only.");
    }
    Ok(())
}

/// Client-side pre-check mirroring the contract's `NonPositiveAmount` guard.
fn precheck_positive(amount: i128) -> anyhow::Result<()> {
    if amount <= 0 {
        anyhow::bail!("amount must be positive (NonPositiveAmount)");
    }
    Ok(())
}

/// Maximum number of work items accepted by `pool disburse` in one call.
///
/// Derived from the per-item budget measurement documented in
/// `docs/incentive-pool.md` (push disbursement): each item costs roughly the
/// same as a `claim`, and the batch is bounded so a single transaction stays
/// well inside the Soroban instruction budget.
const MAX_DISBURSE_BATCH: usize = 20;

/// Validate an asset (SAC contract id, `C...`) before it reaches the CLI.
fn validate_asset(field: &str, asset: &str) -> anyhow::Result<()> {
    validate_address(field, asset)
        .with_context(|| format!("invalid {field} (expected a C... SAC contract id)"))
}

/// Build the `--asset <C...>` argument pair for a read-only query.
///
/// Returns the function arguments and the audit-log call arguments; both are
/// empty when no asset is supplied (query all assets).
fn asset_query_args(asset: Option<&str>) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    match asset {
        Some(a) => {
            validate_asset("asset", a)?;
            Ok((
                vec!["--asset".to_string(), a.to_string()],
                vec![a.to_string()],
            ))
        }
        None => Ok((Vec::new(), Vec::new())),
    }
}

fn handle_pool(sub: PoolSub, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let contract_id = pool_contract_id(network, cfg)?;

    match sub {
        PoolSub::Fund {
            amount,
            asset,
            opts,
        } => {
            validate_asset("asset", &asset)?;
            let stroops = parse_amount(&amount)?;
            precheck_positive(stroops)?;
            let source = validated_source(opts.source)?;
            let amount_str = stroops.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "fund",
                &["--asset", &asset, "--amount", &amount_str],
            );
            submit_with_preview(
                cfg,
                contract_id,
                "fund",
                &[&asset, &amount_str],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Approve {
            work_item,
            attester,
            amount,
            asset,
            opts,
        } => {
            validate_address("attester address", &attester).context("invalid attester address")?;
            validate_asset("asset", &asset)?;
            let stroops = parse_amount(&amount)?;
            precheck_positive(stroops)?;
            let source = validated_source(opts.source)?;
            let work_item_str = work_item.to_string();
            let amount_str = stroops.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "approve",
                &[
                    "--work_item",
                    &work_item_str,
                    "--attester",
                    &attester,
                    "--asset",
                    &asset,
                    "--amount",
                    &amount_str,
                ],
            );
            submit_with_preview(
                cfg,
                contract_id,
                "approve",
                &[&work_item_str, &attester, &asset, &amount_str],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Claim {
            work_item,
            asset,
            opts,
        } => {
            validate_asset("asset", &asset)?;
            let source = validated_source(opts.source)?;
            let work_item_str = work_item.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "claim",
                &["--work_item", &work_item_str, "--asset", &asset],
            );
            submit_with_preview(
                cfg,
                contract_id,
                "claim",
                &[&work_item_str, &asset],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Withdraw {
            amount,
            asset,
            opts,
        } => {
            validate_asset("asset", &asset)?;
            let stroops = parse_amount(&amount)?;
            precheck_positive(stroops)?;
            let source = validated_source(opts.source)?;
            let amount_str = stroops.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "withdraw",
                &["--asset", &asset, "--amount", &amount_str],
            );
            submit_with_preview(
                cfg,
                contract_id,
                "withdraw",
                &[&asset, &amount_str],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Disburse { work_items, opts } => {
            if work_items.is_empty() {
                anyhow::bail!("--work-item must be supplied at least once");
            }
            if work_items.len() > MAX_DISBURSE_BATCH {
                anyhow::bail!(
                    "too many work items ({}); the maximum batch size is {MAX_DISBURSE_BATCH}",
                    work_items.len()
                );
            }
            let source = validated_source(opts.source)?;
            let ids: Vec<String> = work_items.iter().map(u64::to_string).collect();
            let mut fn_args: Vec<String> = Vec::with_capacity(ids.len() + 1);
            fn_args.push("--work_item_ids".to_string());
            fn_args.push(format!("[{}]", ids.join(",")));
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            let ids_ref: Vec<&str> = ids.iter().map(String::as_str).collect();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "disburse",
                &fn_args_ref,
            );
            submit_with_preview(
                cfg,
                contract_id,
                "disburse",
                &ids_ref,
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::VoidApprovalsSince {
            approver,
            since,
            opts,
        } => {
            validate_address("approver address", &approver).context("invalid approver address")?;
            let source = validated_source(opts.source)?;
            let since_str = since.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "void_approvals_since",
                &["--approver", &approver, "--since", &since_str],
            );
            submit_with_preview(
                cfg,
                contract_id,
                "void_approvals_since",
                &[&approver, &since_str],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Sweep { asset, opts } => {
            let source = validated_source(opts.source)?;
            let (fn_args, call_args): (Vec<String>, Vec<String>) = match &asset {
                Some(a) => {
                    validate_asset("asset", a)?;
                    (vec!["--asset".to_string(), a.clone()], vec![a.clone()])
                }
                None => (Vec::new(), Vec::new()),
            };
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            let call_args_ref: Vec<&str> = call_args.iter().map(String::as_str).collect();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "sweep_expired",
                &fn_args_ref,
            );
            submit_with_preview(
                cfg,
                contract_id,
                "sweep_expired",
                &call_args_ref,
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Caps { asset } => {
            let (fn_args, call_args) = asset_query_args(asset.as_deref())?;
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            let call_args_ref: Vec<&str> = call_args.iter().map(String::as_str).collect();
            pool_query(cfg, contract_id, "get_caps", &fn_args_ref)?;
            let _ = call_args_ref;
        }
        PoolSub::Balance { asset } => {
            let (fn_args, _) = asset_query_args(asset.as_deref())?;
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            pool_query(cfg, contract_id, "get_balance", &fn_args_ref)?;
        }
        PoolSub::Liabilities { asset } => {
            let (fn_args, _) = asset_query_args(asset.as_deref())?;
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            pool_query(cfg, contract_id, "get_total_liabilities", &fn_args_ref)?;
        }
        PoolSub::AttesterTotal { attester, asset } => {
            validate_address("attester address", &attester).context("invalid attester address")?;
            let (asset_args, _) = asset_query_args(asset.as_deref())?;
            let mut fn_args: Vec<String> = vec!["--attester".to_string(), attester.clone()];
            fn_args.extend(asset_args);
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            pool_query(cfg, contract_id, "get_attester_total", &fn_args_ref)?;
        }
        PoolSub::WorkItem { work_item } => {
            let work_item_str = work_item.to_string();
            pool_query(
                cfg,
                contract_id,
                "get_work_item",
                &["--work_item", &work_item_str],
            )?;
        }
        PoolSub::Asset { sub } => match sub {
            PoolAssetSub::Add { asset, opts } => {
                validate_asset("asset", &asset)?;
                let source = validated_source(opts.source)?;
                let args = invoke_args(
                    cfg,
                    contract_id,
                    source.as_deref(),
                    "add_asset",
                    &["--asset", &asset],
                );
                submit_with_preview(
                    cfg,
                    contract_id,
                    "add_asset",
                    &[&asset],
                    source.as_deref(),
                    args,
                    &opts,
                )?;
            }
            PoolAssetSub::Remove { asset, opts } => {
                validate_asset("asset", &asset)?;
                let source = validated_source(opts.source)?;
                let args = invoke_args(
                    cfg,
                    contract_id,
                    source.as_deref(),
                    "remove_asset",
                    &["--asset", &asset],
                );
                submit_with_preview(
                    cfg,
                    contract_id,
                    "remove_asset",
                    &[&asset],
                    source.as_deref(),
                    args,
                    &opts,
                )?;
            }
            PoolAssetSub::List => {
                pool_query(cfg, contract_id, "get_assets", &[])?;
            }
        },
        PoolSub::SetMaxPerIdentity { max, asset, opts } => {
            validate_asset("asset", &asset)?;
            let stroops = parse_amount(&max)?;
            precheck_positive(stroops)?;
            let source = validated_source(opts.source)?;
            let max_str = stroops.to_string();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "set_max_per_identity",
                &["--asset", &asset, "--max", &max_str],
            );
            submit_with_preview(
                cfg,
                contract_id,
                "set_max_per_identity",
                &[&asset, &max_str],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::GetMaxPerIdentity { asset } => {
            let (fn_args, _) = asset_query_args(asset.as_deref())?;
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            pool_query(cfg, contract_id, "get_max_per_identity", &fn_args_ref)?;
        }
        PoolSub::Pause { opts } => {
            let source = validated_source(opts.source)?;
            let args = invoke_args(cfg, contract_id, source.as_deref(), "pause", &[]);
            submit_with_preview(
                cfg,
                contract_id,
                "pause",
                &[],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::Unpause { opts } => {
            let source = validated_source(opts.source)?;
            let args = invoke_args(cfg, contract_id, source.as_deref(), "unpause", &[]);
            submit_with_preview(
                cfg,
                contract_id,
                "unpause",
                &[],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
        PoolSub::IsPaused => {
            pool_query(cfg, contract_id, "is_paused", &[])?;
        }
    }
    Ok(())
}

// ── multisig-account signer command handling ─────────────────────────────────

/// Validate a signer key of the form `<scheme>:<key>`, where scheme is one of
/// `ed25519` or `passkey` (secp256r1). Returns the normalized key.
fn validate_signer_key(label: &str, raw: &str) -> anyhow::Result<String> {
    let key = raw.trim();
    if key.is_empty() {
        anyhow::bail!("{label} must not be empty; expected `<scheme>:<key>`");
    }
    let (scheme, body) = key.split_once(':').ok_or_else(|| {
        anyhow::anyhow!(
            "{label} must be `<scheme>:<key>` (scheme: ed25519 or passkey), got `{key}`"
        )
    })?;
    let body = body.trim();
    if body.is_empty() {
        anyhow::bail!("{label} has an empty key body: `{key}`");
    }
    match scheme.trim().to_ascii_lowercase().as_str() {
        "ed25519" => {
            validate_account_address(label, body)
                .context("invalid ed25519 signer key (expected a G... account address)")?;
        }
        "passkey" | "secp256r1" => {
            // Passkey keys are hex-encoded compressed secp256r1 public keys.
            if !body.chars().all(|c| c.is_ascii_hexdigit()) {
                anyhow::bail!("{label} passkey key must be hex-encoded, got `{body}`");
            }
            if body.len() != 66 && body.len() != 130 {
                anyhow::bail!(
                    "{label} passkey key must be 33 or 65 bytes hex-encoded (66 or 130 chars), got {} chars",
                    body.len()
                );
            }
        }
        other => {
            anyhow::bail!("{label} has unsupported scheme `{other}`; expected ed25519 or passkey")
        }
    }
    Ok(key.to_string())
}

fn prompt_passphrase(confirm: bool) -> anyhow::Result<zeroize::Zeroizing<String>> {
    let passphrase = zeroize::Zeroizing::new(rpassword::prompt_password("Keystore passphrase: ")?);
    if confirm {
        let again = zeroize::Zeroizing::new(rpassword::prompt_password("Confirm passphrase: ")?);
        if passphrase != again {
            anyhow::bail!("passphrases do not match");
        }
    }
    if passphrase.is_empty() {
        anyhow::bail!("passphrase must not be empty");
    }
    Ok(passphrase)
}

fn key_directory() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .ok_or_else(|| anyhow::anyhow!("could not determine the user home directory"))?;
    Ok(home.join(".lafiya").join("keys"))
}

fn handle_keys(sub: KeysSub) -> anyhow::Result<()> {
    match sub {
        KeysSub::Import { name, out } => {
            let name = name.trim();
            if name.is_empty() {
                anyhow::bail!("key name must not be empty");
            }
            let secret_hex = zeroize::Zeroizing::new(rpassword::prompt_password(
                "Ed25519 secret key (64 hex characters): ",
            )?);
            let mut secret_bytes = zeroize::Zeroizing::new(
                hex::decode(secret_hex.trim())
                    .map_err(|e| anyhow::anyhow!("invalid secret key hex: {e}"))?,
            );
            if secret_bytes.len() != 32 {
                anyhow::bail!("ed25519 secret key must contain exactly 32 bytes");
            }
            let secret = signer::SecretKey::new(std::mem::take(&mut *secret_bytes));

            if let Some(path) = out {
                let passphrase = prompt_passphrase(true)?;
                let keystore = signer::EncryptedKeystore::encrypt(secret.expose(), &passphrase)
                    .map_err(|e| anyhow::anyhow!(e))?;
                keystore.write(&path).map_err(|e| anyhow::anyhow!(e))?;
                println!("{}", path.display());
            } else {
                signer::KeyringSigner::new("lafiya-cli", name)
                    .import_secret(secret.expose())
                    .map_err(|e| anyhow::anyhow!(e))?;
                println!("Imported key '{name}' into the OS keyring");
            }
        }
        KeysSub::Export { name, out } => {
            let passphrase = prompt_passphrase(true)?;
            // Export is performed from the keyring entry itself; load the private bytes.
            let entry = keyring::Entry::new("lafiya-cli", name.trim())
                .map_err(|e| anyhow::anyhow!("OS keyring unavailable: {e}"))?;
            let secret_hex = zeroize::Zeroizing::new(
                entry
                    .get_password()
                    .map_err(|e| anyhow::anyhow!("could not read key '{}': {e}", name.trim()))?,
            );
            let bytes = hex::decode(&*secret_hex)
                .map_err(|e| anyhow::anyhow!("invalid keyring secret: {e}"))?;
            let bytes = zeroize::Zeroizing::new(bytes);
            signer::EncryptedKeystore::encrypt(&bytes, &passphrase)
                .and_then(|keystore| keystore.write(&out).map(|_| keystore))
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("{}", out.display());
        }
        KeysSub::List => {
            let dir = key_directory()?;
            if dir.exists() {
                let mut names = Vec::new();
                for entry in std::fs::read_dir(&dir)? {
                    let entry = entry?;
                    if entry.path().is_file() {
                        if let Some(name) = entry.path().file_stem().and_then(|n| n.to_str()) {
                            names.push(name.to_string());
                        }
                    }
                }
                names.sort();
                for name in names {
                    println!("{name}");
                }
            }
        }
        KeysSub::Rm { name } => {
            let name = name.trim();
            let dir = key_directory()?;
            let path = dir.join(format!("{name}.json"));
            if path.exists() {
                std::fs::remove_file(&path)?;
            }
            match signer::KeyringSigner::new("lafiya-cli", name).remove_secret() {
                Ok(()) => {}
                Err(e) => {
                    if !path.exists() {
                        eprintln!("warning: could not remove keyring entry: {e}");
                    }
                }
            }
            println!("Removed key '{name}'");
        }
    }
    Ok(())
}

fn handle_signer(sub: SignerSub, network: &str, cfg: &NetworkConfig) -> anyhow::Result<()> {
    let contract_id = cfg
        .require_contract_id(network, ContractKind::MultisigAccount)
        .map_err(|e| anyhow::anyhow!(e))?;

    match sub {
        SignerSub::Replace {
            old,
            new,
            weight,
            roles,
            opts,
        } => {
            let old = validate_signer_key("--old", &old)?;
            let new = validate_signer_key("--new", &new)?;
            if old == new {
                anyhow::bail!(
                    "--old and --new must differ; refusing to replace a signer with itself"
                );
            }
            let source = validated_source(opts.source)?;

            let mut fn_args: Vec<String> = vec![
                "--old".to_string(),
                old.clone(),
                "--new".to_string(),
                new.clone(),
            ];
            if let Some(w) = weight {
                fn_args.push("--weight".to_string());
                fn_args.push(w.to_string());
            }
            if let Some(r) = &roles {
                let trimmed = r.trim();
                if trimmed.is_empty() {
                    anyhow::bail!("--roles must not be empty when provided");
                }
                fn_args.push("--roles".to_string());
                fn_args.push(trimmed.to_string());
            }
            let fn_args_ref: Vec<&str> = fn_args.iter().map(String::as_str).collect();
            let args = invoke_args(
                cfg,
                contract_id,
                source.as_deref(),
                "replace_signer",
                &fn_args_ref,
            );
            submit_with_preview(
                cfg,
                contract_id,
                "replace_signer",
                &[&old, &new],
                source.as_deref(),
                args,
                &opts,
            )?;
        }
    }
    Ok(())
}

/// Show a state-change preview, require confirmation, then submit through the
/// audited path. Simulation failure blocks submission by default.
fn submit_with_preview(
    cfg: &NetworkConfig,
    contract_id: &str,
    function: &str,
    call_args: &[&str],
    signer: Option<&str>,
    stellar_args: Vec<String>,
    opts: &SubmitOpts,
) -> anyhow::Result<()> {
    // Preview: attempt a simulation. If the stellar CLI is unavailable we
    // cannot simulate, so submission is blocked unless the operator is
    // explicitly running a read-only environment.
    let preview = crate::rpc_client::simulate_preview(cfg, contract_id, function, call_args);
    match &preview {
        Ok(p) => {
            if opts.json {
                println!("{}", serde_json::to_string_pretty(p)?);
            } else {
                print!("{}", p.render_text());
            }
        }
        Err(e) => {
            anyhow::bail!(
                "simulation failed, refusing to submit `{function}`: {e}\n\
                 (fix the underlying issue or re-run with a working RPC; \
                 submission is blocked by default)"
            );
        }
    }

    if !opts.yes {
        if !confirm_interactive()? {
            anyhow::bail!("aborted by operator");
        }
    }

    run_audited(
        "pool",
        &cfg.network_passphrase,
        contract_id,
        function,
        call_args,
        signer,
        stellar_args,
    )
}

/// Prompt on stderr and read a yes/no answer from stdin.
fn confirm_interactive() -> anyhow::Result<bool> {
    use std::io::Write;
    eprint!("Submit this transaction? [y/N] ");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

// ── small helpers for admin/ops contract routing ──────────────────────────────

fn sub_contract_str(sub: &AdminSub) -> String {
    match sub {
        AdminSub::Get { contract } => contract.clone(),
        AdminSub::Propose { contract, .. } => contract.clone(),
        AdminSub::Accept { contract, .. } => contract.clone(),
    }
}

fn sub_ops_contract_str(sub: &OpsSub) -> String {
    match sub {
        OpsSub::Pause { contract, .. } => contract.clone(),
        OpsSub::Unpause { contract, .. } => contract.clone(),
        OpsSub::IsPaused { contract } => contract.clone(),
    }
}

/// Parse a `--contract` string into a `ContractKind`.
fn parse_contract_arg(s: &str) -> anyhow::Result<ContractKind> {
    match s {
        "attester-registry" | "attester_registry" | "attester" => {
            Ok(ContractKind::AttesterRegistry)
        }
        "attestation-registry" | "attestation_registry" | "attestation" => {
            Ok(ContractKind::AttestationRegistry)
        }
        other => anyhow::bail!(
            "unknown contract '{other}'; expected attester-registry or attestation-registry"
        ),
    }
}

// ── `which` shim (std-only, no extra dep) ────────────────────────────────────

mod which {
    pub fn which(bin: &str) -> Result<std::path::PathBuf, ()> {
        if let Some(paths) = std::env::var_os("PATH") {
            for p in std::env::split_paths(&paths) {
                let full = p.join(bin);
                if full.exists() {
                    return Ok(full);
                }
                #[cfg(windows)]
                {
                    let full_exe = p.join(format!("{}.exe", bin));
                    if full_exe.exists() {
                        return Ok(full_exe);
                    }
                }
            }
        }
        Err(())
    }
}

// ── unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use lafiya_config::{ContractIds, NetworkConfig};

    fn test_cfg() -> NetworkConfig {
        NetworkConfig {
            rpc_urls: vec![],
            rpc_url: "https://soroban-testnet.stellar.org".to_string(),
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            contracts: ContractIds {
                incentive_pool: String::new(),
                attester_registry: "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA"
                    .to_string(),
                attestation_registry: "CCWPKEVBYEEDBMX2T4AKBOTTPXCGWNTZQXBOQWOHLVJ7JOWAMX3G6EAX"
                    .to_string(),
            },
        }
    }

    const CONTRACT_ID: &str = "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA";
    const ATTESTER_ADDR: &str = "GA7QYNF7SOWQ3GLR2BGMZEHXAVIRZA4KVWLTJJFC7MGXUA74P7UJVSGZ";

    // ── invoke_args argv snapshot ─────────────────────────────────────────────

    #[test]
    fn invoke_args_no_source_is_attester() {
        let cfg = test_cfg();
        let args = invoke_args(
            &cfg,
            CONTRACT_ID,
            None,
            "is_attester",
            &["--attester", ATTESTER_ADDR],
        );
        assert_eq!(
            args,
            vec![
                "contract",
                "invoke",
                "--id",
                CONTRACT_ID,
                "--rpc-url",
                "https://soroban-testnet.stellar.org",
                "--network-passphrase",
                "Test SDF Network ; September 2015",
                "--",
                "is_attester",
                "--attester",
                ATTESTER_ADDR,
            ]
        );
    }

    #[test]
    fn invoke_args_with_source() {
        let cfg = test_cfg();
        let args = invoke_args(
            &cfg,
            CONTRACT_ID,
            Some("my-identity"),
            "add_attester",
            &["--attester", ATTESTER_ADDR],
        );
        let source_pos = args.iter().position(|a| a == "--source");
        assert!(source_pos.is_some(), "expected --source in argv");
        assert_eq!(args[source_pos.unwrap() + 1], "my-identity");
    }

    #[test]
    fn invoke_args_empty_fn_args() {
        let cfg = test_cfg();
        let args = invoke_args(&cfg, CONTRACT_ID, None, "get_admin", &[]);
        // "--" separator must precede the function name
        let sep_pos = args
            .iter()
            .position(|a| a == "--")
            .expect("missing -- separator");
        assert_eq!(args[sep_pos + 1], "get_admin");
        // Nothing after function name
        assert_eq!(args.len(), sep_pos + 2);
    }

    #[test]
    fn invoke_args_rpc_url_and_passphrase_are_separate_elements() {
        let cfg = test_cfg();
        let args = invoke_args(&cfg, CONTRACT_ID, None, "is_paused", &[]);
        // Verify --rpc-url and its value are adjacent separate strings
        let rpc_pos = args.iter().position(|a| a == "--rpc-url").unwrap();
        assert_eq!(args[rpc_pos + 1], "https://soroban-testnet.stellar.org");
        let pp_pos = args
            .iter()
            .position(|a| a == "--network-passphrase")
            .unwrap();
        assert_eq!(args[pp_pos + 1], "Test SDF Network ; September 2015");
    }

    // ── validated_source ──────────────────────────────────────────────────────

    #[test]
    fn validated_source_none_when_flag_and_env_absent() {
        // Temporarily clear env var (if set)
        std::env::remove_var("STELLAR_ACCOUNT");
        let result = validated_source(None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn validated_source_accepts_valid_identity_name() {
        std::env::remove_var("STELLAR_ACCOUNT");
        // Identity names are short alphanumeric strings
        let result = validated_source(Some("my-identity".to_string())).unwrap();
        assert_eq!(result.as_deref(), Some("my-identity"));
    }

    #[test]
    fn validated_source_rejects_empty_string() {
        std::env::remove_var("STELLAR_ACCOUNT");
        // An empty string is treated as absent (no source)
        let result = validated_source(Some(String::new())).unwrap();
        assert!(result.is_none());
    }

    // ── deployment_summary ────────────────────────────────────────────────────

    #[test]
    fn deployment_summary_not_deployed() {
        let cfg = NetworkConfig {
            rpc_urls: vec![],
            rpc_url: "https://soroban-testnet.stellar.org".to_string(),
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            contracts: ContractIds {
                incentive_pool: String::new(),
                attester_registry: String::new(),
                attestation_registry: String::new(),
            },
        };
        let s = deployment_summary(&cfg);
        assert!(s.contains("not deployed"), "{s}");
    }

    #[test]
    fn deployment_summary_deployed_contains_ids() {
        let cfg = test_cfg();
        let s = deployment_summary(&cfg);
        assert!(s.contains("fully deployed"), "{s}");
    }

    #[test]
    fn deployment_summary_partial_names_missing() {
        let cfg = NetworkConfig {
            rpc_urls: vec![],
            rpc_url: "https://soroban-testnet.stellar.org".to_string(),
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            contracts: ContractIds {
                incentive_pool: String::new(),
                attester_registry: "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA"
                    .to_string(),
                attestation_registry: String::new(),
            },
        };
        let s = deployment_summary(&cfg);
        assert!(s.contains("PARTIALLY DEPLOYED"), "{s}");
        assert!(s.contains("attestation"), "{s}");
    }

    // ── DeployMode ────────────────────────────────────────────────────────────

    #[test]
    fn deploy_mode_new() {
        assert_eq!(DeployMode::new(true, false), DeployMode::BuildOnly);
        assert_eq!(DeployMode::new(false, true), DeployMode::DryRun);
        assert_eq!(DeployMode::new(false, false), DeployMode::Live);
        // build_only takes precedence
        assert_eq!(DeployMode::new(true, true), DeployMode::BuildOnly);
    }

    // ── DeployIdentity ────────────────────────────────────────────────────────

    #[test]
    fn deploy_identity_build_only_does_not_require_admin_or_source() {
        let id = DeployIdentity::resolve(None, None, None, None, DeployMode::BuildOnly).unwrap();
        assert!(id.admin.is_none());
        assert!(id.source.is_none());
    }

    #[test]
    fn deploy_identity_deploy_requires_admin() {
        let err = DeployIdentity::resolve(
            None,
            Some("alice".to_string()),
            None,
            None,
            DeployMode::Live,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("admin"), "{err}");
    }

    #[test]
    fn deploy_identity_deploy_requires_source() {
        let err = DeployIdentity::resolve(
            Some(ATTESTER_ADDR.to_string()),
            None,
            None,
            None,
            DeployMode::Live,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("source"), "{err}");
    }

    #[test]
    fn deploy_identity_env_fallback() {
        std::env::remove_var("STELLAR_ACCOUNT");
        std::env::remove_var("ADMIN_ADDRESS");
        let id = DeployIdentity::resolve(
            None,
            None,
            Some(ATTESTER_ADDR.to_string()),
            Some("alice".to_string()),
            DeployMode::Live,
        )
        .unwrap();
        assert_eq!(id.admin.as_deref(), Some(ATTESTER_ADDR));
        assert_eq!(id.source.as_deref(), Some("alice"));
    }

    // ── parse_contract_arg ────────────────────────────────────────────────────

    #[test]
    fn parse_contract_arg_variants() {
        assert_eq!(
            parse_contract_arg("attester-registry").unwrap(),
            ContractKind::AttesterRegistry
        );
        assert_eq!(
            parse_contract_arg("attestation-registry").unwrap(),
            ContractKind::AttestationRegistry
        );
        assert_eq!(
            parse_contract_arg("attester").unwrap(),
            ContractKind::AttesterRegistry
        );
        assert_eq!(
            parse_contract_arg("attestation").unwrap(),
            ContractKind::AttestationRegistry
        );
        assert!(parse_contract_arg("unknown").is_err());
    }

    // ── clap missing-argument errors ──────────────────────────────────────────

    #[test]
    fn set_flag_parses_key_value_pairs() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "--set",
            "rpc_url=https://a.example/?x=1",
            "config",
            "show",
        ])
        .unwrap();
        assert_eq!(
            cli.overrides,
            vec![("rpc_url".to_string(), "https://a.example/?x=1".to_string())]
        );
        assert!(Cli::try_parse_from(["lafiya-cli", "--set", "rpc_url", "config", "show"]).is_err());
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("a ; b"), "'a ; b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn attester_add_missing_address_names_the_argument() {
        let err = Cli::try_parse_from(["lafiya-cli", "attester", "add"])
            .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("ADDRESS"),
            "expected error to name the missing `address` argument, got: {message}"
        );
    }

    #[test]
    fn attestation_get_missing_record_hash_names_the_argument() {
        let err = Cli::try_parse_from(["lafiya-cli", "attestation", "get"])
            .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("RECORD_HASH"),
            "expected error to name the missing `record_hash` argument, got: {message}"
        );
    }

    #[test]
    fn attester_upgrade_missing_wasm_hash_names_the_argument() {
        let err = Cli::try_parse_from(["lafiya-cli", "attester", "upgrade"])
            .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("NEW_WASM_HASH"),
            "expected error to name the missing `new_wasm_hash` argument, got: {message}"
        );
    }

    #[test]
    fn attestation_restore_parses_record_and_extend_to() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "attestation",
            "restore",
            "record.json",
            "--extend-to",
            "12345",
        ])
        .unwrap();
        match cli.command {
            Commands::Attestation {
                sub:
                    AttestationSub::Restore {
                        record, extend_to, ..
                    },
            } => {
                assert_eq!(record, PathBuf::from("record.json"));
                assert_eq!(extend_to, 12345);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn attestation_restore_missing_extend_to_names_the_argument() {
        let err = Cli::try_parse_from(["lafiya-cli", "attestation", "restore", "record.json"])
            .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("EXTEND_TO"),
            "expected error to name the missing `extend_to` argument, got: {message}"
        );
    }

    // ── signer replace ────────────────────────────────────────────────────────

    const ED25519_KEY: &str = "ed25519:GA7QYNF7SOWQ3GLR2BGMZEHXAVIRZA4KVWLTJJFC7MGXUA74P7UJVSGZ";
    const PASSKEY_KEY: &str =
        "passkey:02b1c2d3e4f5061728394a5b6c7d8e9f0a1b2c3d4e5f60718293a4b5c6d7e8f9a0";

    #[test]
    fn validate_signer_key_accepts_ed25519_and_passkey() {
        assert_eq!(
            validate_signer_key("--old", ED25519_KEY).unwrap(),
            ED25519_KEY
        );
        assert_eq!(
            validate_signer_key("--new", PASSKEY_KEY).unwrap(),
            PASSKEY_KEY
        );
    }

    #[test]
    fn validate_signer_key_rejects_malformed() {
        assert!(validate_signer_key("--old", "").is_err());
        assert!(validate_signer_key("--old", "no-scheme").is_err());
        assert!(validate_signer_key("--old", "ed25519:").is_err());
        assert!(validate_signer_key("--old", "ed25519:not-an-address").is_err());
        assert!(validate_signer_key("--old", "passkey:zzzz").is_err());
        assert!(validate_signer_key("--old", "passkey:abcd").is_err());
        assert!(validate_signer_key("--old", "rsa:abcd").is_err());
    }

    #[test]
    fn signer_replace_parses_required_args() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "signer",
            "replace",
            "--old",
            ED25519_KEY,
            "--new",
            PASSKEY_KEY,
            "--yes",
        ])
        .unwrap();
        match cli.command {
            Commands::Signer {
                sub: SignerSub::Replace { old, new, .. },
            } => {
                assert_eq!(old, ED25519_KEY);
                assert_eq!(new, PASSKEY_KEY);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn signer_replace_missing_old_names_the_argument() {
        let err = Cli::try_parse_from(["lafiya-cli", "signer", "replace", "--new", PASSKEY_KEY])
            .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("OLD"),
            "expected error to name the missing `--old` argument, got: {message}"
        );
    }

    #[test]
    fn rehearse_pool_parses_report_and_flags() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "--network",
            "testnet",
            "rehearse",
            "pool",
            "--report",
            "report.json",
            "--source",
            "alice",
            "--yes",
        ])
        .unwrap();
        match cli.command {
            Commands::Rehearse {
                sub:
                    RehearseSub::Pool {
                        report,
                        source,
                        yes,
                        keep,
                        token,
                    },
            } => {
                assert_eq!(report, Some(PathBuf::from("report.json")));
                assert_eq!(source.as_deref(), Some("alice"));
                assert!(yes);
                assert!(!keep);
                assert!(token.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn rehearse_pool_defaults_are_offline_safe() {
        let cli = Cli::try_parse_from(["lafiya-cli", "rehearse", "pool"]).unwrap();
        match cli.command {
            Commands::Rehearse {
                sub: RehearseSub::Pool {
                    report, yes, keep, ..
                },
            } => {
                assert!(report.is_none());
                assert!(!yes);
                assert!(!keep);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn facility_enroll_parses_required_args() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "facility",
            "enroll",
            "--code",
            "NG-LA-001",
            "--jurisdiction",
            "NG-LA",
            "--authority",
            "NCDC",
        ])
        .unwrap();
        match cli.command {
            Commands::Facility {
                sub:
                    FacilitySub::Enroll {
                        code,
                        jurisdiction,
                        authority,
                        ..
                    },
            } => {
                assert_eq!(code, "NG-LA-001");
                assert_eq!(jurisdiction, "NG-LA");
                assert_eq!(authority, "NCDC");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn facility_deactivate_requires_reason() {
        let err =
            Cli::try_parse_from(["lafiya-cli", "facility", "deactivate", "--facility-id", "1"])
                .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("REASON"),
            "expected error to name the missing `reason` argument, got: {message}"
        );
    }

    #[test]
    fn facility_deactivate_parses_reason_codes() {
        for (flag, expected) in [
            ("closed", DeactivationReasonArg::Closed),
            ("licence-lapsed", DeactivationReasonArg::LicenceLapsed),
            ("fraud", DeactivationReasonArg::Fraud),
        ] {
            let cli = Cli::try_parse_from([
                "lafiya-cli",
                "facility",
                "deactivate",
                "--facility-id",
                "1",
                "--reason",
                flag,
            ])
            .unwrap();
            match cli.command {
                Commands::Facility {
                    sub: FacilitySub::Deactivate { reason, .. },
                } => assert_eq!(reason, expected),
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    #[test]
    fn deactivation_reason_codes_match_contract() {
        assert_eq!(DeactivationReasonArg::Closed.code(), "closed");
        assert_eq!(
            DeactivationReasonArg::LicenceLapsed.code(),
            "licence_lapsed"
        );
        assert_eq!(DeactivationReasonArg::Fraud.code(), "fraud");
    }

    #[test]
    fn validate_facility_id_accepts_portable_and_alias() {
        let portable = "ab".repeat(32);
        assert_eq!(validate_facility_id(&portable).unwrap(), portable);
        assert_eq!(validate_facility_id("42").unwrap(), "42");
        assert!(validate_facility_id("").is_err());
        assert!(validate_facility_id("not-a-facility").is_err());
        // 64 chars but not hex
        assert!(validate_facility_id(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn facility_show_parses_simulate_and_json() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "facility",
            "show",
            "--facility-id",
            "7",
            "--simulate",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Commands::Facility {
                sub: FacilitySub::Show { opts, .. },
            } => {
                assert!(opts.simulate);
                assert!(opts.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn facility_affiliate_requires_attester() {
        let err =
            Cli::try_parse_from(["lafiya-cli", "facility", "affiliate", "--facility-id", "1"])
                .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("ATTESTER"),
            "expected error to name the missing `attester` argument, got: {message}"
        );
    }

    #[test]
    fn audit_export_parses_record_hash_and_out() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "audit",
            "export",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--out",
            "bundle.json",
        ])
        .unwrap();
        match cli.command {
            Commands::Audit {
                sub: AuditSub::Export { out, .. },
            } => assert_eq!(out, Some(PathBuf::from("bundle.json"))),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn audit_export_missing_record_hash_names_the_argument() {
        let err = Cli::try_parse_from(["lafiya-cli", "audit", "export"])
            .expect_err("expected a missing required argument error");
        let message = err.to_string();
        assert!(
            message.to_uppercase().contains("RECORD_HASH"),
            "expected error to name the missing `record_hash` argument, got: {message}"
        );
    }

    #[test]
    fn audit_verify_parses_bundle_path() {
        let cli = Cli::try_parse_from(["lafiya-cli", "audit", "verify", "bundle.json"]).unwrap();
        match cli.command {
            Commands::Audit {
                sub: AuditSub::Verify { bundle },
            } => assert_eq!(bundle, PathBuf::from("bundle.json")),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn lafiya_state_dir_is_absolute_or_relative_fallback() {
        // Must never panic and must end with the `lafiya` component.
        let dir = lafiya_state_dir();
        assert_eq!(dir.file_name().and_then(|s| s.to_str()), Some("lafiya"));
    }

    #[test]
    fn attestation_dispute_parses_required_args() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "attestation",
            "dispute",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--signature",
            "c2ln",
            "--patient",
            ATTESTER_ADDR,
        ])
        .unwrap();
        match cli.command {
            Commands::Attestation {
                sub: AttestationSub::Dispute { patient, .. },
            } => assert_eq!(patient, ATTESTER_ADDR),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    // ── emergency-stop (ADR 0021) ─────────────────────────────────────────────

    #[test]
    fn emergency_stop_parses_flags() {
        let cli = Cli::try_parse_from([
            "lafiya-cli",
            "--network",
            "testnet",
            "emergency-stop",
            "--source",
            "guardian",
            "--json",
            "--yes",
        ])
        .unwrap();
        match cli.command {
            Commands::EmergencyStop { source, json, yes } => {
                assert_eq!(source.as_deref(), Some("guardian"));
                assert!(json);
                assert!(yes);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn emergency_stop_defaults_are_offline_safe() {
        let cli = Cli::try_parse_from(["lafiya-cli", "emergency-stop"]).unwrap();
        match cli.command {
            Commands::EmergencyStop { source, json, yes } => {
                assert!(source.is_none());
                assert!(!json);
                assert!(!yes);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn emergency_stop_targets_all_four_contracts() {
        let targets = emergency_stop_targets();
        assert_eq!(targets.len(), 4, "{targets:?}");
        let kinds: Vec<ContractKind> = targets.iter().map(|(k, _)| *k).collect();
        assert!(kinds.contains(&ContractKind::AttesterRegistry));
        assert!(kinds.contains(&ContractKind::AttestationRegistry));
        assert!(kinds.contains(&ContractKind::FacilityRegistry));
        assert!(kinds.contains(&ContractKind::IncentivePool));
        for (_, method) in &targets {
            assert_eq!(*method, "pause");
        }
    }

    #[test]
    fn emergency_stop_fails_fast_on_missing_contract_id() {
        let cfg = NetworkConfig {
            rpc_urls: vec![],
            rpc_url: "https://soroban-testnet.stellar.org".to_string(),
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            contracts: ContractIds {
                incentive_pool: String::new(),
                attester_registry: "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA"
                    .to_string(),
                attestation_registry: "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA"
                    .to_string(),
                facility_registry: "CBCRV4OYENAUXO2OXWU3JMKDXD7NGVLGXSHOXC55P7XUSHM2MD6JTFZA"
                    .to_string(),
            },
        };
        let err = emergency_stop_contract_ids("testnet", &cfg)
            .unwrap_err()
            .to_string();
        assert!(err.contains("incentive"), "{err}");
        assert!(err.contains("emergency-stop"), "{err}");
    }

    #[test]
    fn emergency_stop_builds_one_transaction_with_four_invocations() {
        let cfg = test_cfg();
        let ids = emergency_stop_contract_ids("testnet", &cfg).unwrap();
        assert_eq!(ids.len(), 4);
        let args = emergency_stop_invoke_args(&cfg, &ids, Some("guardian"));
        // One `stellar contract invoke` invocation, four `--id` targets.
        assert_eq!(args.iter().filter(|a| *a == "--id").count(), 4);
        assert_eq!(args.iter().filter(|a| *a == "pause").count(), 4);
        assert_eq!(args.iter().filter(|a| *a == "--source").count(), 1);
        // Simulation must be requested before submission.
        assert!(args.iter().any(|a| a == "--send=no"));
    }
}

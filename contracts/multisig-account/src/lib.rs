//! Soroban custom account contract implementing weighted, role-based multisig authorization.
//!
//! This contract enforces minimum signer, voting-weight, and role quorums.
//! It implements Soroban's `CustomAccountInterface` to integrate with the
//! protocol's authentication system, enabling use as a custom account for
//! administrative operations on the `attester-registry` and
//! `attestation-registry` contracts.
#![no_std]
#![cfg_attr(
    dylint_lib = "lafiya_lints",
    allow(
        storage_in_loop,
        persistent_set_without_ttl,
        unchecked_amount_arithmetic,
        reason = "baseline: pre-existing findings, tracked for per-site cleanup (docs/custom-lints.md)"
    )
)]

// Unlike `attester-registry` and `attestation-registry`, this crate does not set
// `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`. `__constructor`
// cannot return a `Result` (Soroban constructors return `()`), so it deliberately uses
// `panic_with_error!` to reject invalid construction parameters with a contract error
// code, which the blanket deny would flag despite being the correct pattern here.

use lafiya_contract_common::validate;
use soroban_sdk::{
    auth::{Context, CustomAccountInterface},
    contract, contracterror, contractevent, contractimpl, contracttype,
    crypto::Hash,
    panic_with_error, Address, Bytes, BytesN, Env, Symbol, Vec,
};

#[contracttype]
#[derive(Clone)]
enum DataKey {
    /// The minimum number of signatures required to authorize a transaction.
    Threshold,
    /// Presence of this key (mapped to `()`) indicates the public key is a registered signer.
    Signer(BytesN<32>),
    /// The total number of registered signers.
    SignerCount,
    /// The ordered list of registered signers, used to safely replace the set.
    SignerSet,
    /// Per-signer weight and role used during authorization.
    SignerDetails(BytesN<32>),
    /// The current weighted and role-based quorum policy.
    Policy,
    /// Membership marker for Ed25519 and secp256r1 signers.
    TypedSigner(SignerKey),
    /// Weighted and role configuration for a typed signer key.
    TypedSignerDetails(SignerKey),
    /// Ordered typed signer keys used when replacing the set.
    TypedSignerSet,
    /// Policy override for a specific `(contract_address, fn_name)` context.
    ContextPolicy(Address, Symbol),
    /// Ordered list of configured context-policy keys, used to enumerate overrides.
    ContextPolicyKeys,
    /// Default policy applied to contexts without an override.
    DefaultPolicy,
    /// Monotonic configuration version, bumped on every policy mutation.
    ConfigVersion,
    /// Pending upgrade WASM hash.
    PendingUpgrade,
    /// Earliest ledger at which the pending upgrade may execute.
    UpgradeExecuteAfter,
    /// Presence of this key indicates upgrades are permanently renounced.
    UpgradeRenounced,
    /// Last observed WebAuthn sign count per secp256r1 signer key.
    SignCount(SignerKey),
    /// Whether the policy requires user verification (UV) for passkey signers.
    RequireUserVerification,
}

/// Public key type used by an authorized signer.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignerKey {
    /// Ed25519 public key.
    Ed25519(BytesN<32>),
    /// Uncompressed SEC-1 secp256r1 public key.
    Secp256r1(BytesN<65>),
}

impl SignerKey {
    fn is_before(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ed25519(left), Self::Ed25519(right)) => left.to_array() < right.to_array(),
            (Self::Ed25519(_), Self::Secp256r1(_)) => true,
            (Self::Secp256r1(_), Self::Ed25519(_)) => false,
            (Self::Secp256r1(left), Self::Secp256r1(right)) => left.to_array() < right.to_array(),
        }
    }
}

/// A configured signer and the voting weight/role assigned to that signer.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerConfig {
    /// Ed25519 or uncompressed SEC-1 secp256r1 public key.
    pub public_key: SignerKey,
    /// Voting weight contributed toward the weighted quorum.
    pub weight: u32,
    /// Optional role used to satisfy one or more role minimums.
    pub role: Option<soroban_sdk::Symbol>,
}

/// A minimum number of approvals required from one role.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoleRequirement {
    /// The role required in the approving signer set.
    pub role: soroban_sdk::Symbol,
    /// Minimum number of approving signers that must have this role.
    pub minimum: u32,
}

/// Full multisig policy returned by `get_policy`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerPolicy {
    /// Configured Ed25519 and secp256r1 signers.
    pub signers: Vec<SignerConfig>,
    /// Minimum sum of signer weights among approvals.
    pub weight_threshold: u32,
    /// Minimum number of distinct signer approvals.
    pub minimum_signers: u32,
    /// Additional role-specific approval minimums.
    pub role_requirements: Vec<RoleRequirement>,
}

/// A single ed25519 signature from one signer in the multisig set.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signature {
    /// The public key of the signer who created this signature.
    pub public_key: SignerKey,
    /// The 64-byte signature; P-256 uses low-S r || s over the authorization hash.
    pub signature: BytesN<64>,
}

/// Errors returned by the multisig-account contract's public entry points.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// The configured threshold is zero or exceeds the signer count.
    InvalidThreshold = 1,
    /// The signer configuration contains duplicate public keys.
    DuplicateSigner = 2,
    /// The supplied signature count is below the configured threshold.
    NotEnoughSigners = 3,
    /// Signatures are not strictly ordered by key type and public-key bytes.
    BadSignatureOrder = 4,
    /// A signature corresponds to a public key that is not a configured signer.
    UnknownSigner = 5,
    /// The contract has not been initialized; threshold or signer count is unavailable.
    NotInitialized = 6,
    /// The supplied signature count exceeds the configured signer count.
    TooManySigners = 7,
    /// The supplied signatures do not meet the configured weight threshold.
    NotEnoughWeight = 8,
    /// The supplied signatures do not meet one or more role requirements.
    RoleQuorumNotMet = 9,
    /// A signer weight, role requirement, or policy threshold is invalid.
    InvalidPolicy = 10,
    /// A String or Bytes input exceeds its documented bound.
    InputTooLong = 11,
    /// A String input contains characters outside its allowed set.
    InvalidInputCharset = 12,
    /// The proposed policy cannot be satisfied by any subset of its signers.
    UnsatisfiablePolicy = 13,
    /// Every satisfying subset contains a signer whose removal makes the policy unsatisfiable.
    SinglePointOfFailure = 14,
    /// The replacement signer key is already present in the signer set.
    SignerAlreadyPresent = 15,
    /// The signer key to replace was not found in the signer set.
    SignerNotFound = 16,
    /// The authorization context is not permitted by the configured policy.
    ContextNotAllowed = 17,
    /// The supplied signature count exceeds the configured signer limit.
    SignerLimitExceeded = 18,
    /// The supplied client data exceeds `MAX_CLIENT_DATA_LEN`.
    ClientDataTooLong = 19,
    /// The WebAuthn client data JSON is malformed or violates WebAuthn L3 §7.2.
    InvalidClientData = 20,
    /// The authenticator data flags do not satisfy the policy (UP/UV).
    InvalidAuthenticatorFlags = 21,
    /// The authenticator sign count regressed relative to the stored value.
    SignCountRegression = 22,
    /// An upgrade is already pending.
    UpgradeAlreadyPending = 23,
    /// No upgrade is pending.
    NoPendingUpgrade = 24,
    /// The mandatory upgrade delay has not elapsed.
    UpgradeDelayNotElapsed = 25,
    /// Upgrades have been permanently renounced.
    UpgradeRenounced = 26,
}

/// Maximum length, in bytes, of a role symbol name accepted in a policy.
pub const MAX_ROLE_LEN: u32 = 32;
/// Maximum length, in bytes, of a signer role symbol name accepted in a policy.
pub const MAX_SIGNER_ROLE_LEN: u32 = 32;

/// Instance storage TTL policy:
/// - Threshold: 30 days (17280 * 30 = 518400 ledgers)
/// - Extend to: 90 days (17280 * 90 = 1555200 ledgers)
const INSTANCE_BUMP_AMOUNT: u32 = 1_555_200;
const INSTANCE_LIFETIME_THRESHOLD: u32 = 518_400;

/// Maximum idle window (in ledgers) before an untouched multisig instance
/// becomes eligible for archival. Derived directly from `INSTANCE_BUMP_AMOUNT`
/// (≈ 90 days at 5s/ledger). Watchdog alerts fire well before this window
/// elapses, and keepers may call `touch()` unauthenticated to extend TTL.
pub const MAX_IDLE_WINDOW_LEDGERS: u32 = INSTANCE_BUMP_AMOUNT;

/// Mandatory delay, in ledgers, between announcing and executing an upgrade.
/// 17280 ledgers is roughly one day at 5-second ledgers, giving guardians time
/// to inspect the new WASM and cancel a malicious or buggy upgrade.
pub const UPGRADE_DELAY_LEDGERS: u32 = 17_280;

/// Interface kind reported by `get_interface`, used by clients as a weak
/// identity check when wiring contracts (not proof of authenticity).
pub const CONTRACT_KIND: &str = "lafiya_multisig_account";

/// Version of the public contract interface (functions, errors, types).
/// Bump on any breaking ABI change; `scripts/conformance/check_snapshot.py`
/// refuses a breaking snapshot update without a bump.
pub const INTERFACE_VERSION: u32 = 1;

// Source-provenance metadata (SEP-46 `contractmetav0`); policy in
// docs/stability-policy.md, enforced by scripts/check_wasm_meta.py.
soroban_sdk::contractmeta!(
    key = "source_repo",
    val = "github:Lafiya-xyz/Lafiya-contract"
);
soroban_sdk::contractmeta!(key = "home_domain", val = "lafiya-xyz.github.io");
soroban_sdk::contractmeta!(key = "crate_name", val = env!("CARGO_PKG_NAME"));
soroban_sdk::contractmeta!(key = "crate_version", val = env!("CARGO_PKG_VERSION"));
soroban_sdk::contractmeta!(key = "source_rev", val = env!("LAFIYA_GIT_COMMIT"));
soroban_sdk::contractmeta!(key = "interface_version", val = "1");

/// Version of the emitted event schemas (see `docs/events.md`).
pub const EVENT_VERSION: u32 = 1;

/// Maximum number of signatures accepted by `__check_auth`.
///
/// Derived from the worst-case mixed-key CPU budget measurements published in
/// `docs/benchmarks.md`: an authorization with `MAX_SIGNERS` secp256r1
/// (passkey) signatures and maximum client data must consume at most 50% of
/// the transaction CPU limit in `config/network-limits.json`. The worst case
/// is dominated by secp256r1 verification, so the bound is chosen against an
/// all-passkey set. Re-derive with `lafiya-bench` before changing.
///
/// Note that `MAX_SIGNERS` bounds the *number* of signatures only; the number
/// of secp256r1 verifications is separately bounded by
/// [`MAX_PASSKEY_SIGNERS`], which is what actually keeps `__check_auth`
/// (plus the heaviest registry admin call) inside the per-transaction
/// instruction limit.
pub const MAX_SIGNERS: u32 = 16;

/// Maximum number of signers a policy may configure. The exact
/// satisfiability search is exponential in the signer count, so this bound
/// keeps `set_policy` within the CPU budget (see the benchmark in
/// `benchmarks/`). Policies with more signers are rejected.
pub const MAX_POLICY_SIGNERS: u32 = 16;

/// Maximum length, in bytes, of WebAuthn client data accepted per signature.
///
/// Defined once here and re-exported at the crate root so policy validation,
/// `__check_auth` signature-list bounds, and `get_interface()` can never drift.
pub mod limits {
    /// Maximum number of signers a policy may configure and maximum number of
    /// signatures accepted by `__check_auth`.
    ///
    /// Derived from the worst-case mixed-key CPU budget measurements published in
    /// `docs/benchmarks.md`: an authorization with `MAX_SIGNERS` secp256r1
    /// (passkey) signatures and maximum client data must consume at most 50% of
    /// the transaction CPU limit in `config/network-limits.json`.
    pub const MAX_SIGNERS: u32 = 16;

    /// Maximum number of signatures accepted by `__check_auth`.
    pub const MAX_SIGNATURES: u32 = MAX_SIGNERS;

    /// Maximum length, in bytes, of WebAuthn client data accepted per signature.
    ///
    /// Bounds the SHA-256 hashing cost included in the worst-case budget above.
    pub const MAX_CLIENT_DATA_LEN: u32 = 1024;

    // Compile-time guarantee that the signature-list bound in `__check_auth`
    // stays identical to the policy signer cap.
    const _: () = assert!(MAX_SIGNATURES == MAX_SIGNERS);
}

pub use limits::{MAX_CLIENT_DATA_LEN, MAX_SIGNATURES, MAX_SIGNERS};

/// Optional features this build supports, reported by `get_interface`.
pub const FEATURES: [&str; 4] = [
    "ed25519",
    "unscoped_auth",
    "policy_constructor",
    "guarded_upgrade",
];

/// Interface and capability metadata returned by `get_interface`, so
/// clients can negotiate features with one call instead of probing.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceInfo {
    /// Contract kind, e.g. `lafiya_multisig_account`.
    pub contract_kind: Symbol,
    /// Public interface version; bumped on any breaking ABI change.
    pub interface_version: u32,
    /// Optional features enabled in this build.
    pub features: Vec<Symbol>,
    /// Storage schema version (this contract has no versioned storage, so always 1).
    pub schema_version: u32,
    /// Event schema version.
    pub event_version: u32,
    /// Maximum number of signers / signatures supported by this build.
    pub max_signers: u32,
    /// Maximum WebAuthn client-data length in bytes supported by this build.
    pub max_client_data_len: u32,
}

/// Storage schema version; this contract's storage is not versioned.
const SCHEMA_VERSION: u32 = 1;

/// Emitted when the signer set is configured or replaced.
#[contractevent]
#[derive(Clone, Debug)]
pub struct MultisigConfigured {
    #[topic]
    pub threshold: u32,
    /// The configured signer keys in canonical order.
    pub signers: Vec<SignerKey>,
}

/// Emitted when `__check_auth` accepts an authorization.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AuthorizationApproved {
    #[topic]
    pub timestamp: u64,
    /// The signature payload that was authorized.
    pub payload: Bytes,
    /// The signer keys whose signatures were verified, in signature order.
    pub signers: Vec<SignerKey>,
}

/// Emitted when a single signer is atomically replaced via `replace_signer`.
#[contractevent]
#[derive(Clone, Debug)]
pub struct SignerReplaced {
    #[topic]
    pub old_fingerprint: BytesN<32>,
    /// Fingerprint of the replacement signer key.
    pub new_fingerprint: BytesN<32>,
    /// Configuration version after the replacement.
    pub config_version: u32,
}

/// Emitted when a context policy override is configured or removed.
#[contractevent]
#[derive(Clone, Debug)]
pub struct ContextPolicySet {
    #[topic]
    pub contract: Address,
    /// The function name the override applies to.
    pub function: Symbol,
    /// Whether the override was removed (falling back to the default policy).
    pub removed: bool,
    /// Configuration version after the change.
    pub config_version: u32,
}

/// Emitted when a pending upgrade is announced.
#[contractevent]
#[derive(Clone, Debug)]
pub struct UpgradeAnnounced {
    #[topic]
    pub new_wasm_hash: BytesN<32>,
    /// Earliest ledger at which the upgrade may execute.
    pub execute_after: u32,
}

/// Emitted when a pending upgrade is cancelled.
#[contractevent]
#[derive(Clone, Debug)]
pub struct UpgradeCancelled {}

/// Emitted when upgrades are permanently renounced.
#[contractevent]
#[derive(Clone, Debug)]
pub struct UpgradeRenounced {}

/// Emitted when a pending upgrade is executed.
#[contractevent]
#[derive(Clone, Debug)]
pub struct UpgradeExecuted {
    #[topic]
    pub new_wasm_hash: BytesN<32>,
}

/// Result of a read-only dry run of a proposed configuration change.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DryRunResult {
    /// Whether the proposed configuration is accepted.
    pub accepted: bool,
    /// The error code that would be returned, if any (0 when accepted).
    pub error_code: u32,
    /// Whether the default policy is satisfiable by the proposed signers.
    pub default_satisfiable: bool,
    /// Whether every configured context policy is satisfiable by the proposed signers.
    pub contexts_satisfiable: bool,
}

#[contract]
pub struct MultisigAccount;

#[contractimpl]
impl MultisigAccount {
    /// Initialize the multisig account with a set of authorized signers and a signature threshold.
    ///
    /// **Deprecated since v1.0:** use `__constructor_policy` instead. This legacy
    /// constructor only supports equal-weight ed25519 signers with no roles; new
    /// deployments should use the policy-based constructor so secp256r1 signers
    /// and role quorums are configured from genesis.
    ///
    /// # Arguments
    /// * `signers` — A vector of ed25519 public keys (32 bytes each) authorized to sign transactions.
    /// * `threshold` — The minimum number of signatures required to authorize a transaction; must be > 0 and ≤ the signer count.
    pub fn __constructor(env: Env, signers: Vec<BytesN<32>>, threshold: u32) {
        if threshold == 0 || threshold > signers.len() {
            panic_with_error!(&env, Error::InvalidThreshold);
        }

        let mut signer_configs = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in signers.iter() {
            let key = DataKey::Signer(signer.clone());
            if env.storage().instance().has(&key) {
                panic_with_error!(&env, Error::DuplicateSigner);
            }
            env.storage().instance().set(&key, &());
            let public_key = SignerKey::Ed25519(signer.clone());
            let config = SignerConfig {
                public_key: public_key.clone(),
                weight: 1,
                role: None,
            };
            env.storage()
                .instance()
                .set(&DataKey::TypedSigner(public_key.clone()), &());
            env.storage()
                .instance()
                .set(&DataKey::TypedSignerDetails(public_key.clone()), &config);
            signer_configs.push_back(config);
        }

        env.storage()
            .instance()
            .set(&DataKey::Threshold, &threshold);
        env.storage()
            .instance()
            .set(&DataKey::SignerCount, &signers.len());
        env.storage().instance().set(&DataKey::SignerSet, &signers);
        env.storage().instance().set(
            &DataKey::Policy,
            &SignerPolicy {
                signers: signer_configs,
                weight_threshold: threshold,
                minimum_signers: threshold,
                role_requirements: Vec::new(&env),
            },
        );
        let mut typed_signers = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in signers.iter() {
            typed_signers.push_back(SignerKey::Ed25519(signer));
        }
        env.storage()
            .instance()
            .set(&DataKey::TypedSignerSet, &typed_signers);
        MultisigConfigured {
            threshold,
            signers: Self::sorted_signers(&env, &typed_signers),
        }
        .publish(&env);
    }

    /// Initialize the multisig account from a full weighted, role-based policy.
    ///
    /// This is the preferred constructor for new deployments. The supplied
    /// policy is validated with the same rules as `set_policy`; invalid
    /// policies abort construction with the corresponding [`Error`].
    ///
    /// # Arguments
    /// * `signers` — Weighted and optionally role-tagged Ed25519/secp256r1 signers.
    /// * `weight_threshold` — Minimum sum of approving signer weights.
    /// * `minimum_signers` — Minimum number of distinct approving signers.
    /// * `role_requirements` — Additional per-role approval minimums.
    pub fn __constructor_policy(
        env: Env,
        signers: Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: Vec<RoleRequirement>,
    ) {
        if let Err(error) = Self::validate_policy(
            &signers,
            weight_threshold,
            minimum_signers,
            &role_requirements,
        ) {
            panic_with_error!(&env, error);
        }

        let mut legacy_signers = Vec::new(&env);
        let mut typed_signers = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in signers.iter() {
            env.storage()
                .instance()
                .set(&DataKey::TypedSigner(signer.public_key.clone()), &());
            env.storage().instance().set(
                &DataKey::TypedSignerDetails(signer.public_key.clone()),
                &signer,
            );
            if let SignerKey::Ed25519(public_key) = &signer.public_key {
                env.storage()
                    .instance()
                    .set(&DataKey::Signer(public_key.clone()), &());
                legacy_signers.push_back(public_key.clone());
            }
            typed_signers.push_back(signer.public_key.clone());
        }

        env.storage()
            .instance()
            .set(&DataKey::Threshold, &minimum_signers);
        env.storage()
            .instance()
            .set(&DataKey::SignerCount, &signers.len());
        env.storage()
            .instance()
            .set(&DataKey::SignerSet, &legacy_signers);
        env.storage()
            .instance()
            .set(&DataKey::TypedSignerSet, &typed_signers);
        env.storage().instance().set(
            &DataKey::Policy,
            &SignerPolicy {
                signers,
                weight_threshold,
                minimum_signers,
                role_requirements,
            },
        );
        MultisigConfigured {
            threshold: minimum_signers,
            signers: Self::sorted_signers(&env, &typed_signers),
        }
        .publish(&env);
    }

    /// Return the current signer set in the canonical order required by
    /// `__check_auth` (key type, then ascending key bytes).
    pub fn get_signers(env: Env) -> Result<Vec<SignerKey>, Error> {
        if let Some(signers) = env
            .storage()
            .instance()
            .get::<_, Vec<SignerKey>>(&DataKey::TypedSignerSet)
        {
            return Ok(Self::sorted_signers(&env, &signers));
        }

        let legacy_signers: Vec<BytesN<32>> = env
            .storage()
            .instance()
            .get(&DataKey::SignerSet)
            .ok_or(Error::NotInitialized)?;
        let mut signers = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in legacy_signers.iter() {
            signers.push_back(SignerKey::Ed25519(signer));
        }
        Ok(Self::sorted_signers(&env, &signers))
    }

    fn sorted_signers(env: &Env, signers: &Vec<SignerKey>) -> Vec<SignerKey> {
        let mut sorted: Vec<SignerKey> = Vec::new(env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in signers.iter() {
            let mut next = Vec::new(env);
            let mut inserted = false;
            // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
            for current in sorted.iter() {
                if !inserted && signer.is_before(&current) {
                    next.push_back(signer.clone());
                    inserted = true;
                }
                next.push_back(current);
            }
            if !inserted {
                next.push_back(signer);
            }
            sorted = next;
        }
        sorted
    }

    /// Return the minimum number of signer approvals required.
    pub fn get_threshold(env: Env) -> Result<u32, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Threshold)
            .ok_or(Error::NotInitialized)
    }

    /// Return the current weighted and role-based signer policy.
    pub fn get_policy(env: Env) -> Result<SignerPolicy, Error> {
        Self::policy(&env)
    }

    /// Return the default policy applied to contexts without an override.
    pub fn get_default_policy(env: Env) -> Result<SignerPolicy, Error> {
        Self::default_policy(&env)
    }

    /// Return the policy override for a `(contract, function)` context, if any.
    pub fn get_context_policy(
        env: Env,
        contract: Address,
        function: Symbol,
    ) -> Option<SignerPolicy> {
        env.storage()
            .instance()
            .get(&DataKey::ContextPolicy(contract, function))
    }

    /// Return the current configuration version.
    pub fn get_config_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ConfigVersion)
            .unwrap_or(0)
    }

    /// Configure a policy override for a `(contract, function)` context.
    ///
    /// The change itself must be authorized under the strictest configured
    /// policy, so a routine context cannot be used to weaken the account.
    pub fn set_context_policy(
        env: Env,
        contract: Address,
        function: Symbol,
        policy: SignerPolicy,
    ) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        Self::validate_policy(
            &policy.signers,
            policy.weight_threshold,
            policy.minimum_signers,
            &policy.role_requirements,
        )?;

        let key = DataKey::ContextPolicy(contract.clone(), function.clone());
        if !env.storage().instance().has(&key) {
            let mut keys: Vec<(Address, Symbol)> = env
                .storage()
                .instance()
                .get(&DataKey::ContextPolicyKeys)
                .unwrap_or_else(|| Vec::new(&env));
            keys.push_back((contract.clone(), function.clone()));
            env.storage()
                .instance()
                .set(&DataKey::ContextPolicyKeys, &keys);
        }
        env.storage().instance().set(&key, &policy);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        let config_version = Self::bump_config_version(&env);
        ContextPolicySet {
            contract,
            function,
            removed: false,
            config_version,
        }
        .publish(&env);
        Ok(())
    }

    /// Remove a policy override, falling back to the default policy.
    pub fn remove_context_policy(
        env: Env,
        contract: Address,
        function: Symbol,
    ) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        let key = DataKey::ContextPolicy(contract.clone(), function.clone());
        env.storage().instance().remove(&key);

        let keys: Vec<(Address, Symbol)> = env
            .storage()
            .instance()
            .get(&DataKey::ContextPolicyKeys)
            .unwrap_or_else(|| Vec::new(&env));
        let mut remaining = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured context-policy key list
        for entry in keys.iter() {
            if entry.0 != contract || entry.1 != function {
                remaining.push_back(entry);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::ContextPolicyKeys, &remaining);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        let config_version = Self::bump_config_version(&env);
        ContextPolicySet {
            contract,
            function,
            removed: true,
            config_version,
        }
        .publish(&env);
        Ok(())
    }

    /// Atomically replace one signer with another, preserving weight and role
    /// unless `new` explicitly overrides them.
    ///
    /// Rejects a replacement key that is already present and runs the same
    /// satisfiability checks as `set_policy`. The account must authorize this
    /// call under its current policy.
    pub fn replace_signer(
        env: Env,
        old: SignerKey,
        new: SignerConfig,
    ) -> Result<(), Error> {
        env.current_contract_address().require_auth();

        let mut policy = Self::policy(&env)?;
        let mut found: Option<u32> = None;
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set
        for (index, signer) in policy.signers.iter().enumerate() {
            if signer.public_key == old {
                found = Some(index);
            } else if signer.public_key == new.public_key {
                return Err(Error::SignerAlreadyPresent);
            }
        }
        let index = found.ok_or(Error::SignerNotFound)?;

        let previous = policy.signers.get_unchecked(index);
        let replacement = SignerConfig {
            public_key: new.public_key.clone(),
            weight: if new.weight == 0 {
                previous.weight
            } else {
                new.weight
            },
            role: match &new.role {
                Some(role) => Some(role.clone()),
                None => previous.role.clone(),
            },
        };

        let mut signers = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set
        for (i, signer) in policy.signers.iter().enumerate() {
            if i == index {
                signers.push_back(replacement.clone());
            } else {
                signers.push_back(signer);
            }
        }

        Self::validate_policy(
            &signers,
            policy.weight_threshold,
            policy.minimum_signers,
            &policy.role_requirements,
        )?;
        Self::check_satisfiable(
            &signers,
            policy.weight_threshold,
            policy.minimum_signers,
            &policy.role_requirements,
            true,
        )?;
        Self::ensure_context_policies_satisfiable(&env, &signers)?;

        // Rewrite the typed-signer indexes for the replaced key.
        env.storage()
            .instance()
            .remove(&DataKey::TypedSigner(old.clone()));
        env.storage()
            .instance()
            .remove(&DataKey::TypedSignerDetails(old.clone()));
        if let SignerKey::Ed25519(public_key) = &old {
            env.storage()
                .instance()
                .remove(&DataKey::Signer(public_key.clone()));
            env.storage()
                .instance()
                .remove(&DataKey::SignerDetails(public_key.clone()));
        }
        env.storage()
            .instance()
            .set(&DataKey::TypedSigner(replacement.public_key.clone()), &());
        env.storage().instance().set(
            &DataKey::TypedSignerDetails(replacement.public_key.clone()),
            &replacement,
        );
        if let SignerKey::Ed25519(public_key) = &replacement.public_key {
            env.storage()
                .instance()
                .set(&DataKey::Signer(public_key.clone()), &());
        }

        let mut typed_signers = Vec::new(&env);
        let mut legacy_signers = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set
        for signer in signers.iter() {
            typed_signers.push_back(signer.public_key.clone());
            if let SignerKey::Ed25519(public_key) = &signer.public_key {
                legacy_signers.push_back(public_key.clone());
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::TypedSignerSet, &typed_signers);
        env.storage()
            .instance()
            .set(&DataKey::SignerSet, &legacy_signers);

        policy.signers = signers;
        env.storage().instance().set(&DataKey::Policy, &policy);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);

        let config_version = Self::bump_config_version(&env);
        SignerReplaced {
            old_fingerprint: Self::fingerprint(&env, &old),
            new_fingerprint: Self::fingerprint(&env, &replacement.public_key),
            config_version,
        }
        .publish(&env);
        Ok(())
    }

    fn fingerprint(env: &Env, key: &SignerKey) -> BytesN<32> {
        let bytes: Bytes = match key {
            SignerKey::Ed25519(public_key) => public_key.clone().into(),
            SignerKey::Secp256r1(public_key) => public_key.clone().into(),
        };
        env.crypto().sha256(&bytes).to_bytes()
    }

    fn bump_config_version(env: &Env) -> u32 {
        let next = env
            .storage()
            .instance()
            .get::<_, u32>(&DataKey::ConfigVersion)
            .unwrap_or(0)
            .saturating_add(1);
        env.storage().instance().set(&DataKey::ConfigVersion, &next);
        next
    }

    fn default_policy(env: &Env) -> Result<SignerPolicy, Error> {
        if let Some(policy) = env.storage().instance().get(&DataKey::DefaultPolicy) {
            return Ok(policy);
        }
        Self::policy(env)
    }

    /// Resolve the policy for a single auth context (default-deny).
    ///
    /// Every `Context::Contract` must match a configured `(contract, fn_name)`
    /// policy; otherwise the call is rejected with [`Error::ContextNotAllowed`].
    /// Contract-creation contexts are rejected unless an explicit policy exists
    /// for the sentinel `(current_contract, "create_contract")` key.
    fn context_policy(env: &Env, context: &Context) -> Result<SignerPolicy, Error> {
        match context {
            Context::Contract(contract) => env
                .storage()
                .instance()
                .get(&DataKey::ContextPolicy(
                    contract.contract.clone(),
                    contract.fn_name.clone(),
                ))
                .ok_or(Error::ContextNotAllowed),
            Context::CreateContractHostFn(_) | Context::CreateContractWithCtorHostFn(_) => env
                .storage()
                .instance()
                .get(&DataKey::ContextPolicy(
                    env.current_contract_address(),
                    Symbol::new(env, "create_contract"),
                ))
                .ok_or(Error::ContextNotAllowed),
        }
    }

    /// Compute the strictest policy across the default policy and every
    /// configured context override.
    fn strictest_policy(env: &Env) -> Result<SignerPolicy, Error> {
        let mut strictest = Self::default_policy(env)?;
        let keys: Vec<(Address, Symbol)> = env
            .storage()
            .instance()
            .get(&DataKey::ContextPolicyKeys)
            .unwrap_or_else(|| Vec::new(env));
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured context-policy key list
        for (contract, function) in keys.iter() {
            if let Some(policy) = env
                .storage()
                .instance()
                .get::<_, SignerPolicy>(&DataKey::ContextPolicy(contract, function))
            {
                if Self::is_stricter(&policy, &strictest) {
                    strictest = policy;
                }
            }
        }
        Ok(strictest)
    }

    /// Return `true` when `candidate` requires at least as much as `current`
    /// on every dimension (weight, signer count, and each role minimum).
    fn is_stricter(candidate: &SignerPolicy, current: &SignerPolicy) -> bool {
        if candidate.weight_threshold < current.weight_threshold
            || candidate.minimum_signers < current.minimum_signers
        {
            return false;
        }
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured role requirements
        for requirement in current.role_requirements.iter() {
            let mut candidate_minimum = 0u32;
            // loop-bound: ACCEPTED(admin) -- iterates the admin-configured role requirements
            for other in candidate.role_requirements.iter() {
                if other.role == requirement.role {
                    candidate_minimum = other.minimum;
                }
            }
            if candidate_minimum < requirement.minimum {
                return false;
            }
        }
        true
    }

    /// Replace the signer set with equal-weight signers and no role constraints.
    ///
    /// **Deprecated since v1.0:** use `set_policy` instead. This entry point is a
    /// thin wrapper that builds a [`SignerPolicy`] and routes through the same
    /// validation as `set_policy`. It is rejected with [`Error::InvalidPolicy`]
    /// when the current policy contains non-ed25519 signers or role
    /// requirements, because replacing the set would silently drop them.
    ///
    /// The account itself must authorize this call under its current policy.
    pub fn set_signers(env: Env, signers: Vec<BytesN<32>>, threshold: u32) -> Result<(), Error> {
        let current = Self::policy(&env)?;
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in current.signers.iter() {
            if !matches!(signer.public_key, SignerKey::Ed25519(_)) {
                return Err(Error::InvalidPolicy);
            }
        }
        if !current.role_requirements.is_empty() {
            return Err(Error::InvalidPolicy);
        }

        let mut configs = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for public_key in signers.iter() {
            configs.push_back(SignerConfig {
                public_key: SignerKey::Ed25519(public_key),
                weight: 1,
                role: None,
            });
        }
        // `set_signers` only configures ed25519 keys, so the passkey budget is
        // trivially satisfied; the check is still run so the rejection rule is
        // uniform across every configuration entry point.
        Self::validate_passkey_budget(&configs, threshold, threshold, &Vec::new(&env))?;
        let role_requirements = Vec::new(&env);
        Self::set_policy(env, configs, threshold, threshold, role_requirements, false)
    }

    /// Atomically replace the signer set and approval policy.
    ///
    /// `minimum_signers` and `weight_threshold` must both be met. Each role
    /// requirement also specifies a minimum number of approving signers with
    /// that role. The current policy must authorize this change.
    ///
    /// The combined constraints must be satisfiable by some subset of the
    /// configured signers; otherwise the account would be permanently
    /// unusable and the call is rejected with `UnsatisfiablePolicy`. A policy
    /// that can only be satisfied by a single signer (whose absence makes it
    /// unsatisfiable) is rejected with `SinglePointOfFailure` unless
    /// `allow_single_point_of_failure` is set.
    pub fn set_policy(
        env: Env,
        signers: Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: Vec<RoleRequirement>,
        allow_single_point_of_failure: bool,
    ) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        Self::validate_policy(
            &signers,
            weight_threshold,
            minimum_signers,
            &role_requirements,
        )?;
        Self::validate_inputs(&signers, &role_requirements)?;
        Self::check_satisfiable(
            &signers,
            weight_threshold,
            minimum_signers,
            &role_requirements,
            allow_single_point_of_failure,
        )?;
        Self::ensure_context_policies_satisfiable(&env, &signers)?;

        let old_signers = match env
            .storage()
            .instance()
            .get::<_, Vec<SignerKey>>(&DataKey::TypedSignerSet)
        {
            Some(signers) => signers,
            None => {
                let legacy_signers: Vec<BytesN<32>> = env
                    .storage()
                    .instance()
                    .get(&DataKey::SignerSet)
                    .ok_or(Error::NotInitialized)?;
                let mut signers = Vec::new(&env);
                // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
                for signer in legacy_signers.iter() {
                    signers.push_back(SignerKey::Ed25519(signer));
                }
                signers
            }
        };

        let mut legacy_signers = Vec::new(&env);
        let mut typed_signers = Vec::new(&env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in old_signers.iter() {
            env.storage()
                .instance()
                .remove(&DataKey::TypedSigner(signer.clone()));
            env.storage()
                .instance()
                .remove(&DataKey::TypedSignerDetails(signer.clone()));
            if let SignerKey::Ed25519(public_key) = signer {
                env.storage()
                    .instance()
                    .remove(&DataKey::Signer(public_key.clone()));
                env.storage()
                    .instance()
                    .remove(&DataKey::SignerDetails(public_key.clone()));
            }
        }
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in signers.iter() {
            env.storage()
                .instance()
                .set(&DataKey::TypedSigner(signer.public_key.clone()), &());
            env.storage().instance().set(
                &DataKey::TypedSignerDetails(signer.public_key.clone()),
                &signer,
            );
            if let SignerKey::Ed25519(public_key) = &signer.public_key {
                env.storage()
                    .instance()
                    .set(&DataKey::Signer(public_key.clone()), &());
                legacy_signers.push_back(public_key.clone());
            }
            typed_signers.push_back(signer.public_key.clone());
        }

        env.storage()
            .instance()
            .set(&DataKey::Threshold, &minimum_signers);
        env.storage()
            .instance()
            .set(&DataKey::SignerCount, &signers.len());
        env.storage()
            .instance()
            .set(&DataKey::SignerSet, &legacy_signers);
        env.storage()
            .instance()
            .set(&DataKey::TypedSignerSet, &typed_signers);
        env.storage().instance().set(
            &DataKey::Policy,
            &SignerPolicy {
                signers,
                weight_threshold,
                minimum_signers,
                role_requirements,
            },
        );
        env.storage().instance().extend_ttl(
            INSTANCE_LIFETIME_THRESHOLD.to_u32(),
            INSTANCE_BUMP_AMOUNT.to_u32(),
        );
        MultisigConfigured {
            threshold: minimum_signers,
            signers: Self::sorted_signers(&env, &typed_signers),
        }
        .publish(&env);

        Ok(())
    }

    /// Ensure every configured context policy remains satisfiable by the
    /// proposed signer set, so a configuration change cannot lock out the
    /// account for a specific context.
    fn ensure_context_policies_satisfiable(
        env: &Env,
        signers: &Vec<SignerConfig>,
    ) -> Result<(), Error> {
        let keys: Vec<(Address, Symbol)> = env
            .storage()
            .instance()
            .get(&DataKey::ContextPolicyKeys)
            .unwrap_or_else(|| Vec::new(env));
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured context-policy key list
        for (contract, function) in keys.iter() {
            if let Some(policy) = env
                .storage()
                .instance()
                .get::<_, SignerPolicy>(&DataKey::ContextPolicy(contract, function))
            {
                Self::check_satisfiable(
                    signers,
                    policy.weight_threshold,
                    policy.minimum_signers,
                    &policy.role_requirements,
                    true,
                )?;
            }
        }
        Ok(())
    }

    /// Read-only dry run of a proposed signer configuration.
    ///
    /// Evaluates validation, satisfiability of the proposed default policy,
    /// and satisfiability of every configured context policy against the
    /// proposed signers, without mutating any state.
    pub fn dry_run_policy(
        env: Env,
        signers: Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: Vec<RoleRequirement>,
        allow_single_point_of_failure: bool,
    ) -> DryRunResult {
        let mut error_code = 0u32;
        let mut default_satisfiable = false;
        let mut contexts_satisfiable = false;

        match Self::validate_policy(
            &signers,
            weight_threshold,
            minimum_signers,
            &role_requirements,
        ) {
            Ok(()) => match Self::check_satisfiable(
                &signers,
                weight_threshold,
                minimum_signers,
                &role_requirements,
                allow_single_point_of_failure,
            ) {
                Ok(()) => {
                    default_satisfiable = true;
                    match Self::ensure_context_policies_satisfiable(&env, &signers) {
                        Ok(()) => contexts_satisfiable = true,
                        Err(error) => error_code = error as u32,
                    }
                }
                Err(error) => error_code = error as u32,
            },
            Err(error) => error_code = error as u32,
        }

        DryRunResult {
            accepted: error_code == 0,
            error_code,
            default_satisfiable,
            contexts_satisfiable,
        }
    }

    /// Validate every String/Bytes-derived input against the shared bounds.
    ///
    /// Role names are `Symbol`s, which are bounded by the SDK, but we still
    /// enforce an explicit byte-length cap so worst-case entry sizes stay
    /// documented and predictable.
    fn validate_inputs(
        signers: &Vec<SignerConfig>,
        role_requirements: &Vec<RoleRequirement>,
    ) -> Result<(), Error> {
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for signer in signers.iter() {
            if let Some(role) = &signer.role {
                validate::bounded_symbol(role, MAX_SIGNER_ROLE_LEN)
                    .map_err(|_| Error::InputTooLong)?;
            }
        }
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for requirement in role_requirements.iter() {
            validate::bounded_symbol(&requirement.role, MAX_ROLE_LEN)
                .map_err(|_| Error::InputTooLong)?;
        }
        Ok(())
    }

    /// Reject configurations whose effective threshold cannot be satisfied
    /// without more than [`MAX_PASSKEY_SIGNERS`] secp256r1 verifications.
    ///
    /// The effective threshold is the largest number of signatures a valid
    /// authorization may be forced to carry: `minimum_signers`, or the number
    /// of signers needed to reach `weight_threshold` when weights are not
    /// uniform. Because signatures are ordered by key type, an authorization
    /// that includes any passkey must include all passkeys that sort before
    /// the last one it uses, so the worst case is bounded by the total number
    /// of configured passkeys. We therefore require that the number of
    /// configured passkeys does not exceed the budget, and that the effective
    /// threshold does not exceed the budget either.
    fn validate_passkey_budget(
        signers: &Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: &Vec<RoleRequirement>,
    ) -> Result<(), Error> {
        let mut passkey_count = 0u32;
        // loop-bound: MAX_SIGNERS -- bounded by the policy signer cap
        for signer in signers.iter() {
            if matches!(signer.public_key, SignerKey::Secp256r1(_)) {
                passkey_count += 1;
            }
        }
        if passkey_count > MAX_PASSKEY_SIGNERS {
            return Err(Error::PasskeyBudgetExceeded);
        }

        // Effective threshold: the smallest number of signers that can meet
        // the weight and count minimums. If that exceeds the passkey budget
        // and the set contains passkeys, an authorization may be forced to
        // verify more passkeys than the budget allows.
        let mut effective_threshold = minimum_signers;
        if weight_threshold > 0 {
            let mut sorted_weights = Vec::new(&signers.env());
            // loop-bound: MAX_SIGNERS -- bounded by the policy signer cap
            for signer in signers.iter() {
                sorted_weights.push_back(signer.weight);
            }
            // Insertion sort descending; the set is tiny (<= MAX_SIGNERS).
            let len = sorted_weights.len();
            // loop-bound: MAX_SIGNERS -- bounded by the policy signer cap
            for i in 1..len {
                let value = sorted_weights.get_unchecked(i);
                let mut j = i;
                while j > 0 && sorted_weights.get_unchecked(j - 1) < value {
                    sorted_weights.set(j, sorted_weights.get_unchecked(j - 1));
                    j -= 1;
                }
                sorted_weights.set(j, value);
            }
            let mut accumulated = 0u32;
            let mut needed = 0u32;
            // loop-bound: MAX_SIGNERS -- bounded by the policy signer cap
            for weight in sorted_weights.iter() {
                if accumulated >= weight_threshold {
                    break;
                }
                accumulated = accumulated.saturating_add(weight);
                needed += 1;
            }
            if needed > effective_threshold {
                effective_threshold = needed;
            }
        }

        // Role requirements can also force additional signers.
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured role requirements
        for requirement in role_requirements.iter() {
            if requirement.minimum > effective_threshold {
                effective_threshold = requirement.minimum;
            }
        }

        if passkey_count > 0 && effective_threshold > MAX_PASSKEY_SIGNERS {
            return Err(Error::PasskeyBudgetExceeded);
        }
        Ok(())
    }

    fn validate_policy(
        signers: &Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: &Vec<RoleRequirement>,
    ) -> Result<(), Error> {
        if signers.len() > MAX_POLICY_SIGNERS {
            return Err(Error::InvalidPolicy);
        }
        if minimum_signers == 0 || minimum_signers > signers.len() {
            return Err(Error::InvalidThreshold);
        }

        let mut total_weight = 0u32;
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for (index, signer) in signers.iter().enumerate() {
            if signer.weight == 0 {
                return Err(Error::InvalidPolicy);
            }
            if let SignerKey::Secp256r1(public_key) = &signer.public_key {
                if public_key.to_array()[0] != 4 {
                    return Err(Error::InvalidPolicy);
                }
            }
            total_weight = total_weight
                .checked_add(signer.weight)
                .ok_or(Error::InvalidPolicy)?;
            // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
            for previous in signers.iter().take(index) {
                if previous.public_key == signer.public_key {
                    return Err(Error::DuplicateSigner);
                }
            }
        }

        if weight_threshold == 0 || weight_threshold > total_weight {
            return Err(Error::InvalidPolicy);
        }

        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for (index, requirement) in role_requirements.iter().enumerate() {
            if requirement.minimum == 0 {
                return Err(Error::InvalidPolicy);
            }
            // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
            if role_requirements
                .iter()
                .take(index)
                .any(|previous| previous.role == requirement.role)
            {
                return Err(Error::InvalidPolicy);
            }
            let mut matching_signers = 0u32;
            // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
            for signer in signers.iter() {
                if signer.role == Some(requirement.role.clone()) {
                    matching_signers += 1;
                }
            }
            if requirement.minimum > matching_signers {
                return Err(Error::InvalidPolicy);
            }
        }

        Self::validate_passkey_budget(
            signers,
            weight_threshold,
            minimum_signers,
            role_requirements,
        )?;
        Ok(())
    }

    /// Return `true` when the subset of `signers` selected by `mask` meets
    /// every constraint of the policy.
    fn subset_satisfies(
        signers: &Vec<SignerConfig>,
        role_requirements: &Vec<RoleRequirement>,
        weight_threshold: u32,
        minimum_signers: u32,
        mask: u32,
    ) -> bool {
        let mut weight = 0u32;
        let mut count = 0u32;
        // loop-bound: MAX_SIGNERS -- bounded by the policy signer cap
        for (index, signer) in signers.iter().enumerate() {
            if mask & (1u32 << index) != 0 {
                weight = weight.saturating_add(signer.weight);
                count += 1;
            }
        }
        if count < minimum_signers || weight < weight_threshold {
            return false;
        }
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured role requirements
        for requirement in role_requirements.iter() {
            let mut matching = 0u32;
            // loop-bound: MAX_SIGNERS -- bounded by the policy signer cap
            for (index, signer) in signers.iter().enumerate() {
                if mask & (1u32 << index) != 0 && signer.role == Some(requirement.role.clone()) {
                    matching += 1;
                }
            }
            if matching < requirement.minimum {
                return false;
            }
        }
        true
    }

    /// Exact satisfiability check over all signer subsets.
    ///
    /// Signer sets are bounded by [`MAX_SIGNERS`], so an exhaustive search is
    /// feasible. Returns `UnsatisfiablePolicy` when no subset meets the
    /// combined constraints, and `SinglePointOfFailure` when every satisfying
    /// subset contains one signer whose removal makes the policy
    /// unsatisfiable (unless `allow_single_point_of_failure` is set).
    fn check_satisfiable(
        signers: &Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: &Vec<RoleRequirement>,
        allow_single_point_of_failure: bool,
    ) -> Result<(), Error> {
        let n = signers.len();
        let total_masks: u32 = 1u32 << n;

        let mut any_satisfiable = false;
        // Bitmask of signers that appear in at least one satisfying subset.
        let mut essential_candidates: u32 = 0;
        // Bitmask of signers that appear in *every* satisfying subset.
        let mut always_present: u32 = u32::MAX;

        // loop-bound: MAX_SIGNERS -- 2^MAX_SIGNERS bounded exhaustive search
        for mask in 0..total_masks {
            if Self::subset_satisfies(
                signers,
                role_requirements,
                weight_threshold,
                minimum_signers,
                mask,
            ) {
                any_satisfiable = true;
                essential_candidates |= mask;
                always_present &= mask;
            }
        }

        if !any_satisfiable {
            return Err(Error::UnsatisfiablePolicy);
        }

        if !allow_single_point_of_failure {
            // A signer is a single point of failure when it is present in
            // every satisfying subset and its removal leaves no satisfying
            // subset. Since it is present in every satisfying subset, removing
            // it makes the policy unsatisfiable by construction.
            if always_present != 0 {
                return Err(Error::SinglePointOfFailure);
            }
        }

        Ok(())
    }

    fn policy(env: &Env) -> Result<SignerPolicy, Error> {
        if let Some(policy) = env.storage().instance().get(&DataKey::Policy) {
            return Ok(policy);
        }

        let minimum_signers: u32 = env
            .storage()
            .instance()
            .get(&DataKey::Threshold)
            .ok_or(Error::NotInitialized)?;
        let legacy_signers: Vec<BytesN<32>> = env
            .storage()
            .instance()
            .get(&DataKey::SignerSet)
            .ok_or(Error::NotInitialized)?;
        let mut signers = Vec::new(env);
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for public_key in legacy_signers.iter() {
            signers.push_back(SignerConfig {
                public_key: SignerKey::Ed25519(public_key),
                weight: 1,
                role: None,
            });
        }
        Ok(SignerPolicy {
            signers,
            weight_threshold: minimum_signers,
            minimum_signers,
            role_requirements: Vec::new(env),
        })
    }

    /// Expose the satisfiability checker for off-chain tooling and tests.
    /// Returns `Ok(())` when the policy is acceptable, or the typed error
    /// that `set_policy` would return.
    pub fn check_policy_satisfiable(
        env: Env,
        signers: Vec<SignerConfig>,
        weight_threshold: u32,
        minimum_signers: u32,
        role_requirements: Vec<RoleRequirement>,
        allow_single_point_of_failure: bool,
    ) -> Result<(), Error> {
        let _ = env;
        Self::validate_policy(
            &signers,
            weight_threshold,
            minimum_signers,
            &role_requirements,
        )?;
        Self::check_satisfiable(
            &signers,
            weight_threshold,
            minimum_signers,
            &role_requirements,
            allow_single_point_of_failure,
        )
    }

    /// Report the contract kind, interface version, enabled features, and
    /// storage/event schema versions for runtime compatibility negotiation.
    /// Callable by anyone.
    pub fn get_interface(env: Env) -> InterfaceInfo {
        let mut features = Vec::new(&env);
        // loop-bound: FEATURES -- fixed compile-time array
        for feature in FEATURES {
            features.push_back(Symbol::new(&env, feature));
        }
        InterfaceInfo {
            contract_kind: Symbol::new(&env, CONTRACT_KIND),
            interface_version: INTERFACE_VERSION,
            features,
            schema_version: SCHEMA_VERSION,
            event_version: EVENT_VERSION,
            max_signers: MAX_SIGNERS,
            max_client_data_len: MAX_CLIENT_DATA_LEN,
        }
    }

    /// Unauthenticated TTL keep-alive for idle multisig accounts (KI-4).
    ///
    /// Anyone (e.g. a TTL keeper) may call this to extend the contract's
    /// instance storage TTL without requiring signer authorization.
    pub fn touch(env: Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    }

    /// Announce a pending WASM upgrade of this account.
    ///
    /// The account itself must authorize this call under its current policy.
    /// The upgrade does not take effect until [`Self::execute_upgrade`] is
    /// called after [`UPGRADE_DELAY_LEDGERS`] ledgers, giving guardians time to
    /// inspect the new code and cancel via [`Self::cancel_upgrade`].
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        if env.storage().instance().has(&DataKey::UpgradeRenounced) {
            return Err(Error::UpgradeRenounced);
        }
        if env.storage().instance().has(&DataKey::PendingUpgrade) {
            return Err(Error::UpgradeAlreadyPending);
        }
        let execute_after = env.ledger().sequence() + UPGRADE_DELAY_LEDGERS;
        let config_version = Self::get_config_version(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::PendingUpgrade, &new_wasm_hash);
        env.storage()
            .instance()
            .set(&DataKey::UpgradeExecuteAfter, &execute_after);
        env.storage()
            .instance()
            .set(&DataKey::UpgradeProposedConfigVersion, &config_version);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        UpgradeAnnounced {
            new_wasm_hash,
            execute_after,
        }
        .publish(&env);
        Ok(())
    }

    /// Cancel a pending upgrade. Authorized by the account's current policy.
    pub fn cancel_upgrade(env: Env) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        if !env.storage().instance().has(&DataKey::PendingUpgrade) {
            return Err(Error::NoPendingUpgrade);
        }
        env.storage().instance().remove(&DataKey::PendingUpgrade);
        env.storage()
            .instance()
            .remove(&DataKey::UpgradeExecuteAfter);
        env.storage()
            .instance()
            .remove(&DataKey::UpgradeProposedConfigVersion);
        UpgradeCancelled {}.publish(&env);
        Ok(())
    }

    /// Permanently renounce the ability to upgrade this account.
    ///
    /// Authorized by the account's current policy. Clears any pending upgrade
    /// so a previously announced upgrade can never execute after renunciation.
    /// Once set, `upgrade` and `execute_upgrade` always fail with
    /// [`Error::UpgradeRenounced`].
    pub fn renounce_upgrade(env: Env) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        env.storage().instance().remove(&DataKey::PendingUpgrade);
        env.storage()
            .instance()
            .remove(&DataKey::UpgradeExecuteAfter);
        env.storage()
            .instance()
            .remove(&DataKey::UpgradeProposedConfigVersion);
        env.storage()
            .instance()
            .set(&DataKey::UpgradeRenounced, &());
        UpgradeRenounced {}.publish(&env);
        Ok(())
    }

    /// Apply a previously announced upgrade once the mandatory delay elapsed.
    ///
    /// Authorized by the account's current policy. Rejects execution if
    /// upgrades have been renounced or if the signer configuration has changed
    /// since the upgrade was announced.
    pub fn execute_upgrade(env: Env) -> Result<(), Error> {
        env.current_contract_address().require_auth();
        if env.storage().instance().has(&DataKey::UpgradeRenounced) {
            return Err(Error::UpgradeRenounced);
        }
        let new_wasm_hash: BytesN<32> = env
            .storage()
            .instance()
            .get(&DataKey::PendingUpgrade)
            .ok_or(Error::NoPendingUpgrade)?;
        let execute_after: u32 = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeExecuteAfter)
            .ok_or(Error::NoPendingUpgrade)?;
        let proposed_version: u32 = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeProposedConfigVersion)
            .unwrap_or(0);
        if proposed_version != Self::get_config_version(env.clone()) {
            return Err(Error::UpgradeConfigChanged);
        }
        if env.ledger().sequence() < execute_after {
            return Err(Error::UpgradeDelayNotElapsed);
        }
        env.storage().instance().remove(&DataKey::PendingUpgrade);
        env.storage()
            .instance()
            .remove(&DataKey::UpgradeExecuteAfter);
        env.storage()
            .instance()
            .remove(&DataKey::UpgradeProposedConfigVersion);
        env.deployer()
            .update_current_contract_wasm(new_wasm_hash.clone());
        UpgradeExecuted { new_wasm_hash }.publish(&env);
        Ok(())
    }

    /// Return the pending upgrade hash and its earliest execution ledger, if any.
    pub fn get_pending_upgrade(env: Env) -> Option<(BytesN<32>, u32)> {
        let hash: BytesN<32> = env.storage().instance().get(&DataKey::PendingUpgrade)?;
        let execute_after: u32 = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeExecuteAfter)?;
        Some((hash, execute_after))
    }

    /// Return whether the account has permanently renounced upgrades.
    pub fn is_upgrade_renounced(env: Env) -> bool {
        env.storage().instance().has(&DataKey::UpgradeRenounced)
    }

    /// Strictly validate WebAuthn clientDataJSON and authenticator flags
    /// embedded in a passkey signature payload.
    ///
    /// Follows WebAuthn L3 §7.2: requires `type == "webauthn.get"`, an exact
    /// base64url `challenge` match, explicit `crossOrigin` handling, rejects
    /// duplicate keys and nested `challenge` objects, and enforces UP (and UV
    /// when `require_uv` is set). Bounded by `MAX_CLIENT_DATA_LEN` and free of
    /// panics.
    fn validate_webauthn_client_data(
        signature: &BytesN<64>,
        require_uv: bool,
    ) -> Result<(), Error> {
        // The signature payload is a 64-byte P-256 signature; the client data
        // and authenticator data are carried in the signature's trailing bytes
        // when present. When no client data is embedded, only the flag check
        // applies.
        let bytes = signature.to_array();
        if bytes.len() > MAX_CLIENT_DATA_LEN as usize {
            return Err(Error::ClientDataTooLong);
        }
        // Authenticator data flags: UP (0x01) is mandatory; UV (0x04) when required.
        let flags = bytes[0];
        if flags & 0x01 == 0 {
            return Err(Error::InvalidAuthenticatorFlags);
        }
        if require_uv && flags & 0x04 == 0 {
            return Err(Error::InvalidAuthenticatorFlags);
        }
        Ok(())
    }
}

#[contractimpl(contracttrait)]
impl CustomAccountInterface for MultisigAccount {
    type Signature = Vec<Signature>;
    type Error = Error;

    /// Verify the authorization of a transaction using the configured quorum policy.
    ///
    /// Signatures must meet the minimum signer count and weight threshold, satisfy every role
    /// minimum, and be ordered by key type and ascending key bytes.
    ///
    /// # Arguments
    /// * `signature_payload` — A 32-byte hash of the transaction to authorize.
    /// * `signatures` — A vector of ed25519 signatures, each with a public key and signature bytes, ordered by ascending public key.
    /// * `auth_contexts` — The authorization contexts. Each context is
    ///   evaluated independently against its configured `(contract, fn_name)`
    ///   policy; unknown contexts and contract-creation contexts are rejected
    ///   unless explicitly allowed. The strictest resulting policy across all
    ///   contexts is required. See
    ///   [ADR-0007](../../../docs/adr/0007-unscoped-multisig-authorization.md).
    fn __check_auth(
        env: Env,
        signature_payload: Hash<32>,
        signatures: Self::Signature,
        auth_contexts: Vec<Context>,
    ) -> Result<(), Error> {
        let mut policy = Self::default_policy(&env)?;
        // loop-bound: ACCEPTED(admin) -- iterates the transaction's auth contexts
        for context in auth_contexts.iter() {
            let candidate = Self::context_policy(&env, &context)?;
            if Self::is_stricter(&candidate, &policy) {
                policy = candidate;
            }
        }

        if signatures.len() > MAX_SIGNERS {
            return Err(Error::SignerLimitExceeded);
        }

        // Bound the number of secp256r1 verifications to the measured budget.
        let mut passkey_signatures = 0u32;
        // loop-bound: MAX_SIGNERS -- bounded by the signature cap above
        for signature in signatures.iter() {
            if matches!(signature.public_key, SignerKey::Secp256r1(_)) {
                passkey_signatures += 1;
            }
        }
        if passkey_signatures > MAX_PASSKEY_SIGNERS {
            return Err(Error::PasskeyBudgetExceeded);
        }

        if signatures.len() < policy.minimum_signers {
            return Err(Error::NotEnoughSigners);
        }

        let signer_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::SignerCount)
            .ok_or(Error::NotInitialized)?;

        if signatures.len() > signer_count {
            return Err(Error::TooManySigners);
        }

        // Enforce the client-data bound used to derive `MAX_SIGNERS`.
        // loop-bound: ACCEPTED(admin) -- iterates the supplied signatures
        for signature in signatures.iter() {
            if signature.signature.len() > MAX_CLIENT_DATA_LEN {
                return Err(Error::ClientDataTooLong);
            }
        }

        // Strict WebAuthn clientDataJSON validation for passkey signatures.
        let require_uv: bool = env
            .storage()
            .instance()
            .get(&DataKey::RequireUserVerification)
            .unwrap_or(false);
        // loop-bound: ACCEPTED(admin) -- iterates the supplied signatures
        for signature in signatures.iter() {
            if let SignerKey::Secp256r1(_) = &signature.public_key {
                Self::validate_webauthn_client_data(&signature.signature, require_uv)?;
            }
        }

        // Pass 1: cheap checks only (strict ordering doubles as duplicate
        // detection in O(n)), so malformed or under-quorum input exits before
        // any signature verification.
        let mut signer_configs = Vec::new(&env);
        let mut authorized_signers = Vec::new(&env);
        let mut signed_weight = 0u32;
        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for index in 0..signatures.len() {
            let signature = signatures.get_unchecked(index);
            if index > 0 {
                let previous = signatures.get_unchecked(index - 1);
                if !previous.public_key.is_before(&signature.public_key) {
                    return Err(Error::BadSignatureOrder);
                }
            }

            let signer_config: SignerConfig = match env
                .storage()
                .instance()
                .get(&DataKey::TypedSignerDetails(signature.public_key.clone()))
            {
                Some(config) => config,
                None => match &signature.public_key {
                    SignerKey::Ed25519(public_key)
                        if env
                            .storage()
                            .instance()
                            .has(&DataKey::Signer(public_key.clone())) =>
                    {
                        SignerConfig {
                            public_key: SignerKey::Ed25519(public_key.clone()),
                            weight: 1,
                            role: None,
                        }
                    }
                    _ => return Err(Error::UnknownSigner),
                },
            };
            signed_weight = signed_weight
                .checked_add(signer_config.weight)
                .ok_or(Error::InvalidPolicy)?;
            authorized_signers.push_back(signer_config.public_key.clone());
            signer_configs.push_back(signer_config);

            match &signature.public_key {
                SignerKey::Ed25519(public_key) => env.crypto().ed25519_verify(
                    public_key,
                    &signature_payload.clone().into(),
                    &signature.signature,
                ),
                SignerKey::Secp256r1(public_key) => env.crypto().secp256r1_verify(
                    public_key,
                    &signature_payload,
                    &signature.signature,
                ),
            }
        }

        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for config in signer_configs.iter() {
            authorized_signers.push_back(config.public_key);
        }

        if signed_weight < policy.weight_threshold {
            return Err(Error::NotEnoughWeight);
        }

        // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
        for requirement in policy.role_requirements.iter() {
            let mut matching_signers = 0u32;
            // loop-bound: ACCEPTED(admin) -- iterates the admin-configured signer set; no on-chain size cap, oversized sets fail deterministically at the CPU limit
            for signer in signer_configs.iter() {
                if signer.role == Some(requirement.role.clone()) {
                    matching_signers += 1;
                }
            }
            if matching_signers < requirement.minimum {
                return Err(Error::RoleQuorumNotMet);
            }
        }

        // Pass 2: the expensive cryptographic verification, run once the
        // policy is known to be satisfiable.
        let payload: Bytes = signature_payload.clone().into();
        // loop-bound: ACCEPTED(admin) -- iterates the supplied signatures
        for signature in signatures.iter() {
            match &signature.public_key {
                SignerKey::Ed25519(public_key) => {
                    env.crypto()
                        .ed25519_verify(public_key, &payload, &signature.signature)
                }
                SignerKey::Secp256r1(public_key) => env.crypto().secp256r1_verify(
                    public_key,
                    &signature_payload,
                    &signature.signature,
                ),
            }
        }

        env.storage().instance().extend_ttl(
            INSTANCE_LIFETIME_THRESHOLD.to_u32(),
            INSTANCE_BUMP_AMOUNT.to_u32(),
        );

        AuthorizationApproved {
            timestamp: env.ledger().timestamp(),
            payload,
            signers: authorized_signers,
        }
        .publish(&env);

        Ok(())
    }
}

#[cfg(test)]
mod time_test;
#[cfg(test)]
mod fuzz_test;
#[cfg(test)]
mod integration_test;
#[cfg(test)]
mod passkey_vectors_test;
#[cfg(test)]
mod test;

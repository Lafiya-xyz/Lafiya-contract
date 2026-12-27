//! Soroban contract modelling licensed health facilities and the attesters
//! affiliated with them (issue #592, ADR-0019).
//!
//! The admin enrolls facilities and governs attester affiliations.
//! `attestation-registry` consults `is_affiliated` when an attestation names a
//! facility; verifiers use `was_affiliated_at` and `get_facility` to judge an
//! existing attestation later. Enumeration follows ADR-0017: no on-chain
//! directory, only a monotonic mutation cursor plus events.
//!
//! # Cross-contract call graph (acyclic)
//!
//! An affiliation is only *effective* while the attester is still active in
//! `attester-registry` (issue #684). Rather than have `attester-registry` call
//! back into this contract on removal or suspension (which would create a
//! cycle), the check is performed lazily here:
//!
//! ```text
//! attestation-registry ──▶ facility-registry ──▶ attester-registry
//! ```
//!
//! `facility-registry` never calls `attestation-registry`, and
//! `attester-registry` never calls `facility-registry`, so the graph is a DAG.
//! The lazy cross-check costs one extra cross-contract call per
//! `is_affiliated` / `get_effective_affiliation` invocation; callers that only
//! need the stored periods can use `was_affiliated_at`, which does not
//! cross-check.
#![no_std]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use lafiya_contract_common::{
    admin::{Admin, AdminError, AdminKeys},
    pausable::{Pausable, PausableKeys},
    validate,
};
use soroban_sdk::{
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype, Address,
    Bytes, BytesN, Env, String, Symbol, Vec,
};

const SCHEMA_VERSION: u32 = 2;

/// Contract kind reported by `get_interface`.
pub const CONTRACT_KIND: &str = "lafiya_facility_registry";
/// Public interface version, bumped on any breaking ABI change.
pub const INTERFACE_VERSION: u32 = 1;
/// Version of the emitted event schemas.
pub const EVENT_VERSION: u32 = 1;
/// Optional features this build supports, reported by `get_interface`.
pub const FEATURES: [&str; 3] = ["pause", "migrate", "portable_ids"];

/// Seconds a `propose_admin` proposal stays acceptable (30 days).
pub const ADMIN_PROPOSAL_TTL: u64 = 30 * 86_400;

/// Minimum ledgers between two effective `touch()` calls (about one hour).
pub const TOUCH_MIN_INTERVAL_LEDGERS: u32 = 720;

/// Maximum length of a normalized facility code or issuing authority. See
/// `docs/specs/facility-identifiers.md`.
pub const MAX_CODE_LEN: u32 = 64;
/// Maximum length of a jurisdiction (ISO 3166-2, e.g. `NG-LA`).
pub const MAX_JURISDICTION_LEN: u32 = 6;

/// Domain separator for portable facility identifiers (issue #689).
const FACILITY_ID_DOMAIN: &[u8] = b"lafiya.facility.v1";

/// Number of affiliation periods stored per page (issue #687). Pages are
/// fixed-size so no single storage entry grows without bound.
pub const AFFILIATION_PAGE_SIZE: u32 = 8;
/// Maximum number of pages retained per (facility, attester) pair.
pub const MAX_AFFILIATION_PAGES: u32 = 125;
/// Default page size returned by `get_affiliation_periods` when `limit` is 0.
pub const DEFAULT_PERIOD_LIMIT: u32 = 32;
/// Maximum page size accepted by `get_affiliation_periods`.
pub const MAX_PERIOD_LIMIT: u32 = 64;

/// Instance storage TTL policy, matching the other registries.
const INSTANCE_BUMP_AMOUNT: u32 = 1_555_200;
const INSTANCE_LIFETIME_THRESHOLD: u32 = 518_400;

/// Upper bound on enrolled facilities.
pub const MAX_FACILITIES: u64 = 10_000;
/// Upper bound on currently affiliated attesters per facility, bounding the
/// per-facility counter's state and the cost of an audit sweep.
pub const MAX_AFFILIATES_PER_FACILITY: u32 = 500;
/// Upper bound on retained affiliation periods per (facility, attester),
/// derived from the page layout.
pub const MAX_PERIODS: u32 = AFFILIATION_PAGE_SIZE * MAX_AFFILIATION_PAGES;

/// Portable facility identifier: `H(domain || jurisdiction ||
/// issuing_authority || facility_code)` (issue #689).
pub type FacilityId = BytesN<32>;

#[contracttype]
#[derive(Clone)]
enum DataKey {
    SchemaVersion,
    /// Highest facility id allocated (instance storage).
    FacilityCount,
    /// Monotonic mutation cursor (instance storage), per ADR-0017.
    MutationSeq,
    /// Local u64 alias -> facility record.
    Facility(u64),
    /// Portable id -> local u64 alias (issue #689).
    PortableId(FacilityId),
    /// External code hash -> local u64 alias (issue #689).
    ExternalCode(BytesN<32>),
    /// Fixed-size page of affiliation periods (issue #687).
    AffiliationPage(u64, Address, u32),
    /// Small header for a (facility, attester) pair (issue #687).
    AffiliationHeader(u64, Address),
    /// Number of attesters currently affiliated with a facility.
    AffiliateCount(u64),
    /// Ledger sequence of the last successful `touch()` (instance storage).
    LastTouch,
    /// Current admin (instance storage).
    Admin,
    /// Proposed admin awaiting `accept_admin` (instance storage).
    PendingAdmin,
    /// Timestamp after which the pending proposal lapses (instance storage).
    PendingAdminExpiresAt,
    /// Whether the contract is paused (instance storage).
    Paused,
    /// `attester-registry` used for the liveness cross-check (instance storage).
    AttesterRegistry,
}

struct Keys;

impl AdminKeys for Keys {
    type AdminKey = DataKey;
    type PendingAdminKey = DataKey;

    fn admin_key() -> DataKey {
        DataKey::Admin
    }

    fn pending_admin_key() -> DataKey {
        DataKey::PendingAdmin
    }
}

impl PausableKeys for Keys {
    type PauseKey = DataKey;

    fn pause_key() -> DataKey {
        DataKey::Paused
    }
}

/// The part of `attester-registry` this contract calls.
#[contractclient(name = "AttesterRegistryClient")]
pub trait AttesterRegistryInterface {
    fn is_attester(env: Env, attester: Address) -> bool;
}

/// Interface and capability metadata returned by `get_interface`. Same shape
/// as the other registries.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceInfo {
    pub contract_kind: Symbol,
    pub interface_version: u32,
    pub features: Vec<Symbol>,
    pub schema_version: u32,
    pub event_version: u32,
}

/// Why an affiliation is or is not effective right now (issue #684).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveAffiliation {
    /// The pair has an open affiliation period.
    pub affiliated: bool,
    /// `attester-registry` reports the attester as active.
    pub attester_active: bool,
    /// The facility is active.
    pub facility_active: bool,
}

/// Why a facility was deactivated (issue #688).
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeactivationReason {
    Closed = 0,
    LicenceLapsed = 1,
    Fraud = 2,
}

/// A licensed facility.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacilityInfo {
    /// Hash of the facility's off-chain license document.
    pub license_hash: BytesN<32>,
    /// ISO 3166-2 region the facility operates in, if recorded.
    pub region: Option<String>,
    pub enrolled_at: u64,
    /// A deactivated facility (for example a revoked license) has no valid
    /// affiliations.
    pub active: bool,
    pub deactivated_at: Option<u64>,
    /// Portable identifier (issue #689).
    pub facility_id: FacilityId,
    /// Hash of the external facility code used to derive `facility_id`.
    pub external_code_hash: BytesN<32>,
    /// Why the facility was last deactivated (issue #688): a
    /// `DeactivationReason` as `u32`, which is also how the enum is encoded.
    /// The SDK cannot encode an optional enum field under `testutils`.
    pub deactivation_reason: Option<u32>,
}

/// One continuous period of affiliation. `until` is exclusive.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffiliationPeriod {
    pub since: u64,
    pub until: Option<u64>,
}

/// Small, fixed-size header for a (facility, attester) pair (issue #687).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffiliationHeader {
    /// Total number of periods recorded across all pages.
    pub total: u32,
    /// Number of pages allocated.
    pub pages: u32,
    /// Latest period, mirrored for O(1) `is_affiliated`. Meaningless while
    /// `total` is 0. Not an `Option`: the SDK cannot encode an optional
    /// struct field under `testutils`.
    pub latest: AffiliationPeriod,
}

impl AffiliationHeader {
    fn open_period(&self) -> Option<AffiliationPeriod> {
        (self.total > 0 && self.latest.until.is_none()).then(|| self.latest.clone())
    }
}

/// One page of affiliation periods returned by `get_affiliation_periods`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffiliationPageResult {
    pub periods: Vec<AffiliationPeriod>,
    /// Cursor to pass for the next page, or `None` when exhausted.
    pub next_cursor: Option<u32>,
    pub total: u32,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// The contract has no admin configured.
    NotInitialized = 1,
    /// No facility exists with this id.
    FacilityNotFound = 2,
    /// The facility is deactivated.
    FacilityInactive = 3,
    /// The facility is already in the requested activation state.
    FacilityStateUnchanged = 4,
    /// The facility cap `MAX_FACILITIES` is reached.
    FacilityLimitReached = 5,
    /// The attester is already affiliated with the facility.
    AlreadyAffiliated = 6,
    /// The attester is not currently affiliated with the facility.
    NotAffiliated = 7,
    /// The facility already has `MAX_AFFILIATES_PER_FACILITY` attesters.
    AffiliateLimitReached = 8,
    /// The pair already has `MAX_PERIODS` retained affiliation periods.
    /// Permanent for the pair: history is never discarded (ADR-0019).
    PeriodLimitReached = 9,
    /// A `String` / `Bytes` input exceeded its documented bound.
    InputTooLong = 10,
    /// A `String` input contained characters outside its allowed set.
    InvalidCharset = 11,
    /// A facility code, authority or jurisdiction is not in normalized form.
    NotNormalized = 12,
    /// A facility with this external code is already enrolled.
    FacilityAlreadyEnrolled = 13,
    /// The contract is paused.
    ContractPaused = 14,
    /// No admin transfer is pending.
    NoPendingTransfer = 15,
    /// The pending admin transfer has expired.
    ProposalExpired = 16,
    /// The proposed admin is the current admin or this contract.
    InvalidAdminProposal = 17,
    /// Storage is already at the current schema version.
    MigrationNotRequired = 18,
    /// The stored data cannot be converted to the current schema in place.
    MigrationUnsupported = 19,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferProposed {
    #[topic]
    pub current_admin: Address,
    #[topic]
    pub proposed_admin: Address,
    pub expires_at: u64,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferred {
    #[topic]
    pub previous_admin: Address,
    #[topic]
    pub new_admin: Address,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferCancelled {
    #[topic]
    pub admin: Address,
    #[topic]
    pub proposed_admin: Address,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Paused {
    #[topic]
    pub by: Address,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Unpaused {
    #[topic]
    pub by: Address,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Upgraded {
    #[topic]
    pub new_wasm_hash: BytesN<32>,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct Migrated {
    pub from_version: u32,
    pub to_version: u32,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRegistryChanged {
    #[topic]
    pub attester_registry: Address,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct FacilityEnrolled {
    #[topic]
    pub facility_id: u64,
    pub license_hash: BytesN<32>,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct FacilityDeactivated {
    #[topic]
    pub facility_id: u64,
    pub reason: DeactivationReason,
    pub deactivated_at: u64,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct FacilityReactivated {
    #[topic]
    pub facility_id: u64,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterAffiliated {
    #[topic]
    pub facility_id: u64,
    #[topic]
    pub attester: Address,
    pub mutation_seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterDisaffiliated {
    #[topic]
    pub facility_id: u64,
    #[topic]
    pub attester: Address,
    pub mutation_seq: u64,
}

soroban_sdk::contractmeta!(
    key = "source_repo",
    val = "github:Lafiya-xyz/Lafiya-contract"
);
soroban_sdk::contractmeta!(key = "home_domain", val = "lafiya-xyz.github.io");
soroban_sdk::contractmeta!(key = "crate_name", val = env!("CARGO_PKG_NAME"));
soroban_sdk::contractmeta!(key = "crate_version", val = env!("CARGO_PKG_VERSION"));
soroban_sdk::contractmeta!(key = "source_rev", val = env!("LAFIYA_GIT_COMMIT"));

/// The facility registry contract.
#[contract]
pub struct FacilityRegistry;

#[contractimpl]
impl FacilityRegistry {
    /// Configure the admin at deployment.
    pub fn __constructor(env: Env, admin: Address) {
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::SchemaVersion, &SCHEMA_VERSION);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    }

    pub fn get_admin(env: Env) -> Result<Address, Error> {
        Self::admin(&env)
    }

    pub fn get_schema_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::SchemaVersion)
            .unwrap_or(1)
    }

    /// Contract kind, versions and features, for compatibility negotiation.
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
            schema_version: Self::get_schema_version(env.clone()),
            event_version: EVENT_VERSION,
        }
    }

    /// Propose a new admin, replacing any pending proposal. Requires the
    /// admin. The proposal lapses after `ADMIN_PROPOSAL_TTL`.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        let current_admin = Self::admin(&env)?;
        Admin::propose::<Keys>(&env, new_admin.clone()).map_err(Self::map_admin_error)?;
        if new_admin == current_admin || new_admin == env.current_contract_address() {
            return Err(Error::InvalidAdminProposal);
        }
        let expires_at = env.ledger().timestamp().saturating_add(ADMIN_PROPOSAL_TTL);
        env.storage()
            .instance()
            .set(&DataKey::PendingAdminExpiresAt, &expires_at);
        let mutation_seq = Self::bump_seq(&env);
        AdminTransferProposed {
            current_admin,
            proposed_admin: new_admin,
            expires_at,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// Complete a proposed transfer. Requires the pending admin.
    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let new_admin = Self::get_pending_admin(env.clone()).ok_or(Error::NoPendingTransfer)?;
        let expires_at: u64 = env
            .storage()
            .instance()
            .get(&DataKey::PendingAdminExpiresAt)
            .unwrap_or(0);
        if env.ledger().timestamp() > expires_at {
            return Err(Error::ProposalExpired);
        }
        let previous_admin = Admin::accept::<Keys>(&env).map_err(Self::map_admin_error)?;
        env.storage()
            .instance()
            .remove(&DataKey::PendingAdminExpiresAt);
        let mutation_seq = Self::bump_seq(&env);
        AdminTransferred {
            previous_admin,
            new_admin,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraw the pending admin proposal. Requires the admin.
    pub fn cancel_admin_proposal(env: Env) -> Result<(), Error> {
        let admin = Self::admin(&env)?;
        admin.require_auth();
        let proposed_admin =
            Self::get_pending_admin(env.clone()).ok_or(Error::NoPendingTransfer)?;
        env.storage().instance().remove(&DataKey::PendingAdmin);
        env.storage()
            .instance()
            .remove(&DataKey::PendingAdminExpiresAt);
        let mutation_seq = Self::bump_seq(&env);
        AdminTransferCancelled {
            admin,
            proposed_admin,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// The proposed admin, if any. May already have expired.
    pub fn get_pending_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    /// Block `enroll_facility`, `reactivate_facility` and
    /// `affiliate_attester`. Deactivation, disaffiliation, administration and
    /// reads stay available (docs/PAUSE-POLICY.md). Requires the admin.
    pub fn pause(env: Env) -> Result<(), Error> {
        let by = Self::admin(&env)?;
        by.require_auth();
        Pausable::pause::<Keys>(&env).map_err(|_| Error::ContractPaused)?;
        let mutation_seq = Self::bump_seq(&env);
        Paused { by, mutation_seq }.publish(&env);
        Ok(())
    }

    /// Resume normal operation. Requires the admin.
    pub fn unpause(env: Env) -> Result<(), Error> {
        let by = Self::admin(&env)?;
        by.require_auth();
        Pausable::unpause::<Keys>(&env).map_err(|_| Error::ContractPaused)?;
        let mutation_seq = Self::bump_seq(&env);
        Unpaused { by, mutation_seq }.publish(&env);
        Ok(())
    }

    pub fn is_paused(env: Env) -> bool {
        Pausable::is_paused::<Keys>(&env)
    }

    /// Replace the contract's wasm. Requires the admin. Call `migrate`
    /// afterwards when the new build raises the schema version.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        #[allow(deprecated)]
        env.deployer()
            .update_current_contract_wasm(new_wasm_hash.clone());
        let mutation_seq = Self::bump_seq(&env);
        Upgraded {
            new_wasm_hash,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// Move storage to the current schema version. Requires the admin.
    ///
    /// Schema 1 facilities carry no jurisdiction, authority or code, so their
    /// portable ids cannot be derived. An instance that already enrolled
    /// facilities under schema 1 is therefore refused with
    /// `MigrationUnsupported` instead of being marked as migrated.
    pub fn migrate(env: Env) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        let from_version = Self::get_schema_version(env.clone());
        if from_version >= SCHEMA_VERSION {
            return Err(Error::MigrationNotRequired);
        }
        if Self::get_facility_count(env.clone()) > 0 {
            return Err(Error::MigrationUnsupported);
        }
        env.storage()
            .instance()
            .set(&DataKey::SchemaVersion, &SCHEMA_VERSION);
        let mutation_seq = Self::bump_seq(&env);
        Migrated {
            from_version,
            to_version: SCHEMA_VERSION,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// Set the `attester-registry` consulted for attester liveness. Until it
    /// is set no affiliation is effective. Requires the admin.
    pub fn set_attester_registry(env: Env, attester_registry: Address) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::AttesterRegistry, &attester_registry);
        let mutation_seq = Self::bump_seq(&env);
        AttesterRegistryChanged {
            attester_registry,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    pub fn get_attester_registry(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::AttesterRegistry)
    }

    /// Enroll a facility and return its local u64 alias. Requires the admin.
    ///
    /// The portable id is derived from `jurisdiction`, `issuing_authority`
    /// and `facility_code` (issue #689). The external code hash is also
    /// indexed for lookup.
    ///
    /// All three must already be normalized (`NotNormalized` otherwise), and
    /// an external code can be enrolled once per country
    /// (`FacilityAlreadyEnrolled`). See `docs/specs/facility-identifiers.md`.
    pub fn enroll_facility(
        env: Env,
        license_hash: BytesN<32>,
        region: Option<String>,
        jurisdiction: String,
        issuing_authority: String,
        facility_code: String,
    ) -> Result<u64, Error> {
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;
        let portable = Self::derive_facility_id_inner(
            &env,
            &jurisdiction,
            &issuing_authority,
            &facility_code,
        )?;
        let external_hash = Self::hash_external_code_inner(&env, &jurisdiction, &facility_code)?;
        let persistent = env.storage().persistent();
        if persistent.has(&DataKey::ExternalCode(external_hash.clone()))
            || persistent.has(&DataKey::PortableId(portable.clone()))
        {
            return Err(Error::FacilityAlreadyEnrolled);
        }
        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::FacilityCount)
            .unwrap_or(0)
            + 1;
        if id > MAX_FACILITIES {
            return Err(Error::FacilityLimitReached);
        }
        if let Some(region) = region.as_ref() {
            validate::region_code(region).map_err(Self::map_validation_error)?;
        }
        env.storage().instance().set(&DataKey::FacilityCount, &id);
        Self::save_facility(
            &env,
            id,
            &FacilityInfo {
                license_hash: license_hash.clone(),
                region,
                enrolled_at: env.ledger().timestamp(),
                active: true,
                deactivated_at: None,
                facility_id: portable.clone(),
                external_code_hash: external_hash.clone(),
                deactivation_reason: None,
            },
        );
        Self::save_portable_index(&env, &portable, id);
        Self::save_external_index(&env, &external_hash, id);
        let mutation_seq = Self::bump_seq(&env);
        FacilityEnrolled {
            facility_id: id,
            license_hash,
            mutation_seq,
        }
        .publish(&env);
        Ok(id)
    }

    /// Deactivate a facility. Its attesters stop counting as affiliated
    /// immediately; recorded affiliation periods are kept for audit.
    /// Requires the admin.
    pub fn deactivate_facility(
        env: Env,
        facility_id: u64,
        reason: DeactivationReason,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        let mut info = Self::facility(&env, facility_id)?;
        if !info.active {
            return Err(Error::FacilityStateUnchanged);
        }
        let now = env.ledger().timestamp();
        info.active = false;
        info.deactivated_at = Some(now);
        info.deactivation_reason = Some(reason as u32);
        Self::save_facility(&env, facility_id, &info);
        let mutation_seq = Self::bump_seq(&env);
        FacilityDeactivated {
            facility_id,
            reason,
            deactivated_at: now,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// Reactivate a deactivated facility. Open affiliations resume.
    /// Requires the admin.
    pub fn reactivate_facility(env: Env, facility_id: u64) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;
        let mut info = Self::facility(&env, facility_id)?;
        if info.active {
            return Err(Error::FacilityStateUnchanged);
        }
        info.active = true;
        info.deactivated_at = None;
        info.deactivation_reason = None;
        Self::save_facility(&env, facility_id, &info);
        let mutation_seq = Self::bump_seq(&env);
        FacilityReactivated {
            facility_id,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// Affiliate `attester` with an active facility. Requires the admin.
    ///
    /// Re-affiliating at the exact timestamp the last period ended reopens
    /// that period, which loses no history and uses no new storage. Otherwise
    /// a new period is appended, up to `MAX_PERIODS`; beyond that the call
    /// fails with `PeriodLimitReached` and changes nothing.
    pub fn affiliate_attester(env: Env, facility_id: u64, attester: Address) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        Self::require_not_paused(&env)?;
        if !Self::facility(&env, facility_id)?.active {
            return Err(Error::FacilityInactive);
        }
        let mut header = Self::header(&env, facility_id, &attester);
        if header.open_period().is_some() {
            return Err(Error::AlreadyAffiliated);
        }
        let now = env.ledger().timestamp();
        let reopened =
            (header.total > 0 && header.latest.until == Some(now)).then(|| AffiliationPeriod {
                since: header.latest.since,
                until: None,
            });
        if reopened.is_none() && header.total >= MAX_PERIODS {
            return Err(Error::PeriodLimitReached);
        }
        let count = Self::affiliate_count(&env, facility_id);
        if count >= MAX_AFFILIATES_PER_FACILITY {
            return Err(Error::AffiliateLimitReached);
        }
        if let Some(period) = reopened {
            Self::overwrite_last_period(&env, facility_id, &attester, &header, period.clone());
            header.latest = period;
        } else {
            let period = AffiliationPeriod {
                since: now,
                until: None,
            };
            Self::append_period(&env, facility_id, &attester, &mut header, period);
        }
        Self::save_header(&env, facility_id, &attester, &header);
        Self::save_count(&env, facility_id, count + 1);
        let mutation_seq = Self::bump_seq(&env);
        AttesterAffiliated {
            facility_id,
            attester,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    /// End `attester`'s open affiliation. Attestations already made for the
    /// facility keep their stored scope; `was_affiliated_at` still answers
    /// for the earlier period. Requires the admin.
    pub fn disaffiliate_attester(
        env: Env,
        facility_id: u64,
        attester: Address,
    ) -> Result<(), Error> {
        Self::admin(&env)?.require_auth();
        Self::facility(&env, facility_id)?;
        let mut header = Self::header(&env, facility_id, &attester);
        let Some(mut last) = header.open_period() else {
            return Err(Error::NotAffiliated);
        };
        last.until = Some(env.ledger().timestamp());
        Self::overwrite_last_period(&env, facility_id, &attester, &header, last.clone());
        header.latest = last;
        Self::save_header(&env, facility_id, &attester, &header);
        let count = Self::affiliate_count(&env, facility_id);
        Self::save_count(&env, facility_id, count.saturating_sub(1));
        let mutation_seq = Self::bump_seq(&env);
        AttesterDisaffiliated {
            facility_id,
            attester,
            mutation_seq,
        }
        .publish(&env);
        Ok(())
    }

    pub fn get_facility(env: Env, facility_id: u64) -> Option<FacilityInfo> {
        Self::facility(&env, facility_id).ok()
    }

    pub fn get_facility_count(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::FacilityCount)
            .unwrap_or(0)
    }

    pub fn is_facility_active(env: Env, facility_id: u64) -> bool {
        Self::facility(&env, facility_id).is_ok_and(|info| info.active)
    }

    /// Number of attesters currently affiliated with the facility.
    pub fn get_affiliate_count(env: Env, facility_id: u64) -> u32 {
        Self::affiliate_count(&env, facility_id)
    }

    /// Whether `attester` is affiliated with `facility_id` right now, the
    /// facility is active, and the attester is still active in
    /// `attester-registry`.
    ///
    /// The attester check is a lazy cross-contract call (see the module docs);
    /// it costs one extra invocation. If no `attester-registry` is configured
    /// the attester is treated as inactive, so stale affiliations can never be
    /// effective by omission.
    pub fn is_affiliated(env: Env, facility_id: u64, attester: Address) -> bool {
        let effective = Self::effective_affiliation(&env, facility_id, &attester);
        effective.affiliated && effective.attester_active && effective.facility_active
    }

    /// Explain whether an affiliation is effective and why (issue #684).
    ///
    /// `affiliated` reflects the stored open period; `attester_active` is the
    /// lazy `attester-registry::is_attester` cross-check; `facility_active` is
    /// this contract's own facility state. The affiliation is effective only
    /// when all three are true.
    pub fn get_effective_affiliation(
        env: Env,
        facility_id: u64,
        attester: Address,
    ) -> EffectiveAffiliation {
        Self::effective_affiliation(&env, facility_id, &attester)
    }

    /// Whether `attester` was affiliated with `facility_id` at `timestamp`,
    /// ignoring the facility's present activation state. Verifiers combine
    /// this with `get_facility` to judge a stored attestation.
    ///
    /// Implemented as a binary search over page boundaries (issue #687), so
    /// the read cost is O(log n) storage entries: at most 9 (header, 7
    /// probes and the candidate page) at `MAX_AFFILIATION_PAGES`.
    pub fn was_affiliated_at(
        env: Env,
        facility_id: u64,
        attester: Address,
        timestamp: u64,
    ) -> bool {
        let header = Self::header(&env, facility_id, &attester);
        if header.total == 0 {
            return false;
        }
        // Find the last page whose first period starts at or before
        // `timestamp`. Periods are ordered and disjoint, so the answer, if
        // any, lives in that page.
        let mut lo: u32 = 0;
        let mut hi: u32 = header.pages;
        // loop-bound: MAX_AFFILIATION_PAGES -- binary search over <=125 pages, <=7 reads
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let page = Self::page(&env, facility_id, &attester, mid);
            let first_since = page.first().map(|p| p.since).unwrap_or(u64::MAX);
            if first_since <= timestamp {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let candidate = lo.saturating_sub(1);
        let page = Self::page(&env, facility_id, &attester, candidate);
        page.iter()
            // loop-bound: AFFILIATION_PAGE_SIZE -- one page, in-memory
            .any(|p| p.since <= timestamp && p.until.is_none_or(|until| timestamp < until))
    }

    /// Retained affiliation periods for the pair, oldest first, paginated
    /// (issue #687). `cursor` is the index of the first period to return;
    /// `limit` is clamped to `MAX_PERIOD_LIMIT` (0 means
    /// `DEFAULT_PERIOD_LIMIT`).
    pub fn get_affiliation_periods(
        env: Env,
        facility_id: u64,
        attester: Address,
        cursor: u32,
        limit: u32,
    ) -> AffiliationPageResult {
        let header = Self::header(&env, facility_id, &attester);
        let effective_limit = if limit == 0 {
            DEFAULT_PERIOD_LIMIT
        } else {
            limit.min(MAX_PERIOD_LIMIT)
        };
        let mut periods = Vec::new(&env);
        if cursor >= header.total {
            return AffiliationPageResult {
                periods,
                next_cursor: None,
                total: header.total,
            };
        }
        let end = cursor.saturating_add(effective_limit).min(header.total);
        let mut idx = cursor;
        // loop-bound: MAX_PERIOD_LIMIT -- <=64 periods per call
        while idx < end {
            let page_no = idx / AFFILIATION_PAGE_SIZE;
            let offset = idx % AFFILIATION_PAGE_SIZE;
            let page = Self::page(&env, facility_id, &attester, page_no);
            if let Some(period) = page.get(offset) {
                periods.push_back(period);
            }
            idx += 1;
        }
        let next_cursor = if end < header.total { Some(end) } else { None };
        AffiliationPageResult {
            periods,
            next_cursor,
            total: header.total,
        }
    }

    /// Look up a facility by its portable id (issue #689).
    pub fn get_facility_by_portable_id(env: Env, facility_id: FacilityId) -> Option<FacilityInfo> {
        let local: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::PortableId(facility_id))?;
        Self::facility(&env, local).ok()
    }

    /// Look up a facility by the hash of its external code (issue #689).
    pub fn get_facility_by_external_code(
        env: Env,
        external_code_hash: BytesN<32>,
    ) -> Option<FacilityInfo> {
        let local: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::ExternalCode(external_code_hash))?;
        Self::facility(&env, local).ok()
    }

    /// Derive the canonical portable id for an external facility code
    /// (issue #689). Exposed so bindings and CLI can compute it off-chain.
    pub fn derive_facility_id(
        env: Env,
        jurisdiction: String,
        issuing_authority: String,
        facility_code: String,
    ) -> Result<FacilityId, Error> {
        Self::derive_facility_id_inner(&env, &jurisdiction, &issuing_authority, &facility_code)
    }

    /// Hash of the external facility code, used for lookup (issue #689). Only
    /// the country part of `jurisdiction` is hashed, so `NG` and `NG-LA`
    /// resolve the same national code. Inputs must be normalized.
    pub fn hash_external_code(
        env: Env,
        jurisdiction: String,
        facility_code: String,
    ) -> Result<BytesN<32>, Error> {
        Self::hash_external_code_inner(&env, &jurisdiction, &facility_code)
    }

    /// Monotonic cursor incremented by every mutation, letting an indexer
    /// prove it observed every event (ADR-0017).
    pub fn get_mutation_seq(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MutationSeq)
            .unwrap_or(0)
    }

    /// Permissionless TTL keep-alive (issue #717).
    ///
    /// Extends the instance and code TTLs so a low-traffic deployment does
    /// not archive. Works while paused and requires no auth: the caller pays
    /// the extension fees.
    ///
    /// Returns `true` when the TTLs were extended, `false` when the call was
    /// throttled because `TOUCH_MIN_INTERVAL_LEDGERS` has not elapsed since
    /// the previous `touch()`. Throttling bounds griefing: an attacker cannot
    /// force repeated paid extensions more often than the interval.
    pub fn touch(env: Env) -> bool {
        let now = env.ledger().sequence();
        let last: u32 = env
            .storage()
            .instance()
            .get(&DataKey::LastTouch)
            .unwrap_or(0);
        if now.saturating_sub(last) < TOUCH_MIN_INTERVAL_LEDGERS {
            return false;
        }
        env.storage().instance().set(&DataKey::LastTouch, &now);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        env.deployer().extend_ttl(
            env.current_contract_address(),
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
        true
    }
}

impl FacilityRegistry {
    /// Map a shared validation failure onto this contract's typed error.
    fn map_validation_error(err: validate::ValidationError) -> Error {
        match err {
            validate::ValidationError::TooLong => Error::InputTooLong,
            validate::ValidationError::InvalidCharset | validate::ValidationError::Empty => {
                Error::InvalidCharset
            }
        }
    }

    fn map_admin_error(err: AdminError) -> Error {
        match err {
            AdminError::NotInitialized => Error::NotInitialized,
            AdminError::NoPendingTransfer => Error::NoPendingTransfer,
        }
    }

    fn admin(env: &Env) -> Result<Address, Error> {
        Admin::get::<Keys>(env).map_err(Self::map_admin_error)
    }

    fn require_not_paused(env: &Env) -> Result<(), Error> {
        Pausable::require_not_paused::<Keys>(env).map_err(|_| Error::ContractPaused)
    }

    fn effective_affiliation(
        env: &Env,
        facility_id: u64,
        attester: &Address,
    ) -> EffectiveAffiliation {
        let affiliated = Self::header(env, facility_id, attester)
            .open_period()
            .is_some();
        // Fails closed: an unset or failing registry means "not active".
        let attester_active = Self::get_attester_registry(env.clone()).is_some_and(|registry| {
            matches!(
                AttesterRegistryClient::new(env, &registry).try_is_attester(attester),
                Ok(Ok(true))
            )
        });
        EffectiveAffiliation {
            affiliated,
            attester_active,
            facility_active: Self::is_facility_active(env.clone(), facility_id),
        }
    }

    fn facility(env: &Env, facility_id: u64) -> Result<FacilityInfo, Error> {
        env.storage()
            .persistent()
            .get(&DataKey::Facility(facility_id))
            .ok_or(Error::FacilityNotFound)
    }

    fn save_facility(env: &Env, facility_id: u64, info: &FacilityInfo) {
        let key = DataKey::Facility(facility_id);
        env.storage().persistent().set(&key, info);
        env.storage().persistent().extend_ttl(
            &key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
    }

    fn header(env: &Env, facility_id: u64, attester: &Address) -> AffiliationHeader {
        env.storage()
            .persistent()
            .get(&DataKey::AffiliationHeader(facility_id, attester.clone()))
            .unwrap_or(AffiliationHeader {
                total: 0,
                pages: 0,
                latest: AffiliationPeriod {
                    since: 0,
                    until: Some(0),
                },
            })
    }

    fn save_header(env: &Env, facility_id: u64, attester: &Address, header: &AffiliationHeader) {
        let key = DataKey::AffiliationHeader(facility_id, attester.clone());
        env.storage().persistent().set(&key, header);
        env.storage().persistent().extend_ttl(
            &key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
    }

    fn page(
        env: &Env,
        facility_id: u64,
        attester: &Address,
        page_no: u32,
    ) -> Vec<AffiliationPeriod> {
        env.storage()
            .persistent()
            .get(&DataKey::AffiliationPage(
                facility_id,
                attester.clone(),
                page_no,
            ))
            .unwrap_or_else(|| Vec::new(env))
    }

    fn save_page(
        env: &Env,
        facility_id: u64,
        attester: &Address,
        page_no: u32,
        page: &Vec<AffiliationPeriod>,
    ) {
        let key = DataKey::AffiliationPage(facility_id, attester.clone(), page_no);
        env.storage().persistent().set(&key, page);
        env.storage().persistent().extend_ttl(
            &key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
    }

    /// Append a period to the pair's pages, rolling over to a new page when
    /// the current one is full, and update the header.
    fn append_period(
        env: &Env,
        facility_id: u64,
        attester: &Address,
        header: &mut AffiliationHeader,
        period: AffiliationPeriod,
    ) {
        // Derived from `total` alone, so a page boundary is crossed exactly
        // when the previous page holds AFFILIATION_PAGE_SIZE periods.
        let page_no = header.total / AFFILIATION_PAGE_SIZE;
        let mut page = if header.total.is_multiple_of(AFFILIATION_PAGE_SIZE) {
            Vec::new(env)
        } else {
            Self::page(env, facility_id, attester, page_no)
        };
        page.push_back(period.clone());
        Self::save_page(env, facility_id, attester, page_no, &page);
        header.pages = page_no + 1;
        header.total += 1;
        header.latest = period;
    }

    /// Overwrite the most recently appended period (used by disaffiliate).
    fn overwrite_last_period(
        env: &Env,
        facility_id: u64,
        attester: &Address,
        header: &AffiliationHeader,
        period: AffiliationPeriod,
    ) {
        if header.total == 0 {
            return;
        }
        let idx = header.total - 1;
        let page_no = idx / AFFILIATION_PAGE_SIZE;
        let offset = idx % AFFILIATION_PAGE_SIZE;
        let mut page = Self::page(env, facility_id, attester, page_no);
        page.set(offset, period);
        Self::save_page(env, facility_id, attester, page_no, &page);
    }

    fn save_portable_index(env: &Env, portable: &FacilityId, local: u64) {
        let key = DataKey::PortableId(portable.clone());
        env.storage().persistent().set(&key, &local);
        env.storage().persistent().extend_ttl(
            &key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
    }

    fn save_external_index(env: &Env, external_hash: &BytesN<32>, local: u64) {
        let key = DataKey::ExternalCode(external_hash.clone());
        env.storage().persistent().set(&key, &local);
        env.storage().persistent().extend_ttl(
            &key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
    }

    /// `H(domain || 0 || jurisdiction || 0 || issuing_authority || 0 ||
    /// facility_code)`. Normalized inputs never contain a zero byte, so the
    /// encoding is unambiguous.
    fn derive_facility_id_inner(
        env: &Env,
        jurisdiction: &String,
        issuing_authority: &String,
        facility_code: &String,
    ) -> FacilityId {
        let mut buf = Vec::new(env);
        // loop-bound: FACILITY_ID_DOMAIN -- fixed compile-time prefix
        for byte in FACILITY_ID_DOMAIN {
            buf.push_back(*byte);
        }
        buf.push_back(0);
        buf.append(&jurisdiction.to_bytes());
        buf.push_back(0);
        buf.append(&issuing_authority.to_bytes());
        buf.push_back(0);
        buf.append(&facility_code.to_bytes());
        Ok(env.crypto().sha256(&buf).to_bytes())
    }

    /// `H(domain || 1 || country || 0 || facility_code)`.
    fn hash_external_code_inner(
        env: &Env,
        jurisdiction: &String,
        facility_code: &String,
    ) -> BytesN<32> {
        let mut buf = Vec::new(env);
        // loop-bound: FACILITY_ID_DOMAIN -- fixed compile-time prefix
        for byte in FACILITY_ID_DOMAIN {
            buf.push_back(*byte);
        }
        buf.push_back(1);
        buf.extend_from_slice(&country);
        buf.push_back(0);
        buf.append(&facility_code.to_bytes());
        Ok(env.crypto().sha256(&buf).to_bytes())
    }

    fn push_string(env: &Env, buf: &mut Vec<u8>, value: &String) {
        let bytes = value.to_bytes();
        let mut i = 0;
        // loop-bound: ACCEPTED(caller) -- caller-supplied string, in-memory copy paid for by the caller
        while i < bytes.len() {
            buf.push_back(bytes.get(i).unwrap_or(0));
            i += 1;
        }
        let mut buf = [0u8; MAX_JURISDICTION_LEN as usize];
        let bytes = &mut buf[..len as usize];
        value.copy_into_slice(bytes);
        match bytes {
            [a, b, rest @ ..] if a.is_ascii_uppercase() && b.is_ascii_uppercase() => match rest {
                [] => Ok([*a, *b]),
                [b'-', sub @ ..] if !sub.is_empty() && sub.iter().all(Self::is_code_char) => {
                    Ok([*a, *b])
                }
                _ => Err(Error::NotNormalized),
            },
            _ => Err(Error::NotNormalized),
        }
    }

    /// Require 1..=`MAX_CODE_LEN` characters matching
    /// `[A-Z0-9]+([-/][A-Z0-9]+)*`. With `country`, also reject a redundant
    /// `CC-` prefix, since the country is hashed separately.
    fn check_code(value: &String, country: Option<[u8; 2]>) -> Result<(), Error> {
        let len = value.len();
        if len > MAX_CODE_LEN {
            return Err(Error::InputTooLong);
        }
        let mut buf = [0u8; MAX_CODE_LEN as usize];
        let bytes = &mut buf[..len as usize];
        value.copy_into_slice(bytes);
        // loop-bound: MAX_CODE_LEN
        let well_formed = bytes
            .split(|b| matches!(b, b'-' | b'/'))
            .all(|part| !part.is_empty() && part.iter().all(Self::is_code_char));
        let prefixed = country.is_some_and(|[a, b]| bytes.starts_with(&[a, b, b'-']));
        if !well_formed || prefixed {
            return Err(Error::NotNormalized);
        }
        Ok(())
    }

    fn is_code_char(b: &u8) -> bool {
        b.is_ascii_uppercase() || b.is_ascii_digit()
    }

    fn affiliate_count(env: &Env, facility_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::AffiliateCount(facility_id))
            .unwrap_or(0)
    }

    fn save_count(env: &Env, facility_id: u64, count: u32) {
        let key = DataKey::AffiliateCount(facility_id);
        env.storage().persistent().set(&key, &count);
        env.storage().persistent().extend_ttl(
            &key,
            INSTANCE_LIFETIME_THRESHOLD,
            INSTANCE_BUMP_AMOUNT,
        );
    }

    /// Increment and return the mutation cursor, refreshing instance TTL.
    fn bump_seq(env: &Env) -> u64 {
        let next = Self::get_mutation_seq(env.clone()) + 1;
        env.storage().instance().set(&DataKey::MutationSeq, &next);
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        next
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod test;

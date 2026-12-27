//! Ownership, roles, wiring, pause and contract metadata.

use crate::{
    storage, AdminTransferCancelled, AdminTransferProposed, AdminTransferred,
    AttesterRegistryClient, AttesterRegistryRepointed, DataKey, Error, InterfaceInfo,
    InvariantReport, MaxAttestationAgeChanged, Paused, RateLimit, Role, Unpaused, Upgraded,
    ADMIN_PROPOSAL_TTL_SECONDS, CONTRACT_KIND, DEFAULT_MAX_ATTESTATION_AGE, DEPRECATED_READS,
    EVENT_SCHEMA_VERSION, EVENT_VERSION, FEATURES, INSTANCE_BUMP_AMOUNT,
    INSTANCE_LIFETIME_THRESHOLD, INTERFACE_VERSION, SCHEMA_VERSION,
};
use soroban_sdk::xdr::ScErrorType;
use soroban_sdk::{panic_with_error, Address, BytesN, Env, String, Symbol, Vec};

/// See [`crate::AttestationRegistry::__constructor`].
pub(crate) fn constructor(env: Env, admin: Address, attester_registry: Address) {
    admin.require_auth();

    if !registry_is_compatible(&env, &attester_registry) {
        panic_with_error!(&env, Error::InvalidRegistryWiring);
    }

    storage::set(&env, &DataKey::Admin, &admin);
    storage::set(&env, &DataKey::AttesterRegistry, &attester_registry);
    storage::set(&env, &DataKey::SchemaVersion, &SCHEMA_VERSION);
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
}

/// See [`crate::AttestationRegistry::cancel_admin_proposal`].
pub(crate) fn cancel_admin_proposal(env: Env) -> Result<(), Error> {
    let admin = admin(&env)?;
    admin.require_auth();
    let proposed_admin: Address =
        storage::get(&env, &DataKey::PendingAdmin).ok_or(Error::NoPendingTransfer)?;
    storage::remove(&env, &DataKey::PendingAdmin);
    storage::remove(&env, &DataKey::PendingAdminExpiresAt);
    AdminTransferCancelled {
        admin,
        proposed_admin,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::get_admin`].
pub(crate) fn get_admin(env: Env) -> Result<Address, Error> {
    admin(&env)
}

/// See [`crate::AttestationRegistry::grant_role`].
pub(crate) fn grant_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
    admin(&env)?.require_auth();
    storage::set(&env, &DataKey::Role(role, account), &true);
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(())
}

/// See [`crate::AttestationRegistry::revoke_role`].
pub(crate) fn revoke_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
    admin(&env)?.require_auth();
    storage::remove(&env, &DataKey::Role(role, account));
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(())
}

/// See [`crate::AttestationRegistry::has_role`].
pub(crate) fn has_role(env: Env, role: Role, account: Address) -> bool {
    storage::has(&env, &DataKey::Role(role, account))
}

/// See [`crate::AttestationRegistry::get_attester_registry`].
pub(crate) fn get_attester_registry(env: Env) -> Result<Address, Error> {
    attester_registry(&env)
}

/// See [`crate::AttestationRegistry::get_schema_version`].
pub(crate) fn get_schema_version(env: Env) -> u32 {
    storage::get(&env, &DataKey::SchemaVersion).unwrap_or(1)
}

/// See [`crate::AttestationRegistry::migrate`].
pub(crate) fn migrate(env: Env) -> Result<(), Error> {
    admin(&env)?.require_auth();

    if get_schema_version(env.clone()) >= SCHEMA_VERSION {
        return Err(Error::MigrationNotRequired);
    }

    storage::set(&env, &DataKey::SchemaVersion, &SCHEMA_VERSION);
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(())
}

/// See [`crate::AttestationRegistry::upgrade`].
pub(crate) fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), Error> {
    admin(&env)?.require_auth();
    #[allow(deprecated)]
    env.deployer()
        .update_current_contract_wasm(new_wasm_hash.clone());
    Upgraded {
        new_wasm_hash,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(())
}

/// See [`crate::AttestationRegistry::propose_admin`].
pub(crate) fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
    let current_admin = admin(&env)?;
    current_admin.require_auth();
    let current_registry = attester_registry(&env)?;
    if new_admin == current_admin
        || new_admin == env.current_contract_address()
        || new_admin == current_registry
    {
        return Err(Error::InvalidAdminProposal);
    }
    let expires_at = env
        .ledger()
        .timestamp()
        .saturating_add(ADMIN_PROPOSAL_TTL_SECONDS);
    storage::set(&env, &DataKey::PendingAdmin, &new_admin);
    storage::set(&env, &DataKey::PendingAdminExpiresAt, &expires_at);
    AdminTransferProposed {
        current_admin,
        proposed_admin: new_admin,
        expires_at,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::accept_admin`].
pub(crate) fn accept_admin(env: Env) -> Result<(), Error> {
    let previous_admin = admin(&env)?;
    let pending_admin: Address =
        storage::get(&env, &DataKey::PendingAdmin).ok_or(Error::NoPendingTransfer)?;
    let expires_at: u64 = storage::get(&env, &DataKey::PendingAdminExpiresAt).unwrap_or(0);
    if env.ledger().timestamp() > expires_at {
        storage::remove(&env, &DataKey::PendingAdmin);
        storage::remove(&env, &DataKey::PendingAdminExpiresAt);
        return Err(Error::ProposalExpired);
    }

    pending_admin.require_auth();

    storage::set(&env, &DataKey::Admin, &pending_admin);
    storage::remove(&env, &DataKey::PendingAdmin);
    storage::remove(&env, &DataKey::PendingAdminExpiresAt);

    AdminTransferred {
        previous_admin,
        new_admin: pending_admin,
        contract_kind: Symbol::new(&env, "attestation_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);

    Ok(())
}

/// See [`crate::AttestationRegistry::check_invariants`].
pub(crate) fn check_invariants(env: Env) -> InvariantReport {
    let mut violations = Vec::new(&env);
    let mut check = |ok: bool, name: &str| {
        if !ok {
            violations.push_back(Symbol::new(&env, name));
        }
    };
    check(storage::has(&env, &DataKey::Admin), "admin_missing");
    let registry: Option<Address> = storage::get(&env, &DataKey::AttesterRegistry);
    check(
        registry
            .map(|r| registry_is_compatible(&env, &r))
            .unwrap_or(false),
        "registry_wiring_invalid",
    );
    check(
        get_schema_version(env.clone()) == SCHEMA_VERSION,
        "schema_version_stale",
    );
    check(
        storage::has(&env, &DataKey::PendingAdmin)
            == storage::has(&env, &DataKey::PendingAdminExpiresAt),
        "pending_admin_inconsistent",
    );
    let limit: Option<RateLimit> = storage::get(&env, &DataKey::RateLimit);
    check(
        limit
            .map(|l| l.max_per_window == 0 || l.window_ledgers > 0)
            .unwrap_or(true),
        "rate_limit_window_zero",
    );
    InvariantReport {
        ok: violations.is_empty(),
        checked: 5,
        violations,
    }
}

/// See [`crate::AttestationRegistry::set_attester_registry`].
pub(crate) fn set_attester_registry(env: Env, new_registry: Address) -> Result<(), Error> {
    let admin = admin(&env)?;
    admin.require_auth();

    if !registry_is_compatible(&env, &new_registry) {
        return Err(Error::InvalidRegistryWiring);
    }

    let previous = attester_registry(&env)?;

    storage::set(&env, &DataKey::AttesterRegistry, &new_registry);

    AttesterRegistryRepointed {
        previous,
        new: new_registry,
        contract_kind: Symbol::new(&env, "attestation_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);

    Ok(())
}

/// See [`crate::AttestationRegistry::pause`].
pub(crate) fn pause(env: Env, guardian: Address) -> Result<(), Error> {
    require_role(&env, Role::Guardian, &guardian)?;
    storage::set(&env, &DataKey::Paused, &true);
    Paused {
        by: guardian,
        contract_kind: Symbol::new(&env, "attestation_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::unpause`].
pub(crate) fn unpause(env: Env) -> Result<(), Error> {
    let admin = admin(&env)?;
    admin.require_auth();
    storage::set(&env, &DataKey::Paused, &false);
    Unpaused {
        by: admin,
        contract_kind: Symbol::new(&env, "attestation_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::is_paused`].
pub(crate) fn is_paused(env: Env) -> bool {
    storage::get(&env, &DataKey::Paused).unwrap_or(false)
}

/// See [`crate::AttestationRegistry::touch`].
pub(crate) fn touch(env: Env) -> u32 {
    let threshold = INSTANCE_LIFETIME_THRESHOLD;
    let bump = INSTANCE_BUMP_AMOUNT;
    env.deployer()
        .extend_ttl(env.current_contract_address(), threshold, bump);
    bump
}

/// See [`crate::AttestationRegistry::set_max_attestation_age`].
pub(crate) fn set_max_attestation_age(env: Env, max_age: u64) -> Result<(), Error> {
    let admin = admin(&env)?;
    admin.require_auth();
    let old = max_attestation_age(&env);
    storage::set(&env, &DataKey::MaxAttestationAge, &max_age);
    MaxAttestationAgeChanged {
        old,
        new: max_age,
        seq: storage::next_event_seq(&env),
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::get_max_attestation_age`].
pub(crate) fn get_max_attestation_age(env: Env) -> u64 {
    max_attestation_age(&env)
}

/// See [`crate::AttestationRegistry::set_facility_registry`].
pub(crate) fn set_facility_registry(env: Env, facility_registry: Address) -> Result<(), Error> {
    admin(&env)?.require_auth();
    env.storage()
        .instance()
        .set(&DataKey::FacilityRegistry, &facility_registry);
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    Ok(())
}

/// See [`crate::AttestationRegistry::get_facility_registry`].
pub(crate) fn get_facility_registry(env: Env) -> Option<Address> {
    env.storage().instance().get(&DataKey::FacilityRegistry)
}

/// See [`crate::AttestationRegistry::get_interface`].
pub(crate) fn get_interface(env: Env) -> InterfaceInfo {
    let mut features = Vec::new(&env);
    // loop-bound: FEATURES -- fixed compile-time array
    for feature in FEATURES {
        features.push_back(Symbol::new(&env, feature));
    }
    InterfaceInfo {
        contract_kind: Symbol::new(&env, CONTRACT_KIND),
        interface_version: INTERFACE_VERSION,
        features,
        schema_version: get_schema_version(env.clone()),
        event_version: EVENT_VERSION,
        deprecated: deprecated_reads(&env),
    }
}

pub(crate) fn admin(env: &Env) -> Result<Address, Error> {
    storage::get(env, &DataKey::Admin).ok_or(Error::NotInitialized)
}

pub(crate) fn require_role(env: &Env, role: Role, account: &Address) -> Result<(), Error> {
    admin(env)?;
    if !storage::has(env, &DataKey::Role(role, account.clone())) {
        return Err(Error::RoleNotGranted);
    }
    account.require_auth();
    Ok(())
}

pub(crate) fn attester_registry(env: &Env) -> Result<Address, Error> {
    storage::get(env, &DataKey::AttesterRegistry).ok_or(Error::NotInitialized)
}

/// Best-effort interface check: the candidate registry must answer the
/// regional allowlist query for a throwaway address without trapping.
pub(crate) fn registry_is_compatible(env: &Env, registry_id: &Address) -> bool {
    let registry = AttesterRegistryClient::new(env, registry_id);
    let throwaway = env.current_contract_address();
    let region = String::from_str(env, "NG-LA");
    registry
        .try_is_attester_for_region(&throwaway, &region)
        .is_ok()
}

pub(crate) fn deprecated_reads(env: &Env) -> Vec<Symbol> {
    let mut deprecated = Vec::new(env);
    // loop-bound: DEPRECATED_READS -- fixed compile-time array
    for name in DEPRECATED_READS {
        deprecated.push_back(Symbol::new(env, name));
    }
    deprecated
}

pub(crate) fn max_attestation_age(env: &Env) -> u64 {
    storage::get(env, &DataKey::MaxAttestationAge).unwrap_or(DEFAULT_MAX_ATTESTATION_AGE)
}

pub(crate) fn require_not_paused(env: &Env) -> Result<(), Error> {
    let paused: bool = storage::get(env, &DataKey::Paused).unwrap_or(false);
    if paused {
        return Err(Error::ContractPaused);
    }
    Ok(())
}

pub(crate) fn require_allowlisted_attester(env: &Env, attester: &Address) -> Result<(), Error> {
    let registry_id = attester_registry(env)?;
    let registry = AttesterRegistryClient::new(env, &registry_id);
    match registry.try_is_attester(attester) {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(Error::AttesterNotAllowlisted),
        _ => Err(Error::AttesterRegistryUnavailable),
    }
}

/// Resolve a delegated session key to its owning attester, mapping the
/// registry's session errors to distinct contract errors.
pub(crate) fn resolve_session(env: &Env, session_pk: &Address) -> Result<Address, Error> {
    let registry_id = attester_registry(env)?;
    let registry = AttesterRegistryClient::new(env, &registry_id);
    let scope = Symbol::new(env, "attest");
    match registry.try_is_session_valid(session_pk, &scope) {
        Ok(Ok(attester)) => Ok(attester),
        Err(Ok(err)) if err.is_type(ScErrorType::Contract) => {
            Err(map_session_error(err.get_code()))
        }
        _ => Err(Error::AttesterRegistryUnavailable),
    }
}

/// Map a registry session error code to a distinct contract error.
///
/// Codes mirror the `attester-registry` `Error` discriminants:
/// `SessionNotFound = 25`, `SessionExpired = 26`,
/// `SessionScopeMismatch = 27`. Unknown codes are treated as
/// `SessionNotFound`.
pub(crate) fn map_session_error(code: u32) -> Error {
    match code {
        26 => Error::SessionExpired,
        27 => Error::SessionScopeMismatch,
        _ => Error::SessionNotFound,
    }
}

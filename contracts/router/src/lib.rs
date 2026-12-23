#![no_std]
//! Stable-address registry router (ADR 0018).
//!
//! Maps logical contract names (e.g. `attestation_registry`, `attester_registry`)
//! to their current `(Address, interface_version)` so integrators never have to
//! hard-code contract IDs across re-genesis or redeploys.

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, Address, Env, Map, Symbol,
};

/// Mandatory delay (in ledgers) for timelocked route updates (~1 day at 5s/ledger).
pub const DEFAULT_TIMELOCK_LEDGERS: u32 = 17_280;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouterEntry {
    pub contract_id: Address,
    pub interface_version: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouterState {
    pub seq: u64,
    pub entries: Map<Symbol, RouterEntry>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingRoute {
    pub name: Symbol,
    pub contract_id: Address,
    pub interface_version: u32,
    pub execute_after: u32,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RouterError {
    NotFound = 1,
    Renounced = 2,
    NoPendingAdmin = 3,
    NoPendingRoute = 4,
    TimelockNotElapsed = 5,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct RouterSet {
    #[topic]
    pub name: Symbol,
    pub contract_id: Address,
    pub interface_version: u32,
    pub seq: u64,
}

#[contractevent]
#[derive(Clone, Debug)]
pub struct RouterRemoved {
    #[topic]
    pub name: Symbol,
    pub seq: u64,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
    PendingAdmin,
    Renounced,
    Seq,
    Entries,
    PendingRoute(Symbol),
}

#[contract]
pub struct RouterContract;

#[contractimpl]
impl RouterContract {
    pub fn __constructor(env: Env, admin: Address) {
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Seq, &0_u64);
        let entries: Map<Symbol, RouterEntry> = Map::new(&env);
        env.storage().instance().set(&DataKey::Entries, &entries);
    }

    pub fn get_state(env: Env) -> RouterState {
        let seq: u64 = env.storage().instance().get(&DataKey::Seq).unwrap_or(0);
        let entries: Map<Symbol, RouterEntry> = env
            .storage()
            .instance()
            .get(&DataKey::Entries)
            .unwrap_or_else(|| Map::new(&env));
        RouterState { seq, entries }
    }

    pub fn get(env: Env, name: Symbol) -> Option<RouterEntry> {
        let entries: Map<Symbol, RouterEntry> = env
            .storage()
            .instance()
            .get(&DataKey::Entries)
            .unwrap_or_else(|| Map::new(&env));
        entries.get(name)
    }

    /// Resolve a logical contract name to `(Address, interface_version)`.
    pub fn resolve(env: Env, name: Symbol) -> Result<(Address, u32), RouterError> {
        let entry = Self::get(env, name).ok_or(RouterError::NotFound)?;
        Ok((entry.contract_id, entry.interface_version))
    }

    /// Upsert a route entry immediately (admin-only).
    pub fn set(
        env: Env,
        name: Symbol,
        contract_id: Address,
        interface_version: u32,
    ) -> Result<u64, RouterError> {
        Self::require_mutable_admin(&env)?;
        let mut entries: Map<Symbol, RouterEntry> = env
            .storage()
            .instance()
            .get(&DataKey::Entries)
            .unwrap_or_else(|| Map::new(&env));
        entries.set(
            name.clone(),
            RouterEntry {
                contract_id: contract_id.clone(),
                interface_version,
            },
        );
        let seq = Self::bump_seq(&env);
        env.storage().instance().set(&DataKey::Entries, &entries);
        RouterSet {
            name,
            contract_id,
            interface_version,
            seq,
        }
        .publish(&env);
        Ok(seq)
    }

    /// Schedule a timelocked route update (admin-only).
    pub fn propose_set(
        env: Env,
        name: Symbol,
        contract_id: Address,
        interface_version: u32,
        delay_ledgers: u32,
    ) -> Result<u32, RouterError> {
        Self::require_mutable_admin(&env)?;
        let execute_after = env.ledger().sequence() + delay_ledgers;
        let pending = PendingRoute {
            name: name.clone(),
            contract_id,
            interface_version,
            execute_after,
        };
        env.storage()
            .instance()
            .set(&DataKey::PendingRoute(name), &pending);
        Ok(execute_after)
    }

    /// Execute a previously scheduled timelocked route update once the delay has elapsed.
    pub fn execute_set(env: Env, name: Symbol) -> Result<u64, RouterError> {
        Self::require_mutable_admin(&env)?;
        let pending: PendingRoute = env
            .storage()
            .instance()
            .get(&DataKey::PendingRoute(name.clone()))
            .ok_or(RouterError::NoPendingRoute)?;
        if env.ledger().sequence() < pending.execute_after {
            return Err(RouterError::TimelockNotElapsed);
        }
        env.storage()
            .instance()
            .remove(&DataKey::PendingRoute(name.clone()));
        Self::set(env, name, pending.contract_id, pending.interface_version)
    }

    /// Remove an entry (admin-only).
    pub fn remove(env: Env, name: Symbol) -> Result<u64, RouterError> {
        Self::require_mutable_admin(&env)?;
        let mut entries: Map<Symbol, RouterEntry> = env
            .storage()
            .instance()
            .get(&DataKey::Entries)
            .unwrap_or_else(|| Map::new(&env));
        if !entries.contains_key(name.clone()) {
            return Err(RouterError::NotFound);
        }
        entries.remove(name.clone());
        let seq = Self::bump_seq(&env);
        env.storage().instance().set(&DataKey::Entries, &entries);
        RouterRemoved { name, seq }.publish(&env);
        Ok(seq)
    }

    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), RouterError> {
        Self::require_mutable_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::PendingAdmin, &new_admin);
        Ok(())
    }

    pub fn accept_admin(env: Env) -> Result<(), RouterError> {
        if env.storage().instance().has(&DataKey::Renounced) {
            return Err(RouterError::Renounced);
        }
        let pending: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingAdmin)
            .ok_or(RouterError::NoPendingAdmin)?;
        pending.require_auth();
        env.storage().instance().set(&DataKey::Admin, &pending);
        env.storage().instance().remove(&DataKey::PendingAdmin);
        Ok(())
    }

    /// Permanently freeze the router so no entries can ever be modified again.
    pub fn renounce(env: Env) -> Result<(), RouterError> {
        Self::require_mutable_admin(&env)?;
        env.storage().instance().set(&DataKey::Renounced, &());
        env.storage().instance().remove(&DataKey::PendingAdmin);
        Ok(())
    }

    fn require_mutable_admin(env: &Env) -> Result<(), RouterError> {
        if env.storage().instance().has(&DataKey::Renounced) {
            return Err(RouterError::Renounced);
        }
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("router initialized");
        admin.require_auth();
        Ok(())
    }

    fn bump_seq(env: &Env) -> u64 {
        let next = env
            .storage()
            .instance()
            .get::<_, u64>(&DataKey::Seq)
            .unwrap_or(0)
            + 1;
        env.storage().instance().set(&DataKey::Seq, &next);
        next
    }
}

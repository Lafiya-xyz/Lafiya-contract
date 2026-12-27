//! Admin-managed role grants, stored as presence flags.

use soroban_sdk::{Address, Env};

use crate::admin::{Admin, AdminError, AdminKeys};
use crate::storage;

/// Maps a contract's role enum onto its own storage keys.
pub trait RoleKeys: AdminKeys {
    type Role;

    fn role_key(role: Self::Role, account: Address) -> Self::Key;
}

pub struct Roles;

impl Roles {
    /// Grant `role` to `account`. Requires the admin.
    pub fn grant<K: RoleKeys>(
        env: &Env,
        role: K::Role,
        account: Address,
    ) -> Result<(), AdminError> {
        Admin::require_auth::<K>(env)?;
        storage::set(env, &K::role_key(role, account), &true);
        Ok(())
    }

    /// Revoke `role` from `account`. Requires the admin.
    pub fn revoke<K: RoleKeys>(
        env: &Env,
        role: K::Role,
        account: Address,
    ) -> Result<(), AdminError> {
        Admin::require_auth::<K>(env)?;
        storage::remove(env, &K::role_key(role, account));
        Ok(())
    }

    /// Whether `account` holds `role`.
    pub fn has<K: RoleKeys>(env: &Env, role: K::Role, account: Address) -> bool {
        storage::has(env, &K::role_key(role, account))
    }

    /// Require that `account` holds `role` and authorized this call.
    pub fn require<K: RoleKeys>(
        env: &Env,
        role: K::Role,
        account: &Address,
    ) -> Result<(), AdminError> {
        Admin::get::<K>(env)?;
        if !Self::has::<K>(env, role, account.clone()) {
            return Err(AdminError::RoleNotGranted);
        }
        account.require_auth();
        Ok(())
    }
}

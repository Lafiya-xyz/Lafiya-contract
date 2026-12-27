//! Two-step admin transfer with proposal expiry.
//!
//! Contracts keep their own `DataKey` enum and error/event types. They map
//! their keys through [`AdminKeys`], so adopting this module does not change a
//! single stored byte, and convert [`AdminError`] into their own error enum.

use soroban_sdk::{Address, Env, IntoVal, Val};

use crate::storage::{self, StorageKey};

/// Failures of the admin and role modules.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AdminError {
    NotInitialized,
    NoPendingTransfer,
    /// The proposed admin is the current admin or the contract itself.
    InvalidProposal,
    ProposalExpired,
    RoleNotGranted,
}

/// Maps the admin slots onto a contract's own storage keys.
pub trait AdminKeys {
    type Key: StorageKey + IntoVal<Env, Val>;

    fn admin_key() -> Self::Key;
    fn pending_admin_key() -> Self::Key;
    fn pending_admin_expires_at_key() -> Self::Key;
}

/// A recorded proposal, for the caller's event.
pub struct Proposal {
    pub current_admin: Address,
    pub proposed_admin: Address,
    pub expires_at: u64,
}

/// A completed transfer, for the caller's event.
pub struct Transfer {
    pub previous_admin: Address,
    pub new_admin: Address,
}

pub struct Admin;

impl Admin {
    /// The current admin.
    pub fn get<K: AdminKeys>(env: &Env) -> Result<Address, AdminError> {
        storage::get(env, &K::admin_key()).ok_or(AdminError::NotInitialized)
    }

    /// Require the current admin's authorization and return its address.
    pub fn require_auth<K: AdminKeys>(env: &Env) -> Result<Address, AdminError> {
        let admin = Self::get::<K>(env)?;
        admin.require_auth();
        Ok(admin)
    }

    /// Propose a new admin, valid for `ttl_seconds`. Requires the current
    /// admin; replaces any earlier pending proposal.
    pub fn propose<K: AdminKeys>(
        env: &Env,
        new_admin: Address,
        ttl_seconds: u64,
    ) -> Result<Proposal, AdminError> {
        let current_admin = Self::require_auth::<K>(env)?;
        if new_admin == current_admin || new_admin == env.current_contract_address() {
            return Err(AdminError::InvalidProposal);
        }
        let expires_at = env.ledger().timestamp().saturating_add(ttl_seconds);
        storage::set(env, &K::pending_admin_key(), &new_admin);
        storage::set(env, &K::pending_admin_expires_at_key(), &expires_at);
        Ok(Proposal {
            current_admin,
            proposed_admin: new_admin,
            expires_at,
        })
    }

    /// Complete the pending transfer. Requires the pending admin. A proposal
    /// without a stored expiry counts as expired.
    pub fn accept<K: AdminKeys>(env: &Env) -> Result<Transfer, AdminError> {
        let previous_admin = Self::get::<K>(env)?;
        let new_admin = Self::pending::<K>(env)?;
        let expires_at: u64 = storage::get(env, &K::pending_admin_expires_at_key()).unwrap_or(0);
        if env.ledger().timestamp() > expires_at {
            // The error reverts the invocation, so there is no point clearing
            // the stale proposal here; `cancel` or a new `propose` does that.
            return Err(AdminError::ProposalExpired);
        }
        new_admin.require_auth();
        storage::set(env, &K::admin_key(), &new_admin);
        Self::clear_pending::<K>(env);
        Ok(Transfer {
            previous_admin,
            new_admin,
        })
    }

    /// Discard the pending proposal. Requires the current admin. Returns
    /// `(admin, proposed_admin)`.
    pub fn cancel<K: AdminKeys>(env: &Env) -> Result<(Address, Address), AdminError> {
        let admin = Self::require_auth::<K>(env)?;
        let proposed_admin = Self::pending::<K>(env)?;
        Self::clear_pending::<K>(env);
        Ok((admin, proposed_admin))
    }

    fn pending<K: AdminKeys>(env: &Env) -> Result<Address, AdminError> {
        storage::get(env, &K::pending_admin_key()).ok_or(AdminError::NoPendingTransfer)
    }

    fn clear_pending<K: AdminKeys>(env: &Env) {
        storage::remove(env, &K::pending_admin_key());
        storage::remove(env, &K::pending_admin_expires_at_key());
    }
}

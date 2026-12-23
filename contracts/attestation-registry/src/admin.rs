//! Admin transfer and role entry points, backed by
//! `lafiya_contract_common::{admin, roles}` (issue #834).

use lafiya_contract_common::admin::{Admin, AdminError, AdminKeys};
use lafiya_contract_common::roles::{RoleKeys, Roles};
use soroban_sdk::{contractimpl, Address, Env, Symbol};

use crate::{
    storage, AdminTransferCancelled, AdminTransferProposed, AdminTransferred, AttestationRegistry,
    AttestationRegistryArgs, AttestationRegistryClient, DataKey, Error, Role,
    ADMIN_PROPOSAL_TTL_SECONDS, EVENT_SCHEMA_VERSION, INSTANCE_BUMP_AMOUNT,
    INSTANCE_LIFETIME_THRESHOLD,
};

/// Maps the shared admin and role slots onto this contract's `DataKey`, so
/// the stored keys are the ones earlier versions wrote.
struct Keys;

impl AdminKeys for Keys {
    type Key = DataKey;

    fn admin_key() -> DataKey {
        DataKey::Admin
    }
    fn pending_admin_key() -> DataKey {
        DataKey::PendingAdmin
    }
    fn pending_admin_expires_at_key() -> DataKey {
        DataKey::PendingAdminExpiresAt
    }
}

impl RoleKeys for Keys {
    type Role = Role;

    fn role_key(role: Role, account: Address) -> DataKey {
        DataKey::Role(role, account)
    }
}

impl From<AdminError> for Error {
    fn from(error: AdminError) -> Self {
        match error {
            AdminError::NotInitialized => Error::NotInitialized,
            AdminError::NoPendingTransfer => Error::NoPendingTransfer,
            AdminError::InvalidProposal => Error::InvalidAdminProposal,
            AdminError::ProposalExpired => Error::ProposalExpired,
            AdminError::RoleNotGranted => Error::RoleNotGranted,
        }
    }
}

impl AttestationRegistry {
    pub(crate) fn admin(env: &Env) -> Result<Address, Error> {
        Ok(Admin::get::<Keys>(env)?)
    }

    pub(crate) fn require_role(env: &Env, role: Role, account: &Address) -> Result<(), Error> {
        Ok(Roles::require::<Keys>(env, role, account)?)
    }
}

#[contractimpl]
impl AttestationRegistry {
    /// Return the current admin address.
    pub fn get_admin(env: Env) -> Result<Address, Error> {
        Self::admin(&env)
    }

    /// Grant a guardian or revoker capability. Only the owner may change roles.
    pub fn grant_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
        Roles::grant::<Keys>(&env, role, account)?;
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Revoke a guardian or revoker capability. Only the owner may change roles.
    pub fn revoke_role(env: Env, role: Role, account: Address) -> Result<(), Error> {
        Roles::revoke::<Keys>(&env, role, account)?;
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Return whether `account` holds `role`.
    pub fn has_role(env: Env, role: Role, account: Address) -> bool {
        Roles::has::<Keys>(&env, role, account)
    }

    /// Propose a new admin address. The caller must authorize as the current admin.
    /// Calling this a second time before `accept_admin` overwrites any pending proposal — the most recent call wins.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        if new_admin == Self::attester_registry(&env)? {
            return Err(Error::InvalidAdminProposal);
        }
        let proposal = Admin::propose::<Keys>(&env, new_admin, ADMIN_PROPOSAL_TTL_SECONDS)?;
        AdminTransferProposed {
            current_admin: proposal.current_admin,
            proposed_admin: proposal.proposed_admin,
            expires_at: proposal.expires_at,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Accept the proposed admin transfer. The caller must authorize as the pending admin.
    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let transfer = Admin::accept::<Keys>(&env)?;
        AdminTransferred {
            previous_admin: transfer.previous_admin,
            new_admin: transfer.new_admin,
            contract_kind: Symbol::new(&env, "attestation_registry"),
            schema_version: EVENT_SCHEMA_VERSION,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        storage::extend_instance_ttl(&env, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
        Ok(())
    }

    /// Cancel the pending admin transfer. Requires the current admin's authorization.
    pub fn cancel_admin_proposal(env: Env) -> Result<(), Error> {
        let (admin, proposed_admin) = Admin::cancel::<Keys>(&env)?;
        AdminTransferCancelled {
            admin,
            proposed_admin,
            seq: storage::next_event_seq(&env),
        }
        .publish(&env);
        Ok(())
    }
}

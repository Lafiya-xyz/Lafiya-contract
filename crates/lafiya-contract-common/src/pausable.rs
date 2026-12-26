//! Pause control: pause/unpause/is_paused operations and the shared guardian role.

use soroban_sdk::{Address, Env, IntoVal, Val};

use crate::migration::MigrationState;

/// Error types for pause operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PauseError {
    ContractPaused,
    NotGuardian,
}

/// Trait for providing contract-specific guardian storage key.
///
/// Implementations must use a key that is distinct from the pause key and
/// append-only with respect to the existing storage layout so that adding a
/// guardian does not invalidate previously persisted state.
pub trait Guardian {
    type GuardianKey: IntoVal<Env, Val>;
    fn guardian_key() -> Self::GuardianKey;
}

/// Guardian role helpers: a single emergency-stop authority recognized by
/// every contract, used to coordinate a cross-contract pause.
pub struct GuardianRole;

impl GuardianRole {
    /// Configure the guardian address for the contract.
    ///
    /// Caller authorization (admin) is the responsibility of the contract.
    pub fn set_guardian<K: Guardian>(env: &Env, guardian: &Address) {
        env.storage().instance().set(&K::guardian_key(), guardian);
    }

    /// Return the configured guardian, if any.
    pub fn get_guardian<K: Guardian>(env: &Env) -> Option<Address> {
        env.storage().instance().get::<K::GuardianKey, Address>(&K::guardian_key())
    }

    /// Authorize `caller` as the guardian.
    ///
    /// When a guardian is configured, `caller` must equal it and must have
    /// authorized the invocation. When no guardian is configured, the check
    /// falls back to the contract admin, which is supplied by the caller via
    /// `admin` so that contracts keep their existing admin storage layout.
    pub fn require_guardian<K: Guardian>(
        env: &Env,
        caller: &Address,
        admin: &Address,
    ) -> Result<(), PauseError> {
        match Self::get_guardian::<K>(env) {
            Some(guardian) => {
                if caller != &guardian {
                    return Err(PauseError::NotGuardian);
                }
                caller.require_auth();
                Ok(())
            }
            None => {
                if caller != admin {
                    return Err(PauseError::NotGuardian);
                }
                caller.require_auth();
                Ok(())
            }
        }
    }

    /// Pause the contract after authorizing `caller` via the guardian role.
    pub fn pause_as_guardian<K: Guardian + PausableKeys>(
        env: &Env,
        caller: &Address,
        admin: &Address,
    ) -> Result<(), PauseError> {
        Self::require_guardian::<K>(env, caller, admin)?;
        Pausable::pause::<K>(env)
    }
}

/// Trait for providing contract-specific pause storage key.
pub trait PausableKeys {
    type PauseKey: IntoVal<Env, Val>;
    fn pause_key() -> Self::PauseKey;
}

/// Pausable module: provides pause/unpause/is_paused operations.
pub struct Pausable;

impl Pausable {
    /// Check if the contract is currently paused.
    pub fn is_paused<K: PausableKeys>(env: &Env) -> bool {
        env.storage()
            .instance()
            .get::<K::PauseKey, bool>(&K::pause_key())
            .unwrap_or(false)
    }

    /// Pause the contract. Requires admin authorization (caller's responsibility).
    pub fn pause<K: PausableKeys>(env: &Env) -> Result<(), PauseError> {
        env.storage().instance().set(&K::pause_key(), &true);
        Ok(())
    }

    /// Unpause the contract. Requires admin authorization (caller's responsibility).
    pub fn unpause<K: PausableKeys>(env: &Env) -> Result<(), PauseError> {
        env.storage().instance().set(&K::pause_key(), &false);
        Ok(())
    }

    /// Require that the contract is not paused. Returns `PauseError::ContractPaused` if paused.
    pub fn require_not_paused<K: PausableKeys>(env: &Env) -> Result<(), PauseError> {
        if Self::is_paused::<K>(env) {
            return Err(PauseError::ContractPaused);
        }
        Ok(())
    }

    /// Pause the contract on behalf of the guardian role.
    ///
    /// Authorizes `caller` as the configured guardian (falling back to `admin`
    /// when no guardian is set) before setting the pause flag.
    pub fn pause_as_guardian<K: Guardian + PausableKeys>(
        env: &Env,
        caller: &Address,
        admin: &Address,
    ) -> Result<(), PauseError> {
        GuardianRole::pause_as_guardian::<K>(env, caller, admin)
    }
}

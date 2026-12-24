//! Pause control: pause/unpause/is_paused operations.

use soroban_sdk::{Env, IntoVal, Val};

use crate::migration::MigrationState;

/// Error types for pause operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PauseError {
    ContractPaused,
    MigrationInProgress,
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

    /// Check whether a storage migration is currently in progress.
    ///
    /// A migration is considered in progress when a `MigrationState` is stored in
    /// instance storage and has not yet been marked `done`.
    pub fn is_migration_in_progress(env: &Env) -> bool {
        match env.storage().instance().get::<_, MigrationState>(&MigrationState::storage_key()) {
            Some(state) => !state.done,
            None => false,
        }
    }

    /// Require that no storage migration is in progress.
    ///
    /// Returns `PauseError::MigrationInProgress` while a migration is unfinished.
    pub fn require_not_migrating(env: &Env) -> Result<(), PauseError> {
        if Self::is_migration_in_progress(env) {
            return Err(PauseError::MigrationInProgress);
        }
        Ok(())
    }

    /// Guard for state-changing entrypoints: blocks both when the contract is
    /// paused and while a storage migration is in progress.
    ///
    /// Read-only entrypoints should not call this guard so that reads remain
    /// available mid-migration.
    pub fn require_not_paused_or_migrating<K: PausableKeys>(env: &Env) -> Result<(), PauseError> {
        Self::require_not_paused::<K>(env)?;
        Self::require_not_migrating(env)
    }
}

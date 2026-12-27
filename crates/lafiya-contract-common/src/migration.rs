//! Chunked, resumable in-place data migration (cursor + state machine).
//!
//! A migration walks `total` items in index order, `step` at a time. The
//! cursor is the only migration state, so any call can be the last one and
//! the next caller resumes where it stopped. See
//! `docs/runbooks/contract-upgrade.md` ("Chunked migration").
//!
//! Read/write routing during `Running` (dual-read): item `i` lives in the
//! *new* layout iff `i < cursor`, otherwise in the *old* layout. Because the
//! cursor only advances inside `step`, routing is deterministic for any
//! interleaving of writes and steps, so no item is lost or migrated twice.
//!
//! ## Instance-to-persistent relocation
//!
//! Issue #712 moves cold keys (roles, pending proposals, per-class policies)
//! out of instance storage into persistent storage. That relocation is a
//! *copy* migration: the source entry stays readable until the whole walk
//! completes, so dual-read routing is not needed and readers keep working
//! throughout. `Relocation` drives it with the same cursor/state machine as
//! `Migration`, and `SCHEMA_VERSION` is bumped so the upgrade harness can
//! assert the layout change.

/// Hard cap on items migrated per `step`; keeps each call inside the
/// per-transaction footprint limit regardless of what the caller passes.
pub const MAX_STEP_ITEMS: u32 = 25;

/// Storage key under which the generic migration state is persisted in
/// instance storage. Contracts that adopt the generic framework write
/// [`MigrationState`] here so a half-done migration can always be resumed.
pub const MIGRATION_STATE_KEY: &str = "MigrationState";

/// Storage schema version. Bumped whenever a stored `#[contracttype]` layout
/// or a key's durability class changes. Issue #712 relocates cold keys from
/// instance to persistent storage, so the version moves from 1 to 2.
pub const SCHEMA_VERSION: u32 = 2;

/// Version written by contracts before the instance-to-persistent relocation.
pub const PREVIOUS_SCHEMA_VERSION: u32 = 1;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Phase {
    Idle,
    Running,
    Complete,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MigrationError {
    /// `begin` called while a migration is already running.
    AlreadyRunning,
    /// `step` called while no migration is running.
    NotRunning,
}

/// Which layout holds an item right now.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Layout {
    Old,
    New,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Migration {
    phase: Phase,
    cursor: u32,
    total: u32,
}

impl Migration {
    pub const fn idle() -> Self {
        Self {
            phase: Phase::Idle,
            cursor: 0,
            total: 0,
        }
    }

    /// Start migrating `total` items (admin-gated by the caller).
    pub fn begin(&mut self, total: u32) -> Result<(), MigrationError> {
        if self.phase == Phase::Running {
            return Err(MigrationError::AlreadyRunning);
        }
        *self = Self {
            phase: if total == 0 {
                Phase::Complete
            } else {
                Phase::Running
            },
            cursor: 0,
            total,
        };
        Ok(())
    }

    /// Migrate up to `max_items` (clamped to `MAX_STEP_ITEMS`) items, calling
    /// `apply(index)` for each. Permissionless: no state beyond the cursor.
    /// Returns the number of items migrated.
    pub fn step<F: FnMut(u32)>(
        &mut self,
        max_items: u32,
        mut apply: F,
    ) -> Result<u32, MigrationError> {
        if self.phase != Phase::Running {
            return Err(MigrationError::NotRunning);
        }
        let end = self
            .cursor
            .saturating_add(max_items.min(MAX_STEP_ITEMS))
            .min(self.total);
        let done = end - self.cursor;
        for index in self.cursor..end {
            apply(index);
        }
        self.cursor = end;
        if end == self.total {
            self.phase = Phase::Complete;
        }
        Ok(done)
    }

    /// Layout holding `index` (used by both reads and writes while running).
    pub fn layout(&self, index: u32) -> Layout {
        match self.phase {
            Phase::Complete => Layout::New,
            Phase::Idle => Layout::Old,
            Phase::Running if index < self.cursor => Layout::New,
            Phase::Running => Layout::Old,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn cursor(&self) -> u32 {
        self.cursor
    }

    /// Contracts reject non-migration state changes while this is true.
    pub fn is_paused_for_writes(&self) -> bool {
        self.phase == Phase::Running
    }
}

/// Persisted state of a generic, versioned storage migration.
///
/// `from`/`to` record the schema versions being migrated between, `cursor`
/// is the index of the next entry to rewrite, and `done` flips once the
/// cursor reaches the entry count. The struct is `#[contracttype]` so it can
/// be stored directly in instance storage under [`MIGRATION_STATE_KEY`].
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MigrationState {
    pub from: u32,
    pub to: u32,
    pub cursor: u32,
    pub done: bool,
}

impl MigrationState {
    /// Fresh, not-yet-started state for a `from -> to` migration.
    pub const fn new(from: u32, to: u32) -> Self {
        Self {
            from,
            to,
            cursor: 0,
            done: false,
        }
    }

    /// True while the migration has started and not yet finished.
    pub fn in_progress(&self) -> bool {
        !self.done
    }

    /// Advance the cursor by up to `limit` entries (clamped to
    /// [`MAX_STEP_ITEMS`]) out of `total`, marking the migration done once
    /// every entry has been visited. Returns the number of entries advanced.
    pub fn advance(&mut self, limit: u32, total: u32) -> u32 {
        if self.done {
            return 0;
        }
        let end = self
            .cursor
            .saturating_add(limit.min(MAX_STEP_ITEMS))
            .min(total);
        let moved = end.saturating_sub(self.cursor);
        self.cursor = end;
        if self.cursor >= total {
            self.done = true;
        }
        moved
    }
}

/// Read-only preview of a migration, used by `dry_run` entrypoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DryRun {
    /// Number of persistent entries the migration will rewrite.
    pub entry_count: u32,
    /// Number of `migrate_step` calls needed at [`MAX_STEP_ITEMS`] per call.
    pub estimated_steps: u32,
}

impl DryRun {
    /// Build a dry-run view for `entry_count` entries.
    pub fn new(entry_count: u32) -> Self {
        let estimated_steps = if entry_count == 0 {
            0
        } else {
            entry_count.div_ceil(MAX_STEP_ITEMS)
        };
        Self {
            entry_count,
            estimated_steps,
        }
    }
}

/// Guard used by state-changing entrypoints: returns `true` when a migration
/// is in progress and writes must be rejected. Reads never consult this, so
/// they stay available (and consistent via dual-read routing) mid-migration.
pub fn writes_blocked(state: &MigrationState) -> bool {
    state.in_progress()
}

/// Advance a persisted [`MigrationState`] by up to `limit` entries, calling
/// `apply(index)` for each entry visited. Returns the number of entries
/// advanced. A finished migration is a no-op returning `0`.
pub fn migrate_step<F: FnMut(u32)>(
    state: &mut MigrationState,
    total: u32,
    limit: u32,
    mut apply: F,
) -> u32 {
    if state.done {
        return 0;
    }
    let start = state.cursor;
    let moved = state.advance(limit, total);
    for index in start..start + moved {
        apply(index);
    }
    moved
}

/// Dual-read routing for a layout rewrite that keys single-asset state by
=======
/// asset (e.g. `TotalDeposited` -> `TotalDeposited(asset)`).
///
/// The old layout holds one value per logical item; the new layout holds one
/// value per `(item, asset)` pair. The migration cursor still walks logical
/// items in index order, so a resumed run never re-migrates or skips an item.
/// Callers use [`AssetKeyedMigration::layout`] to decide which layout a read
/// or write must touch, and [`AssetKeyedMigration::step`] to move items.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AssetKeyedMigration {
    inner: Migration,
    assets: u32,
}

impl AssetKeyedMigration {
    pub const fn idle() -> Self {
        Self {
            inner: Migration::idle(),
            assets: 0,
        }
    }

    /// Start migrating `total` logical items across `assets` allowlisted
    /// assets (admin-gated by the caller). `assets == 0` completes at once.
    pub fn begin(&mut self, total: u32, assets: u32) -> Result<(), MigrationError> {
        self.inner.begin(total)?;
        self.assets = assets;
        if assets == 0 && self.inner.phase() == Phase::Running {
            // Nothing to key by: treat as an empty migration.
            self.inner.begin(0)?;
        }
        Ok(())
    }

    /// Migrate up to `max_items` (clamped to `MAX_STEP_ITEMS`) logical items,
    /// calling `apply(item, asset)` for every `(item, asset)` pair of each
    /// migrated item. Returns the number of logical items migrated.
    pub fn step<F: FnMut(u32, u32)>(
        &mut self,
        max_items: u32,
        mut apply: F,
    ) -> Result<u32, MigrationError> {
        let assets = self.assets;
        self.inner.step(max_items, |item| {
            for asset in 0..assets {
                apply(item, asset);
            }
        })
    }

    /// Layout holding `(item, asset)` (used by both reads and writes).
    pub fn layout(&self, item: u32, _asset: u32) -> Layout {
        self.inner.layout(item)
    }

    /// Layout holding a whole logical item (all of its assets).
    pub fn item_layout(&self, item: u32) -> Layout {
        self.inner.layout(item)
    }

    pub fn phase(&self) -> Phase {
        self.inner.phase()
    }

    pub fn cursor(&self) -> u32 {
        self.inner.cursor()
    }

    pub fn assets(&self) -> u32 {
        self.assets
    }

    pub fn is_paused_for_writes(&self) -> bool {
        self.inner.is_paused_for_writes()
    }
}

/// Chunked copy of cold keys from instance storage to persistent storage.
///
/// Unlike `Migration`, the source entry is never removed mid-walk: the copy
/// is additive, so a partially relocated contract still serves reads from
/// the instance entry. `finish` (admin-gated by the caller) removes the
/// instance entries once every key has been copied.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Relocation {
    inner: Migration,
}

impl Relocation {
    pub const fn idle() -> Self {
        Self {
            inner: Migration::idle(),
        }
    }

    /// Start relocating `total` cold keys (admin-gated by the caller).
    pub fn begin(&mut self, total: u32) -> Result<(), MigrationError> {
        self.inner.begin(total)
    }

    /// Copy up to `max_items` (clamped to `MAX_STEP_ITEMS`) keys, calling
    /// `copy(index)` for each. `copy` must write the persistent entry and
    /// leave the instance entry in place. Permissionless.
    /// Returns the number of keys copied.
    pub fn step<F: FnMut(u32)>(
        &mut self,
        max_items: u32,
        mut copy: F,
    ) -> Result<u32, MigrationError> {
        self.inner.step(max_items, |index| copy(index))
    }

    /// Whether `index` has already been copied to persistent storage.
    pub fn is_relocated(&self, index: u32) -> bool {
        self.inner.layout(index) == Layout::New
    }

    pub fn phase(&self) -> Phase {
        self.inner.phase()
    }

    pub fn cursor(&self) -> u32 {
        self.inner.cursor()
    }

    /// True once every key has been copied; the caller may then remove the
    /// instance entries and record `SCHEMA_VERSION`.
    pub fn is_ready_to_finish(&self) -> bool {
        self.inner.phase() == Phase::Complete
    }

    /// Contracts reject non-migration state changes while this is true.
    pub fn is_paused_for_writes(&self) -> bool {
        self.inner.is_paused_for_writes()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    extern crate std;
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// Old layout stores `v`; the migration rewrites it as `v * 2 + 1`.
    fn transform(v: u64) -> u64 {
        v * 2 + 1
    }

    #[derive(Clone, Debug)]
    enum Op {
        Step(u32),
        /// Write `value` at `index % total` through the dual-write route.
        Write(u32, u64),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0u32..40).prop_map(Op::Step),
            (any::<u32>(), 0u64..1_000).prop_map(|(i, v)| Op::Write(i, v)),
        ]
    }

    proptest! {
        /// Interrupted/resumed migration with interleaved writes equals the
        /// one-shot result, with every read consistent along the way.
        #[test]
        fn resumed_equals_one_shot(
            initial in proptest::collection::vec(0u64..1_000, 1..80),
            ops in proptest::collection::vec(op(), 0..120),
        ) {
            let total = initial.len() as u32;
            let mut old: BTreeMap<u32, u64> =
                initial.iter().cloned().enumerate().map(|(i, v)| (i as u32, v)).collect();
            let mut new: BTreeMap<u32, u64> = BTreeMap::new();
            // Reference: logical (old-layout) values after all writes.
            let mut logical: Vec<u64> = initial.clone();

            let mut m = Migration::idle();
            m.begin(total).unwrap();

            let read = |m: &Migration, old: &BTreeMap<u32, u64>, new: &BTreeMap<u32, u64>, i: u32| {
                match m.layout(i) {
                    Layout::New => new.get(&i).copied(),
                    Layout::Old => old.get(&i).copied().map(transform),
                }
            };

            for op in ops {
                match op {
                    Op::Step(n) => {
                        if m.phase() == Phase::Running {
                            let mut moved = Vec::new();
                            m.step(n, |i| moved.push(i)).unwrap();
                            for i in moved {
                                // move: no loss, no duplication
                                let v = old.remove(&i).unwrap();
                                prop_assert!(new.insert(i, transform(v)).is_none());
                            }
                        }
                    }
                    Op::Write(i, v) => {
                        let i = i % total;
                        match m.layout(i) {
                            Layout::New => { new.insert(i, transform(v)); }
                            Layout::Old => { old.insert(i, v); }
                        }
                        logical[i as usize] = v;
                    }
                }
                for i in 0..total {
                    prop_assert_eq!(read(&m, &old, &new, i), Some(transform(logical[i as usize])));
                }
            }

            // Drain to completion.
            while m.phase() == Phase::Running {
                let mut moved = Vec::new();
                m.step(MAX_STEP_ITEMS, |i| moved.push(i)).unwrap();
                for i in moved {
                    let v = old.remove(&i).unwrap();
                    new.insert(i, transform(v));
                }
            }
            let one_shot: BTreeMap<u32, u64> = logical
                .iter()
                .enumerate()
                .map(|(i, v)| (i as u32, transform(*v)))
                .collect();
            prop_assert!(old.is_empty());
            prop_assert_eq!(new, one_shot);
        }
    }

    proptest! {
        /// Asset-keyed migration: every `(item, asset)` pair is moved exactly
        /// once, and dual-read routing stays consistent across interleavings.
        #[test]
        fn asset_keyed_resumed_equals_one_shot(
            total in 1u32..40,
            assets in 1u32..4,
            steps in proptest::collection::vec(0u32..40, 0..60),
        ) {
            let mut m = AssetKeyedMigration::idle();
            m.begin(total, assets).unwrap();
            let mut moved: BTreeMap<(u32, u32), u32> = BTreeMap::new();
            for n in steps {
                if m.phase() != Phase::Running {
                    break;
                }
                let before = m.cursor();
                let done = m.step(n, |item, asset| {
                    // Routing must agree with the cursor at apply time.
                    prop_assert_eq!(m.item_layout(item), Layout::Old);
                    prop_assert!(moved.insert((item, asset), item).is_none());
                }).unwrap();
                prop_assert_eq!(done, m.cursor() - before);
            }
            while m.phase() == Phase::Running {
                m.step(MAX_STEP_ITEMS, |item, asset| {
                    prop_assert!(moved.insert((item, asset), item).is_none());
                }).unwrap();
            }
            prop_assert_eq!(m.phase(), Phase::Complete);
            prop_assert_eq!(moved.len() as u32, total * assets);
            for item in 0..total {
                prop_assert_eq!(m.item_layout(item), Layout::New);
                for asset in 0..assets {
                    prop_assert_eq!(m.layout(item, asset), Layout::New);
                }
            }
        }
    }

    #[test]
    fn asset_keyed_state_machine() {
        let mut m = AssetKeyedMigration::idle();
        assert_eq!(m.step(1, |_, _| {}), Err(MigrationError::NotRunning));
        m.begin(3, 2).unwrap();
        assert!(m.is_paused_for_writes());
        assert_eq!(m.assets(), 2);
        assert_eq!(m.begin(1, 1), Err(MigrationError::AlreadyRunning));
        let mut seen = Vec::new();
        assert_eq!(m.step(u32::MAX, |i, a| seen.push((i, a))).unwrap(), 3);
        assert_eq!(seen, std::vec![(0, 0), (0, 1), (1, 0), (1, 1), (2, 0), (2, 1)]);
        assert_eq!(m.phase(), Phase::Complete);
        assert!(!m.is_paused_for_writes());
        // Zero assets completes immediately.
        m.begin(5, 0).unwrap();
        assert_eq!(m.phase(), Phase::Complete);
    }

    #[test]
    fn state_machine_and_bounds() {
        let mut m = Migration::idle();
        assert_eq!(m.step(1, |_| {}), Err(MigrationError::NotRunning));
        m.begin(60).unwrap();
        assert!(m.is_paused_for_writes());
        assert_eq!(m.begin(1), Err(MigrationError::AlreadyRunning));
        assert_eq!(m.step(u32::MAX, |_| {}).unwrap(), MAX_STEP_ITEMS);
        assert_eq!(m.cursor(), MAX_STEP_ITEMS);
        while m.phase() == Phase::Running {
            m.step(MAX_STEP_ITEMS, |_| {}).unwrap();
        }
        assert_eq!(m.cursor(), 60);
        assert!(!m.is_paused_for_writes());
        m.begin(0).unwrap();
        assert_eq!(m.phase(), Phase::Complete);
    }

    #[test]
    fn schema_version_bumped_for_relocation() {
        assert_eq!(SCHEMA_VERSION, PREVIOUS_SCHEMA_VERSION + 1);
    }

    #[test]
    fn relocation_copies_without_losing_source() {
        let total = 60u32;
        // Instance storage: the cold keys as they exist before the upgrade.
        let mut instance: BTreeMap<u32, u64> = (0..total).map(|i| (i, u64::from(i) * 7)).collect();
        let mut persistent: BTreeMap<u32, u64> = BTreeMap::new();

        let mut r = Relocation::idle();
        assert_eq!(r.step(1, |_| {}), Err(MigrationError::NotRunning));
        r.begin(total).unwrap();
        assert!(r.is_paused_for_writes());
        assert_eq!(r.begin(1), Err(MigrationError::AlreadyRunning));

        while r.phase() == Phase::Running {
            let mut copied = Vec::new();
            r.step(MAX_STEP_ITEMS, |i| copied.push(i)).unwrap();
            for i in copied {
                // Copy, do not move: the instance entry must still be readable.
                let v = *instance.get(&i).unwrap();
                persistent.insert(i, v);
            }
            // Every key is readable from at least one location at all times.
            for i in 0..total {
                let readable = instance.contains_key(&i) || persistent.contains_key(&i);
                assert!(readable, "key {i} unreadable mid-relocation");
            }
        }

        assert!(r.is_ready_to_finish());
        assert!(!r.is_paused_for_writes());
        assert_eq!(r.cursor(), total);
        assert_eq!(persistent.len() as u32, total);
        for i in 0..total {
            assert!(r.is_relocated(i));
            assert_eq!(persistent.get(&i), instance.get(&i));
        }

        // `finish`: drop the instance entries now that the copy is complete.
        instance.clear();
        assert!(instance.is_empty());
        assert_eq!(persistent.len() as u32, total);
    }

    #[test]
    fn relocation_of_empty_set_completes_immediately() {
        let mut r = Relocation::idle();
        r.begin(0).unwrap();
        assert_eq!(r.phase(), Phase::Complete);
        assert!(r.is_ready_to_finish());
        assert!(!r.is_paused_for_writes());
    }

    #[test]
    fn generic_migration_state_advances_and_blocks_writes() {
        let mut state = MigrationState::new(2, 3);
        assert!(state.in_progress());
        assert!(writes_blocked(&state));
        assert_eq!(state.advance(MAX_STEP_ITEMS, 60), MAX_STEP_ITEMS);
        assert_eq!(state.cursor, MAX_STEP_ITEMS);
        assert!(!state.done);
        // Clamped regardless of the requested limit.
        assert_eq!(state.advance(u32::MAX, 60), MAX_STEP_ITEMS);
        while !state.done {
            state.advance(MAX_STEP_ITEMS, 60);
        }
        assert_eq!(state.cursor, 60);
        assert!(!writes_blocked(&state));
        // Advancing a finished migration is a no-op.
        assert_eq!(state.advance(MAX_STEP_ITEMS, 60), 0);
    }

    #[test]
    fn dry_run_reports_entry_count_and_estimated_steps() {
        assert_eq!(DryRun::new(0), DryRun { entry_count: 0, estimated_steps: 0 });
        assert_eq!(DryRun::new(1).estimated_steps, 1);
        assert_eq!(DryRun::new(MAX_STEP_ITEMS).estimated_steps, 1);
        assert_eq!(DryRun::new(MAX_STEP_ITEMS + 1).estimated_steps, 2);
        let view = DryRun::new(10_000);
        assert_eq!(view.entry_count, 10_000);
        assert_eq!(view.estimated_steps, 10_000u32.div_ceil(MAX_STEP_ITEMS));
    }

    #[test]
    fn sample_migration_of_10k_entries_completes_over_several_calls() {
        const TOTAL: u32 = 10_000;
        // Old layout: `v`; new layout: `v * 2 + 1`.
        let mut store: BTreeMap<u32, u64> = (0..TOTAL).map(|i| (i, u64::from(i))).collect();
        let mut state = MigrationState::new(2, 3);
        let dry_run = DryRun::new(TOTAL);
        assert_eq!(dry_run.entry_count, TOTAL);

        let mut calls = 0u32;
        let mut migrated = 0u32;
        while !state.done {
            assert!(writes_blocked(&state));
            let before = state.cursor;
            let moved = migrate_step(&mut state, TOTAL, MAX_STEP_ITEMS, |i| {
                let v = store.get(&i).copied().unwrap();
                store.insert(i, transform(v));
            });
            assert_eq!(moved, state.cursor - before);
            migrated += moved;
            calls += 1;
            // Reads stay consistent mid-migration: every entry is readable
            // and already-migrated entries carry the new layout.
            for i in 0..TOTAL {
                let v = store.get(&i).copied().unwrap();
                if i < state.cursor {
                    assert_eq!(v, transform(u64::from(i)));
                } else {
                    assert_eq!(v, u64::from(i));
                }
            }
        }
        assert_eq!(migrated, TOTAL);
        assert_eq!(calls, dry_run.estimated_steps);
        assert!(calls > 1);
        assert!(!writes_blocked(&state));
        for i in 0..TOTAL {
            assert_eq!(store.get(&i).copied().unwrap(), transform(u64::from(i)));
        }
        // Further steps are no-ops once done.
        assert_eq!(migrate_step(&mut state, TOTAL, MAX_STEP_ITEMS, |_| panic!()), 0);
    }
}

use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{DialectId, Signal, SmallBytes, Symbol};
use rustc_hash::FxHashMap;

pub use crate::exec_tables::{
    FuncTable, FunctionEntry, JobEntry, JobState, JobTable, ModuleRegistry, ModuleState,
};

/// Kind tag used to domain-separate alias table hashes.
const ALIAS_KIND_NORMAL: u8 = 1;
const ALIAS_KIND_GLOBAL: u8 = 2;
const ALIAS_KIND_SUFFIX: u8 = 3;

/// Deterministic 64-bit FNV-1a offset basis and prime mixed through SplitMix64.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

const MAX_ALIAS_DELTAS: usize = 256;
static NEXT_ALIAS_TABLE_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_alias_table_id() -> u64 {
    NEXT_ALIAS_TABLE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Command, global (`alias -g`), and suffix (`alias -s`) alias tables with an
/// order-independent deterministic 64-bit fingerprint updated in O(1) on mutation
/// and a bounded mutation journal for incremental parser snapshot sync.
#[derive(Debug)]
pub struct AliasTable {
    pub normal: FxHashMap<Symbol, SmallBytes>,
    pub global: FxHashMap<Symbol, SmallBytes>,
    pub suffix: FxHashMap<Symbol, SmallBytes>,
    pub fingerprint: u64,
    table_id: u64,
    mutation_epoch: u64,
    delta_base_epoch: u64,
    deltas: Vec<(AliasChangeKind, Symbol)>,
}

impl Default for AliasTable {
    fn default() -> Self {
        Self {
            normal: FxHashMap::default(),
            global: FxHashMap::default(),
            suffix: FxHashMap::default(),
            fingerprint: 0,
            table_id: next_alias_table_id(),
            mutation_epoch: 0,
            delta_base_epoch: 0,
            deltas: Vec::new(),
        }
    }
}

impl Clone for AliasTable {
    fn clone(&self) -> Self {
        Self {
            normal: self.normal.clone(),
            global: self.global.clone(),
            suffix: self.suffix.clone(),
            fingerprint: self.fingerprint,
            table_id: next_alias_table_id(),
            mutation_epoch: 0,
            delta_base_epoch: 0,
            deltas: Vec::new(),
        }
    }
}

impl PartialEq for AliasTable {
    fn eq(&self, other: &Self) -> bool {
        self.fingerprint == other.fingerprint
            && self.normal == other.normal
            && self.global == other.global
            && self.suffix == other.suffix
    }
}

impl Eq for AliasTable {}

/// Alias table kind tag (retained for public API compatibility).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum AliasChangeKind {
    Normal,
    Global,
    Suffix,
}

impl AliasTable {
    /// Creates an empty alias table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the deterministic fingerprint covering all normal, global, and suffix aliases.
    #[inline]
    #[must_use]
    pub const fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Returns the unique identity of this table instance (clones receive a fresh ID).
    #[inline]
    #[must_use]
    pub const fn table_id(&self) -> u64 {
        self.table_id
    }

    /// Returns the monotonic mutation counter incremented on every alias mutation or reset.
    #[inline]
    #[must_use]
    pub const fn mutation_epoch(&self) -> u64 {
        self.mutation_epoch
    }

    /// Returns the recorded mutation deltas since `since_epoch`, or `None` if the caller
    /// fell behind the bounded journal or passed a future epoch.
    #[inline]
    #[must_use]
    pub fn deltas_since(&self, since_epoch: u64) -> Option<&[(AliasChangeKind, Symbol)]> {
        if since_epoch < self.delta_base_epoch || since_epoch > self.mutation_epoch {
            return None;
        }
        let offset = usize::try_from(since_epoch - self.delta_base_epoch).ok()?;
        self.deltas.get(offset..)
    }

    #[inline]
    fn record_delta(&mut self, kind: AliasChangeKind, name: Symbol) {
        if self.deltas.len() >= MAX_ALIAS_DELTAS {
            self.deltas.clear();
            self.delta_base_epoch = self.mutation_epoch;
        }
        self.deltas.push((kind, name));
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
    }

    #[inline]
    fn reset_deltas(&mut self) {
        self.deltas.clear();
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        self.delta_base_epoch = self.mutation_epoch;
    }

    /// Returns `true` if no aliases of any kind are defined.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.normal.is_empty() && self.global.is_empty() && self.suffix.is_empty()
    }

    /// Returns the total number of alias definitions across all three tables.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.normal.len() + self.global.len() + self.suffix.len()
    }

    fn set_in(
        map: &mut FxHashMap<Symbol, SmallBytes>,
        fp: &mut u64,
        kind: u8,
        name: Symbol,
        expansion: SmallBytes,
    ) -> Option<SmallBytes> {
        let new_hash = alias_entry_hash(kind, name, expansion.as_bytes());
        let prev = map.insert(name, expansion);
        if let Some(ref old) = prev {
            *fp ^= alias_entry_hash(kind, name, old.as_bytes());
        }
        *fp ^= new_hash;
        prev
    }

    fn remove_in(
        map: &mut FxHashMap<Symbol, SmallBytes>,
        fp: &mut u64,
        kind: u8,
        name: Symbol,
    ) -> Option<SmallBytes> {
        let prev = map.remove(&name)?;
        *fp ^= alias_entry_hash(kind, name, prev.as_bytes());
        Some(prev)
    }

    /// Inserts or replaces a command-position alias and updates `fingerprint`.
    pub fn set_normal(&mut self, name: Symbol, expansion: SmallBytes) -> Option<SmallBytes> {
        let prev = Self::set_in(
            &mut self.normal,
            &mut self.fingerprint,
            ALIAS_KIND_NORMAL,
            name,
            expansion,
        );
        self.record_delta(AliasChangeKind::Normal, name);
        prev
    }

    /// Inserts or replaces a global alias (`alias -g`) and updates `fingerprint`.
    pub fn set_global(&mut self, name: Symbol, expansion: SmallBytes) -> Option<SmallBytes> {
        let prev = Self::set_in(
            &mut self.global,
            &mut self.fingerprint,
            ALIAS_KIND_GLOBAL,
            name,
            expansion,
        );
        self.record_delta(AliasChangeKind::Global, name);
        prev
    }

    /// Inserts or replaces a suffix alias (`alias -s`) and updates `fingerprint`.
    pub fn set_suffix(&mut self, name: Symbol, expansion: SmallBytes) -> Option<SmallBytes> {
        let prev = Self::set_in(
            &mut self.suffix,
            &mut self.fingerprint,
            ALIAS_KIND_SUFFIX,
            name,
            expansion,
        );
        self.record_delta(AliasChangeKind::Suffix, name);
        prev
    }

    /// Removes a command-position alias and updates `fingerprint`.
    pub fn remove_normal(&mut self, name: Symbol) -> Option<SmallBytes> {
        let prev = Self::remove_in(
            &mut self.normal,
            &mut self.fingerprint,
            ALIAS_KIND_NORMAL,
            name,
        );
        if prev.is_some() {
            self.record_delta(AliasChangeKind::Normal, name);
        }
        prev
    }

    /// Removes all command-position aliases and updates `fingerprint`.
    pub fn clear_normal(&mut self) {
        if !self.normal.is_empty() {
            self.normal.clear();
            self.recompute_fingerprint();
        }
    }

    /// Removes a global alias and updates `fingerprint`.
    pub fn remove_global(&mut self, name: Symbol) -> Option<SmallBytes> {
        let prev = Self::remove_in(
            &mut self.global,
            &mut self.fingerprint,
            ALIAS_KIND_GLOBAL,
            name,
        );
        if prev.is_some() {
            self.record_delta(AliasChangeKind::Global, name);
        }
        prev
    }

    /// Removes a suffix alias and updates `fingerprint`.
    pub fn remove_suffix(&mut self, name: Symbol) -> Option<SmallBytes> {
        let prev = Self::remove_in(
            &mut self.suffix,
            &mut self.fingerprint,
            ALIAS_KIND_SUFFIX,
            name,
        );
        if prev.is_some() {
            self.record_delta(AliasChangeKind::Suffix, name);
        }
        prev
    }

    /// Looks up a command-position alias.
    #[inline]
    #[must_use]
    pub fn get_normal(&self, name: Symbol) -> Option<&SmallBytes> {
        self.normal.get(&name)
    }

    /// Looks up a global alias.
    #[inline]
    #[must_use]
    pub fn get_global(&self, name: Symbol) -> Option<&SmallBytes> {
        self.global.get(&name)
    }

    /// Looks up a suffix alias.
    #[inline]
    #[must_use]
    pub fn get_suffix(&self, name: Symbol) -> Option<&SmallBytes> {
        self.suffix.get(&name)
    }

    /// Clears all alias tables and resets `fingerprint` to `0`.
    pub fn clear(&mut self) {
        self.normal.clear();
        self.global.clear();
        self.suffix.clear();
        self.fingerprint = 0;
        self.reset_deltas();
    }

    /// Recomputes `fingerprint` from scratch after direct map mutations.
    pub fn recompute_fingerprint(&mut self) -> u64 {
        let mut fp = 0u64;
        for (kind, map) in [
            (ALIAS_KIND_NORMAL, &self.normal),
            (ALIAS_KIND_GLOBAL, &self.global),
            (ALIAS_KIND_SUFFIX, &self.suffix),
        ] {
            for (&name, val) in map {
                fp ^= alias_entry_hash(kind, name, val.as_bytes());
            }
        }
        self.fingerprint = fp;
        self.reset_deltas();
        fp
    }
}

fn alias_entry_hash(kind: u8, name: Symbol, val: &[u8]) -> u64 {
    let mut h = FNV_OFFSET_BASIS;
    h ^= u64::from(kind);
    h = h.wrapping_mul(FNV_PRIME);
    for b in name.as_u32().to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for &b in val {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Condition or POSIX signal that triggers a registered trap handler.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub enum TrapTrigger {
    Signal(Signal),
    Exit,
    Err,
    Debug,
    Return,
    Zerr,
}

/// Action executed when a [`TrapTrigger`] fires.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum TrapAction {
    Default,
    Ignore,
    Run {
        source: SmallBytes,
        dialect: DialectId,
    },
}

/// Per-shell (or `LOCAL_TRAPS` per-function) trap handler table.
#[derive(Clone, Default, Debug)]
pub struct TrapTable {
    traps: FxHashMap<TrapTrigger, TrapAction>,
    epoch: u64,
    startup_ignored: u64,
    startup_probed: u64,
}

impl PartialEq for TrapTable {
    fn eq(&self, other: &Self) -> bool {
        self.traps == other.traps
    }
}

impl Eq for TrapTable {}

impl TrapTable {
    /// Creates an empty trap table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the monotonic mutation epoch incremented whenever trap entries change.
    #[inline]
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Registers or replaces the action for `trigger`.
    pub fn set(&mut self, trigger: TrapTrigger, action: TrapAction) -> Option<TrapAction> {
        let prev = self.traps.insert(trigger, action);
        self.bump_epoch();
        prev
    }

    /// Looks up the registered action for `trigger`.
    #[inline]
    #[must_use]
    pub fn get(&self, trigger: TrapTrigger) -> Option<&TrapAction> {
        self.traps.get(&trigger)
    }

    /// Removes the handler for `trigger`, reverting it to shell defaults.
    pub fn remove(&mut self, trigger: TrapTrigger) -> Option<TrapAction> {
        let removed = self.traps.remove(&trigger);
        if removed.is_some() {
            self.bump_epoch();
        }
        removed
    }

    /// Takes out the traps that Bash functions and subshells do not inherit, unless `set -E` (for
    /// `ERR`) or `set -T` (for `DEBUG` and `RETURN`) says so.
    pub fn take_uninherited(&mut self, errtrace: bool, functrace: bool) -> Self {
        let mut taken = Self::default();
        for (trigger, is_inherited) in [
            (TrapTrigger::Err, errtrace),
            (TrapTrigger::Debug, functrace),
            (TrapTrigger::Return, functrace),
        ] {
            if !is_inherited && let Some(action) = self.traps.remove(&trigger) {
                taken.traps.insert(trigger, action);
            }
        }
        if !taken.is_empty() {
            self.bump_epoch();
        }
        taken
    }

    /// Puts back traps of [`Self::take_uninherited`], except where a new one has been set.
    pub fn restore_uninherited(&mut self, taken: Self) {
        let mut changed = false;
        for (trigger, action) in taken.traps {
            if let std::collections::hash_map::Entry::Vacant(e) = self.traps.entry(trigger) {
                e.insert(action);
                changed = true;
            }
        }
        if changed {
            self.bump_epoch();
        }
    }

    /// Iterates over all configured traps.
    pub fn iter(&self) -> impl Iterator<Item = (&TrapTrigger, &TrapAction)> {
        self.traps.iter()
    }

    /// Returns the number of configured traps.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.traps.len()
    }

    /// Returns `true` if no traps are registered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.traps.is_empty()
    }

    /// Records a signal that was `SIG_IGN` when a non-interactive shell started.
    pub fn mark_startup_ignored(&mut self, sig: Signal) {
        if (1..64).contains(&sig.0) {
            let bit = 1u64 << sig.0;
            self.startup_probed |= bit;
            self.startup_ignored |= bit;
        }
        self.set(TrapTrigger::Signal(sig), TrapAction::Ignore);
    }

    /// Returns `true` if `sig`'s startup `SIG_IGN` status has already been probed.
    #[inline]
    #[must_use]
    pub fn is_startup_probed(&self, sig: Signal) -> bool {
        (1..64).contains(&sig.0) && (self.startup_probed & (1u64 << sig.0)) != 0
    }

    /// Records the result of lazily probing whether `sig` was `SIG_IGN` at startup.
    pub fn record_startup_probe(&mut self, sig: Signal, ignored: bool) {
        if !(1..64).contains(&sig.0) {
            return;
        }
        self.startup_probed |= 1u64 << sig.0;
        if ignored {
            self.mark_startup_ignored(sig);
        }
    }

    /// Returns `true` if `sig` was `SIG_IGN` at non-interactive shell startup.
    #[inline]
    #[must_use]
    pub fn is_startup_ignored(&self, sig: Signal) -> bool {
        (1..64).contains(&sig.0) && (self.startup_ignored & (1u64 << sig.0)) != 0
    }

    /// Clears all registered traps.
    pub fn clear(&mut self) {
        if !self.traps.is_empty() {
            self.traps.clear();
            self.bump_epoch();
        }
    }
}

/// Selector for Zsh hook function arrays (`precmd_functions`, etc.).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ZshHookKind {
    Precmd,
    Preexec,
    Chpwd,
    Periodic,
    Zshexit,
}

/// Zsh lifecycle hook function arrays (`precmd_functions`, `preexec_functions`, etc.).
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct ZshHookTable {
    pub precmd: Vec<SmallBytes>,
    pub preexec: Vec<SmallBytes>,
    pub chpwd: Vec<SmallBytes>,
    pub periodic: Vec<SmallBytes>,
    pub zshexit: Vec<SmallBytes>,
}

impl ZshHookTable {
    /// Creates an empty hook table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrows the hook list for `kind`.
    #[must_use]
    pub fn hooks(&self, kind: ZshHookKind) -> &[SmallBytes] {
        match kind {
            ZshHookKind::Precmd => &self.precmd,
            ZshHookKind::Preexec => &self.preexec,
            ZshHookKind::Chpwd => &self.chpwd,
            ZshHookKind::Periodic => &self.periodic,
            ZshHookKind::Zshexit => &self.zshexit,
        }
    }

    /// Appends `func_name` to `kind` if not already registered (`add-zsh-hook`).
    pub fn add_hook(&mut self, kind: ZshHookKind, func_name: SmallBytes) {
        let list = self.hooks_mut(kind);
        if !list.iter().any(|existing| existing == &func_name) {
            list.push(func_name);
        }
    }

    /// Removes `func_name` from `kind`, returning `true` if it was present.
    pub fn remove_hook(&mut self, kind: ZshHookKind, func_name: &[u8]) -> bool {
        let list = self.hooks_mut(kind);
        let before = list.len();
        list.retain(|item| item.as_bytes() != func_name);
        list.len() != before
    }

    /// Returns `true` if all five hook arrays are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.precmd.is_empty()
            && self.preexec.is_empty()
            && self.chpwd.is_empty()
            && self.periodic.is_empty()
            && self.zshexit.is_empty()
    }

    fn hooks_mut(&mut self, kind: ZshHookKind) -> &mut Vec<SmallBytes> {
        match kind {
            ZshHookKind::Precmd => &mut self.precmd,
            ZshHookKind::Preexec => &mut self.preexec,
            ZshHookKind::Chpwd => &mut self.chpwd,
            ZshHookKind::Periodic => &mut self.periodic,
            ZshHookKind::Zshexit => &mut self.zshexit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_table_delta_journal_rollover_reset_and_clone_identity() {
        let mut tbl = AliasTable::new();
        assert_eq!(tbl.mutation_epoch(), 0);
        assert_eq!(tbl.deltas_since(0), Some(&[][..]));
        assert_eq!(tbl.deltas_since(1), None);

        tbl.set_normal(Symbol(1), SmallBytes::from("ls -l"));
        tbl.set_global(Symbol(2), SmallBytes::from("| rg"));
        tbl.set_suffix(Symbol(3), SmallBytes::from("nvim"));
        assert_eq!(tbl.mutation_epoch(), 3);
        assert_eq!(tbl.deltas_since(1).map(<[_]>::len), Some(2));

        assert!(tbl.remove_normal(Symbol(999)).is_none());
        assert_eq!(tbl.mutation_epoch(), 3);
        assert!(tbl.remove_normal(Symbol(1)).is_some());
        assert_eq!(tbl.mutation_epoch(), 4);

        let cloned = tbl.clone();
        assert_eq!(cloned, tbl);
        assert_ne!(cloned.table_id(), tbl.table_id());
        assert_eq!(cloned.mutation_epoch(), 0);

        // Rollover past MAX_ALIAS_DELTAS preserves deltas from epoch 256 while rejecting stale epochs.
        for i in 0..MAX_ALIAS_DELTAS {
            tbl.set_normal(Symbol(100 + i as u32), SmallBytes::from("echo"));
        }
        let rollover_epoch = tbl.mutation_epoch();
        assert_eq!(rollover_epoch, 4 + MAX_ALIAS_DELTAS as u64);
        assert!(tbl.deltas_since(0).is_none());
        assert!(tbl.deltas_since(rollover_epoch - 1).is_some());

        tbl.recompute_fingerprint();
        assert!(tbl.deltas_since(rollover_epoch).is_none());
        let after_recompute = tbl.mutation_epoch();
        assert_eq!(tbl.deltas_since(after_recompute), Some(&[][..]));

        tbl.clear();
        assert!(tbl.deltas_since(after_recompute).is_none());
        assert_eq!(tbl.fingerprint(), 0);
    }
}

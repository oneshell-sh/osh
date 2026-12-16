use osh_core::{DialectId, Signal, SmallBytes, Symbol};
use rustc_hash::FxHashMap;

pub use crate::exec_tables::{
    EmulationMode, FuncTable, FunctionEntry, JobEntry, JobState, JobTable, ModuleRegistry,
    ModuleState, StickyEmulation,
};

/// Kind tag used to domain-separate alias table hashes.
const ALIAS_KIND_NORMAL: u8 = 1;
const ALIAS_KIND_GLOBAL: u8 = 2;
const ALIAS_KIND_SUFFIX: u8 = 3;

/// Deterministic 64-bit FNV-1a offset basis and prime mixed through SplitMix64.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Command, global (`alias -g`), and suffix (`alias -s`) alias tables with an
/// order-independent deterministic 64-bit fingerprint updated in O(1) on mutation.
#[derive(Clone, Default, Debug)]
pub struct AliasTable {
    pub normal: FxHashMap<Symbol, SmallBytes>,
    pub global: FxHashMap<Symbol, SmallBytes>,
    pub suffix: FxHashMap<Symbol, SmallBytes>,
    pub fingerprint: u64,
    /// Incremental `(kind, symbol)` mutation log for O(1) parser-snapshot sync.
    changes: Vec<(u8, Symbol)>,
    /// Monotonic epoch incremented on bulk resets (`clear` / `recompute_fingerprint`).
    reset_epoch: u64,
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

/// Alias table kind tag emitted by [`AliasTable::changes_since`].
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

    /// Inserts or replaces a command-position alias and updates `fingerprint`.
    pub fn set_normal(&mut self, name: Symbol, expansion: SmallBytes) -> Option<SmallBytes> {
        let new_hash = alias_entry_hash(ALIAS_KIND_NORMAL, name, expansion.as_bytes());
        let prev = self.normal.insert(name, expansion);
        if let Some(ref old) = prev {
            self.fingerprint ^= alias_entry_hash(ALIAS_KIND_NORMAL, name, old.as_bytes());
        }
        self.fingerprint ^= new_hash;
        self.record_change(ALIAS_KIND_NORMAL, name);
        prev
    }

    /// Inserts or replaces a global alias (`alias -g`) and updates `fingerprint`.
    pub fn set_global(&mut self, name: Symbol, expansion: SmallBytes) -> Option<SmallBytes> {
        let new_hash = alias_entry_hash(ALIAS_KIND_GLOBAL, name, expansion.as_bytes());
        let prev = self.global.insert(name, expansion);
        if let Some(ref old) = prev {
            self.fingerprint ^= alias_entry_hash(ALIAS_KIND_GLOBAL, name, old.as_bytes());
        }
        self.fingerprint ^= new_hash;
        self.record_change(ALIAS_KIND_GLOBAL, name);
        prev
    }

    /// Inserts or replaces a suffix alias (`alias -s`) and updates `fingerprint`.
    pub fn set_suffix(&mut self, name: Symbol, expansion: SmallBytes) -> Option<SmallBytes> {
        let new_hash = alias_entry_hash(ALIAS_KIND_SUFFIX, name, expansion.as_bytes());
        let prev = self.suffix.insert(name, expansion);
        if let Some(ref old) = prev {
            self.fingerprint ^= alias_entry_hash(ALIAS_KIND_SUFFIX, name, old.as_bytes());
        }
        self.fingerprint ^= new_hash;
        self.record_change(ALIAS_KIND_SUFFIX, name);
        prev
    }

    /// Removes a command-position alias and updates `fingerprint`.
    pub fn remove_normal(&mut self, name: Symbol) -> Option<SmallBytes> {
        let prev = self.normal.remove(&name)?;
        self.fingerprint ^= alias_entry_hash(ALIAS_KIND_NORMAL, name, prev.as_bytes());
        self.record_change(ALIAS_KIND_NORMAL, name);
        Some(prev)
    }

    /// Removes a global alias and updates `fingerprint`.
    pub fn remove_global(&mut self, name: Symbol) -> Option<SmallBytes> {
        let prev = self.global.remove(&name)?;
        self.fingerprint ^= alias_entry_hash(ALIAS_KIND_GLOBAL, name, prev.as_bytes());
        self.record_change(ALIAS_KIND_GLOBAL, name);
        Some(prev)
    }

    /// Removes a suffix alias and updates `fingerprint`.
    pub fn remove_suffix(&mut self, name: Symbol) -> Option<SmallBytes> {
        let prev = self.suffix.remove(&name)?;
        self.fingerprint ^= alias_entry_hash(ALIAS_KIND_SUFFIX, name, prev.as_bytes());
        self.record_change(ALIAS_KIND_SUFFIX, name);
        Some(prev)
    }

    /// Returns the current `(reset_epoch, change_cursor)` watermark for incremental sync.
    #[inline]
    #[must_use]
    pub fn sync_cursor(&self) -> (u64, usize) {
        (self.reset_epoch, self.changes.len())
    }

    /// Iterates over alias mutations recorded since `(epoch, cursor)`, or returns `None`
    /// if a bulk reset occurred and the caller must perform a full rebuild.
    pub fn changes_since(
        &self,
        epoch: u64,
        cursor: usize,
    ) -> Option<impl Iterator<Item = (AliasChangeKind, Symbol)> + '_> {
        if epoch != self.reset_epoch || cursor > self.changes.len() {
            return None;
        }
        Some(self.changes[cursor..].iter().map(|&(k, sym)| {
            let kind = match k {
                ALIAS_KIND_GLOBAL => AliasChangeKind::Global,
                ALIAS_KIND_SUFFIX => AliasChangeKind::Suffix,
                _ => AliasChangeKind::Normal,
            };
            (kind, sym)
        }))
    }

    fn record_change(&mut self, kind: u8, name: Symbol) {
        const MAX_CHANGE_LOG: usize = 4096;
        if self.changes.len() >= MAX_CHANGE_LOG {
            self.changes.clear();
            self.reset_epoch = self.reset_epoch.wrapping_add(1);
        } else {
            self.changes.push((kind, name));
        }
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
        self.changes.clear();
        self.reset_epoch = self.reset_epoch.wrapping_add(1);
    }

    /// Recomputes `fingerprint` from scratch after direct map mutations.
    pub fn recompute_fingerprint(&mut self) -> u64 {
        let mut fp = 0u64;
        for (&name, val) in &self.normal {
            fp ^= alias_entry_hash(ALIAS_KIND_NORMAL, name, val.as_bytes());
        }
        for (&name, val) in &self.global {
            fp ^= alias_entry_hash(ALIAS_KIND_GLOBAL, name, val.as_bytes());
        }
        for (&name, val) in &self.suffix {
            fp ^= alias_entry_hash(ALIAS_KIND_SUFFIX, name, val.as_bytes());
        }
        self.fingerprint = fp;
        self.changes.clear();
        self.reset_epoch = self.reset_epoch.wrapping_add(1);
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
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct TrapTable {
    traps: FxHashMap<TrapTrigger, TrapAction>,
}

impl TrapTable {
    /// Creates an empty trap table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces the action for `trigger`.
    pub fn set(&mut self, trigger: TrapTrigger, action: TrapAction) -> Option<TrapAction> {
        self.traps.insert(trigger, action)
    }

    /// Looks up the registered action for `trigger`.
    #[inline]
    #[must_use]
    pub fn get(&self, trigger: TrapTrigger) -> Option<&TrapAction> {
        self.traps.get(&trigger)
    }

    /// Removes the handler for `trigger`, reverting it to shell defaults.
    pub fn remove(&mut self, trigger: TrapTrigger) -> Option<TrapAction> {
        self.traps.remove(&trigger)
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

    /// Clears all registered traps.
    pub fn clear(&mut self) {
        self.traps.clear();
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

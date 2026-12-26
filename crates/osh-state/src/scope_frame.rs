//! One frame of the scope stack.

use std::sync::Arc;

use osh_core::{Interner, NulFreeBytes, NulPolicy, ShellOptions, SmallBytes, Symbol};
use osh_hir::AssignScope;
use rustc_hash::FxHashMap;

use crate::scope::{
    GLOBAL_FRAME_IDX, LookupHit, ScopeCell, ScopeKind, ScopeStack, StateError, VarSlot,
};
use crate::value::{Value, VarFlags};

/// Slot count threshold above which a [`ScopeFrame`] builds its lazy hash index.
const LINEAR_SCAN_LIMIT: usize = 8;

/// Maximum `Symbol` index accelerated by the global frame's direct-mapped slot vector.
pub(crate) const DENSE_INDEX_CAP: usize = 8192;

/// Sentinel stored in [`ScopeFrame::dense_index`] for absent symbols.
pub(crate) const DENSE_EMPTY: u32 = u32::MAX;

#[inline]
pub(crate) const fn sym_bloom_masks(name: Symbol) -> (u64, u64) {
    let h = name.0.wrapping_mul(0x9E37_79B1);
    (1u64 << (h & 63), 1u64 << ((h >> 26) & 63))
}

/// Single scope frame holding dense variable slots and a lazy symbol-to-slot index.
#[derive(Clone, Debug)]
pub struct ScopeFrame {
    pub kind: ScopeKind,
    pub slots: Vec<ScopeCell>,
    /// Rebuildable acceleration index mapping each live cell's name to its index in `slots`.
    pub(crate) index: Option<FxHashMap<Symbol, u32>>,
    pub(crate) bloom_lo: u64,
    pub(crate) bloom_hi: u64,
    /// Direct-mapped `Symbol -> slot` vector populated only for [`ScopeKind::Global`].
    pub(crate) dense_index: Vec<u32>,
    pub(crate) touched_export: bool,
    /// Scoped `getopts` `(optind, char_offset)` cursor owned by this frame's `OPTIND`.
    pub getopts_cursor: Option<(usize, usize)>,
}

impl ScopeFrame {
    /// Creates an empty scope frame with zero heap allocations.
    #[must_use]
    pub const fn new(kind: ScopeKind) -> Self {
        Self {
            kind,
            slots: Vec::new(),
            index: None,
            bloom_lo: 0,
            bloom_hi: 0,
            dense_index: Vec::new(),
            touched_export: false,
            getopts_cursor: None,
        }
    }

    #[inline]
    pub(crate) fn record_symbol(&mut self, name: Symbol, idx_u32: u32) {
        let (m_lo, m_hi) = sym_bloom_masks(name);
        self.bloom_lo |= m_lo;
        self.bloom_hi |= m_hi;
        let key = name.0 as usize;
        if matches!(self.kind, ScopeKind::Global) && key < DENSE_INDEX_CAP {
            if key >= self.dense_index.len() {
                self.dense_index.resize(key + 1, DENSE_EMPTY);
            }
            self.dense_index[key] = idx_u32;
        }
    }

    #[inline]
    pub(crate) const fn bloom_may_contain(&self, m_lo: u64, m_hi: u64) -> bool {
        (self.bloom_lo & m_lo) != 0 && (self.bloom_hi & m_hi) != 0
    }

    #[inline]
    pub(crate) fn find_slot_after_bloom(&self, name: Symbol) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        if let Some(ref map) = self.index {
            map.get(&name).map(|&idx| idx as usize)
        } else {
            self.slots.iter().position(|cell| cell.name() == Some(name))
        }
    }

    /// Finds the dense slot index for `name` within this frame.
    #[inline]
    #[must_use]
    pub fn find_slot(&self, name: Symbol) -> Option<usize> {
        let key = name.0 as usize;
        if !self.dense_index.is_empty() && key < DENSE_INDEX_CAP {
            let idx = self.dense_index.get(key).copied().unwrap_or(DENSE_EMPTY);
            return (idx != DENSE_EMPTY).then_some(idx as usize);
        }
        let (m_lo, m_hi) = sym_bloom_masks(name);
        if !self.bloom_may_contain(m_lo, m_hi) {
            return None;
        }
        self.find_slot_after_bloom(name)
    }

    /// Materializes `self.index` if not already populated.
    pub(crate) fn ensure_index(&mut self) -> &mut FxHashMap<Symbol, u32> {
        if self.index.is_none() {
            let mut map = FxHashMap::with_capacity_and_hasher(self.slots.len(), Default::default());
            for (idx, cell) in self.slots.iter().enumerate() {
                if let Some(name) = cell.name() {
                    let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
                    map.insert(name, idx_u32);
                }
            }
            self.index = Some(map);
        }
        self.index.as_mut().expect("index just initialized")
    }

    pub(crate) fn push_slot(&mut self, slot: VarSlot) -> usize {
        let name = slot.name;
        let idx = self.slots.len();
        let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
        self.slots.push(ScopeCell::Slot(slot));
        self.record_symbol(name, idx_u32);
        if let Some(ref mut map) = self.index {
            map.insert(name, idx_u32);
        } else if self.slots.len() > LINEAR_SCAN_LIMIT {
            self.ensure_index();
        }
        idx
    }

    pub(crate) fn set_non_slot_cell(&mut self, name: Symbol, cell: ScopeCell) -> usize {
        let map = self.ensure_index();
        if let Some(&existing) = map.get(&name) {
            let idx = existing as usize;
            self.slots[idx] = cell;
            idx
        } else {
            let idx = self.slots.len();
            let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
            self.slots.push(cell);
            self.index
                .as_mut()
                .expect("index initialized")
                .insert(name, idx_u32);
            self.record_symbol(name, idx_u32);
            idx
        }
    }

    /// Sets the cell of `slot.name`, whatever it was before.
    pub fn put_slot(&mut self, slot: VarSlot) {
        if let Some(idx) = self.find_slot(slot.name) {
            self.slots[idx] = ScopeCell::Slot(slot);
        } else {
            self.push_slot(slot);
        }
    }

    /// Forgets `name` in this frame.
    pub fn remove_slot(&mut self, name: Symbol) {
        if let Some(idx) = self.ensure_index().remove(&name) {
            self.slots[idx as usize] = ScopeCell::Tombstone;
            if let Some(entry) = self.dense_index.get_mut(name.0 as usize) {
                *entry = DENSE_EMPTY;
            }
        }
    }

    /// Every name that this frame knows about, in no particular order.
    pub fn cells(&self) -> impl Iterator<Item = (Symbol, &ScopeCell)> {
        self.slots
            .iter()
            .filter_map(|cell| cell.name().map(|name| (name, cell)))
    }
}

impl ScopeStack {
    /// The innermost slot of each name. `None` marks a name that was unset in a function.
    ///
    /// Private variables count only in the function that declared them.
    #[must_use]
    pub fn visible_slots(&self) -> FxHashMap<Symbol, Option<&VarSlot>> {
        let active_local = self.active_local_frame_idx();
        let mut visible = FxHashMap::default();
        for (frame_idx, frame) in self.frames.iter().enumerate() {
            for (name, cell) in frame.cells() {
                match cell {
                    ScopeCell::Slot(slot)
                        if frame_idx == active_local || !slot.flags.contains(VarFlags::PRIVATE) =>
                    {
                        visible.insert(name, Some(slot));
                    }
                    ScopeCell::UnsetShadow { .. } => {
                        visible.insert(name, None);
                    }
                    ScopeCell::Slot(_) | ScopeCell::Nameref { .. } | ScopeCell::Tombstone => {}
                }
            }
        }
        visible
    }
}

impl ScopeStack {
    #[inline]
    pub(crate) fn resolve_symbol(&self, name: Symbol) -> Result<(Symbol, LookupHit), StateError> {
        if self.has_private_vars {
            return self.resolve_symbol_slow(name);
        }
        let frames = self.frames.as_slice();
        if frames.len() > 1 {
            let (m_lo, m_hi) = sym_bloom_masks(name);
            let mut idx = frames.len();
            while idx > 1 {
                idx -= 1;
                let frame = &frames[idx];
                if !frame.bloom_may_contain(m_lo, m_hi) {
                    continue;
                }
                if let Some(slot) = frame.find_slot_after_bloom(name)
                    && let Some(res) = self.classify_fast_hit(name, idx, slot)?
                {
                    return Ok(res);
                }
            }
        }
        if let Some(slot) = frames[GLOBAL_FRAME_IDX].find_slot(name)
            && let Some(res) = self.classify_fast_hit(name, GLOBAL_FRAME_IDX, slot)?
        {
            return Ok(res);
        }
        Ok((name, LookupHit::Missing))
    }

    #[inline]
    fn classify_fast_hit(
        &self,
        name: Symbol,
        frame: usize,
        slot: usize,
    ) -> Result<Option<(Symbol, LookupHit)>, StateError> {
        match &self.frames[frame].slots[slot] {
            ScopeCell::Slot(_) => Ok(Some((name, LookupHit::Slot { frame, slot }))),
            ScopeCell::UnsetShadow { .. } => {
                Ok(Some((name, LookupHit::UnsetShadow { frame, slot })))
            }
            ScopeCell::Nameref { .. } => self.resolve_symbol_slow(name).map(Some),
            ScopeCell::Tombstone => Ok(None),
        }
    }

    /// Updates an existing plain scalar slot in place with a single lookup. Returns `Ok(None)`
    /// when stored, or `Ok(Some(val))` when the caller should fall back to [`Self::set_var`].
    pub fn try_set_plain_scalar(
        &mut self,
        name: Symbol,
        val: SmallBytes,
        scope: AssignScope,
        options: &ShellOptions,
    ) -> Result<Option<SmallBytes>, StateError> {
        if options.allexport()
            || !matches!(scope, AssignScope::Default | AssignScope::Global)
            || (options.nul_in_scalar() != NulPolicy::Allow && val.as_bytes().contains(&0))
        {
            return Ok(Some(val));
        }
        let (target, frame_idx, slot_idx) = if scope == AssignScope::Global {
            let Some(idx) = self.frames[GLOBAL_FRAME_IDX].find_slot(name) else {
                return Ok(Some(val));
            };
            (name, GLOBAL_FRAME_IDX, idx)
        } else {
            match self.resolve_symbol(name)? {
                (t, LookupHit::Slot { frame, slot }) => (t, frame, slot),
                _ => return Ok(Some(val)),
            }
        };
        let has_exported_anc =
            frame_idx > GLOBAL_FRAME_IDX && self.has_exported_ancestor(frame_idx, target);
        if has_exported_anc {
            return Ok(Some(val));
        }
        let frame = &mut self.frames[frame_idx];
        if let ScopeCell::Slot(slot) = &mut frame.slots[slot_idx]
            && slot.flags.is_empty()
            && slot.tied_peer.is_none()
            && matches!(slot.value, Some(Value::Scalar(_)))
        {
            if frame.getopts_cursor.is_some() && Some(target) == self.optind_sym {
                frame.getopts_cursor = None;
            }
            slot.value = Some(Value::Scalar(val));
            return Ok(None);
        }
        Ok(Some(val))
    }

    /// Returns `true` when `name` resolves directly to a writable plain scalar slot.
    #[must_use]
    pub fn is_plain_scalar_slot(&self, name: Symbol, allexport: bool) -> bool {
        if allexport || self.has_sub_namerefs || self.has_private_vars {
            return false;
        }
        let Ok((target, LookupHit::Slot { frame, slot })) = self.resolve_symbol(name) else {
            return false;
        };
        if frame > GLOBAL_FRAME_IDX && self.has_exported_ancestor(frame, target) {
            return false;
        }
        matches!(
            &self.frames[frame].slots[slot],
            ScopeCell::Slot(s)
                if s.flags.is_empty()
                    && s.tied_peer.is_none()
                    && matches!(s.value, Some(Value::Scalar(_)))
        )
    }

    /// Pushes a single plain exported scalar into a recycled `TempEnv` frame in one lookup.
    ///
    /// Returns `false` when the caller should fall back to full `TempEnv` assignment evaluation.
    pub fn try_push_simple_temp_env(
        &mut self,
        name: Symbol,
        val: SmallBytes,
        options: &ShellOptions,
    ) -> bool {
        if self.has_sub_namerefs
            || self.has_private_vars
            || (options.nul_in_scalar() != NulPolicy::Allow && val.as_bytes().contains(&0))
        {
            return false;
        }
        match self.resolve_symbol(name) {
            Ok((resolved, _)) if resolved != name => return false,
            Ok((_, LookupHit::Slot { frame, slot })) => {
                if let ScopeCell::Slot(existing) = &self.frames[frame].slots[slot] {
                    if !(existing.flags - VarFlags::EXPORT).is_empty()
                        || existing.tied_peer.is_some()
                    {
                        return false;
                    }
                } else {
                    return false;
                }
            }
            Ok((_, LookupHit::Missing | LookupHit::UnsetShadow { .. })) => {}
            Err(_) => return false,
        }
        self.note_export_sym(name);
        let mut frame = self.take_recycled_frame(ScopeKind::TempEnv);
        frame.push_slot(VarSlot::new(
            name,
            Some(Value::Scalar(val)),
            VarFlags::EXPORT,
        ));
        frame.touched_export = true;
        self.frames.push(frame);
        self.bump_epoch_pub();
        self.invalidate_env_cache();
        true
    }
}

/// Cached sorted `envp` snapshot with deferred O(1) patching for exported `$_`.
#[derive(Clone, Debug)]
pub(crate) struct CachedEnvp {
    pub(crate) epoch: u64,
    pub(crate) entries: Arc<[NulFreeBytes]>,
    pub(crate) underscore_idx: Option<usize>,
    pub(crate) underscore_dirty: bool,
}

impl ScopeStack {
    /// Updates global `$_` without invalidating the cached `envp` snapshot for other exports.
    pub fn set_global_underscore(&mut self, sym: Symbol, val: SmallBytes, options: &ShellOptions) {
        if !val.as_bytes().contains(&0)
            && let Some(idx) = self.frames[GLOBAL_FRAME_IDX].find_slot(sym)
            && let ScopeCell::Slot(ref mut slot) = self.frames[GLOBAL_FRAME_IDX].slots[idx]
            && (slot.flags - VarFlags::EXPORT).is_empty()
            && slot.tied_peer.is_none()
            && matches!(slot.value, Some(Value::Scalar(_)))
        {
            let exported = slot.flags.contains(VarFlags::EXPORT);
            if !exported {
                if !options.allexport() {
                    slot.value = Some(Value::Scalar(val));
                    return;
                }
            } else {
                if matches!(&slot.value, Some(Value::Scalar(cur)) if cur.as_bytes() == val.as_bytes())
                {
                    return;
                }
                slot.value = Some(Value::Scalar(val));
                let shadowed = self.frames[GLOBAL_FRAME_IDX + 1..]
                    .iter()
                    .any(|f| f.find_slot(sym).is_some());
                if !shadowed
                    && let Some(ref mut cache) = self.cached_envp
                    && cache.epoch == self.export_epoch
                    && cache.underscore_idx.is_some()
                {
                    cache.underscore_dirty = true;
                    return;
                }
                self.invalidate_env_cache();
                return;
            }
        }
        let _ = self.set_var(sym, Value::Scalar(val), AssignScope::Global, options);
    }

    /// Returns a cached `Arc<[NulFreeBytes]>` snapshot of all visible exported variables,
    /// patching `$_` in place when only global exported `$_` changed.
    #[must_use]
    pub fn export_env_pairs_cached(&mut self, interner: &Interner) -> Arc<[NulFreeBytes]> {
        if let Some(ref mut cache) = self.cached_envp
            && cache.epoch == self.export_epoch
        {
            if !cache.underscore_dirty {
                return Arc::clone(&cache.entries);
            }
            cache.underscore_dirty = false;
            if let Some(idx) = cache.underscore_idx
                && let Some(sym) = interner.lookup(b"_")
                && !self.frames[GLOBAL_FRAME_IDX + 1..]
                    .iter()
                    .any(|f| f.find_slot(sym).is_some())
                && let Some(slot_idx) = self.frames[GLOBAL_FRAME_IDX].find_slot(sym)
                && let ScopeCell::Slot(slot) = &self.frames[GLOBAL_FRAME_IDX].slots[slot_idx]
                && slot.flags.contains(VarFlags::EXPORT)
                && let Some(Value::Scalar(ref cur_val)) = slot.value
            {
                let raw_b = cur_val.as_bytes();
                let trimmed = match raw_b.iter().position(|&b| b == 0) {
                    Some(pos) => &raw_b[..pos],
                    None => raw_b,
                };
                if cache.entries[idx].as_bytes().strip_prefix(b"_=") == Some(trimmed) {
                    return Arc::clone(&cache.entries);
                }
                if let Some(entries_mut) = Arc::get_mut(&mut cache.entries) {
                    let mut buf = Vec::with_capacity(2 + trimmed.len());
                    buf.extend_from_slice(b"_=");
                    buf.extend_from_slice(trimmed);
                    if let Ok(entry) = NulFreeBytes::new(buf) {
                        entries_mut[idx] = entry;
                        return Arc::clone(&cache.entries);
                    }
                }
            }
        }
        let entries = self.export_env_pairs(interner);
        let underscore_idx = interner.lookup(b"_").and_then(|sym| {
            let shadowed = self.frames[GLOBAL_FRAME_IDX + 1..]
                .iter()
                .any(|f| f.find_slot(sym).is_some());
            (!shadowed)
                .then(|| entries.iter().position(|e| e.as_bytes().starts_with(b"_=")))
                .flatten()
        });
        let built: Arc<[NulFreeBytes]> = Arc::from(entries);
        self.cached_envp = Some(CachedEnvp {
            epoch: self.export_epoch,
            entries: Arc::clone(&built),
            underscore_idx,
            underscore_dirty: false,
        });
        built
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_underscore_patches_cached_envp_in_place() {
        let mut interner = Interner::new();
        let sym_u = interner.intern(b"_");
        let sym_foo = interner.intern(b"FOO");
        let policy = ShellOptions::posix();
        let mut scopes = ScopeStack::new();
        scopes
            .set_var(
                sym_u,
                Value::Scalar(SmallBytes::from("init")),
                AssignScope::Export,
                &policy,
            )
            .unwrap();
        scopes
            .set_var(
                sym_foo,
                Value::Scalar(SmallBytes::from("bar")),
                AssignScope::Export,
                &policy,
            )
            .unwrap();

        let e1 = scopes.export_env_pairs_cached(&interner);
        let epoch0 = scopes.export_epoch();
        let ptr0 = Arc::as_ptr(&e1) as *const ();
        assert!(e1.iter().any(|e| e.as_bytes() == b"_=init"));
        drop(e1);

        // Changing exported `_` keeps epoch and Arc allocation intact while updating `_=`.
        scopes.set_global_underscore(sym_u, SmallBytes::from("/bin/true"), &policy);
        assert_eq!(scopes.export_epoch(), epoch0);
        let e2 = scopes.export_env_pairs_cached(&interner);
        assert_eq!(Arc::as_ptr(&e2) as *const (), ptr0);
        assert!(e2.iter().any(|e| e.as_bytes() == b"_=/bin/true"));
        assert!(e2.iter().any(|e| e.as_bytes() == b"FOO=bar"));
        drop(e2);

        // Writing the identical value is a zero-allocation no-op.
        scopes.set_global_underscore(sym_u, SmallBytes::from("/bin/true"), &policy);
        let e3 = scopes.export_env_pairs_cached(&interner);
        assert_eq!(Arc::as_ptr(&e3) as *const (), ptr0);

        // Holding an old snapshot must prevent in-place mutation of the caller's Arc.
        scopes.set_global_underscore(sym_u, SmallBytes::from("after"), &policy);
        let e4 = scopes.export_env_pairs_cached(&interner);
        assert!(e3.iter().any(|e| e.as_bytes() == b"_=/bin/true"));
        assert!(e4.iter().any(|e| e.as_bytes() == b"_=after"));
        assert_ne!(Arc::as_ptr(&e3) as *const (), Arc::as_ptr(&e4) as *const ());
        drop((e3, e4));

        // Shadowing `_` in an upper frame invalidates instead of patching global `_`.
        let mut frame = ScopeFrame::new(ScopeKind::TempEnv);
        frame.push_slot(VarSlot::new(
            sym_u,
            Some(Value::Scalar(SmallBytes::from("tmp"))),
            VarFlags::EXPORT,
        ));
        scopes.push_frame(frame);
        let e5 = scopes.export_env_pairs_cached(&interner);
        assert!(e5.iter().any(|e| e.as_bytes() == b"_=tmp"));
        let epoch_shadow = scopes.export_epoch();
        scopes.set_global_underscore(sym_u, SmallBytes::from("global2"), &policy);
        assert_ne!(scopes.export_epoch(), epoch_shadow);
        let e6 = scopes.export_env_pairs_cached(&interner);
        assert!(e6.iter().any(|e| e.as_bytes() == b"_=tmp"));
    }

    #[test]
    fn namerefs_survive_adding_and_removing_slots() {
        let [plain, nameref, later] = [Symbol(1), Symbol(2), Symbol(3)];
        let mut frame = ScopeFrame::new(ScopeKind::Global);
        frame.put_slot(VarSlot::new(plain, None, VarFlags::empty()));
        frame.set_non_slot_cell(
            nameref,
            ScopeCell::Nameref {
                name: nameref,
                target: Some(plain),
                subscript: None,
                flags: VarFlags::empty(),
            },
        );
        frame.put_slot(VarSlot::new(later, None, VarFlags::ARRAY));
        frame.remove_slot(plain);

        let mut names: Vec<Symbol> = frame.cells().map(|(name, _)| name).collect();
        names.sort_unstable();
        assert_eq!(names, [nameref, later]);

        // Dropping the acceleration index must preserve every live cell and rebuild identically.
        frame.index = None;
        let mut after_drop: Vec<Symbol> = frame.cells().map(|(name, _)| name).collect();
        after_drop.sort_unstable();
        assert_eq!(after_drop, [nameref, later]);
        assert!(frame.find_slot(plain).is_none());
        assert!(frame.find_slot(nameref).is_some());
        frame.ensure_index();
        assert!(frame.find_slot(plain).is_none());
        assert!(frame.find_slot(nameref).is_some());
    }

    #[test]
    fn export_env_pairs_fast_path_matches_slow_path() {
        let assert_eq_slow = |scopes: &ScopeStack, interner: &Interner| {
            let mut slow = scopes.export_env_pairs_slow(interner);
            if !scopes.bash_exported_funcs.is_empty() {
                scopes.append_exported_bash_funcs(interner, &mut slow);
            }
            slow.sort_unstable();
            assert_eq!(scopes.export_env_pairs(interner), slow);
        };

        // 1. Single global frame (fast path): exported scalar, PATH_SPLIT array, unset value,
        //    non-exported slot, UnsetShadow, and non-exported nameref.
        let mut sh = crate::ShellState::new(osh_core::DialectId::Bash, false);
        let policy = sh.core.options;
        let (exp, path, none, priv_v, gone, nr, func) = (
            sh.intern_str("EXP"),
            sh.intern_str("MYPATH"),
            sh.intern_str("EXP_NONE"),
            sh.intern_str("PRIV"),
            sh.intern_str("GONE"),
            sh.intern_str("NR"),
            sh.intern_str("f"),
        );

        sh.core
            .scopes
            .set_var(
                exp,
                Value::Scalar("v1".into()),
                AssignScope::Export,
                &policy,
            )
            .unwrap();
        sh.core
            .scopes
            .declare_local(
                path,
                Some(Value::DenseArray(vec!["/a".into(), "/b".into()])),
                VarFlags::EXPORT | VarFlags::PATH_SPLIT,
            )
            .unwrap();
        sh.core
            .scopes
            .declare_local(none, None, VarFlags::EXPORT)
            .unwrap();
        sh.core
            .scopes
            .set_var(
                priv_v,
                Value::Scalar("secret".into()),
                AssignScope::Global,
                &policy,
            )
            .unwrap();
        sh.core.scopes.frames[GLOBAL_FRAME_IDX]
            .set_non_slot_cell(gone, ScopeCell::UnsetShadow { name: gone });
        sh.core.scopes.declare_nameref(nr, exp, VarFlags::empty());
        assert_eq!(sh.core.scopes.frames.len(), 1);
        assert_eq_slow(&sh.core.scopes, &sh.core.interner);

        // 2. Local shadow in a function frame (slow path).
        sh.push_function_frame(func, osh_core::DialectId::Bash, Vec::new());
        sh.core
            .scopes
            .declare_local(exp, Some(Value::Scalar("shadow".into())), VarFlags::LOCAL)
            .unwrap();
        assert_eq_slow(&sh.core.scopes, &sh.core.interner);
        let _ = sh.pop_function_frame();
        assert_eq_slow(&sh.core.scopes, &sh.core.interner);

        // 3. Global exported nameref (slow path).
        sh.core.scopes.declare_nameref(nr, exp, VarFlags::EXPORT);
        assert_eq_slow(&sh.core.scopes, &sh.core.interner);
    }

    #[test]
    fn global_dense_index_and_high_symbols() {
        let sc = |x: &str| Value::Scalar(x.into());
        let mut frame = ScopeFrame::new(ScopeKind::Global);
        let (s0, s10, s_hi, s_hi_miss) = (Symbol(0), Symbol(10), Symbol(9000), Symbol(9001));
        for (s, v) in [(s0, "a"), (s10, "b"), (s_hi, "c")] {
            frame.put_slot(VarSlot::new(s, Some(sc(v)), VarFlags::empty()));
        }
        assert_eq!(frame.find_slot(s0), Some(0));
        assert_eq!(frame.find_slot(s10), Some(1));
        assert_eq!(frame.find_slot(Symbol(5)), None);
        assert_eq!(frame.find_slot(Symbol(500)), None);
        assert_eq!(frame.find_slot(s_hi), Some(2));
        assert_eq!(frame.find_slot(s_hi_miss), None);

        frame.remove_slot(s10);
        assert_eq!(frame.find_slot(s10), None);
        frame.put_slot(VarSlot::new(s10, Some(sc("b2")), VarFlags::empty()));
        assert_eq!(frame.find_slot(s10), Some(3));

        frame.index = None;
        assert_eq!(frame.find_slot(s0), Some(0));
        assert_eq!(frame.find_slot(s10), Some(3));
        assert_eq!(frame.find_slot(s_hi), Some(2));
        assert_eq!(frame.find_slot(s_hi_miss), None);
    }

    #[test]
    fn resolve_symbol_six_frames_shadow_nameref_private() {
        let sc = |x: &str| Value::Scalar(x.into());
        let mut scopes = ScopeStack::new();
        let opts = ShellOptions::posix();
        let (glob, mid, top, shad, nr, priv_s) = (
            Symbol(1),
            Symbol(2),
            Symbol(3),
            Symbol(4),
            Symbol(5),
            Symbol(6),
        );
        scopes
            .set_var(glob, sc("g"), AssignScope::Global, &opts)
            .unwrap();
        scopes
            .set_var(shad, sc("sg"), AssignScope::Global, &opts)
            .unwrap();
        for i in 1..=5 {
            let mut f = ScopeFrame::new(ScopeKind::LexicalBlock);
            if i == 2 {
                f.push_slot(VarSlot::new(mid, Some(sc("m")), VarFlags::LOCAL));
                f.set_non_slot_cell(shad, ScopeCell::UnsetShadow { name: shad });
                f.push_slot(VarSlot::new(
                    priv_s,
                    Some(sc("p")),
                    VarFlags::LOCAL | VarFlags::PRIVATE,
                ));
            }
            if i == 5 {
                f.push_slot(VarSlot::new(top, Some(sc("t")), VarFlags::LOCAL));
                f.set_non_slot_cell(
                    nr,
                    ScopeCell::Nameref {
                        name: nr,
                        target: Some(glob),
                        subscript: None,
                        flags: VarFlags::empty(),
                    },
                );
            }
            scopes.push_frame(f);
        }
        let val = |s| scopes.get(s).and_then(|slot| slot.value.clone());
        assert_eq!(val(top), Some(sc("t")));
        assert_eq!(val(mid), Some(sc("m")));
        assert_eq!(val(glob), Some(sc("g")));
        assert!(scopes.get(shad).is_none());
        assert_eq!(val(nr), Some(sc("g")));
        assert_eq!(scopes.resolve_symbol(nr).unwrap().0, glob);
        scopes.has_private_vars = true;
        assert!(scopes.get(priv_s).is_none());
    }
}

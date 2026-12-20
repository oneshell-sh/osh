use std::sync::Arc;

use osh_core::{
    DialectId, Interner, NulFreeBytes, NulPolicy, ScopeLookupMode, SemanticsPolicy, SmallBytes,
    Symbol,
};
use osh_hir::AssignScope;
use rustc_hash::FxHashMap;

use crate::number_format::format_exported_slot;
use crate::scope::{
    GLOBAL_FRAME_IDX, ScopeCell, ScopeFrame, ScopeKind, ScopeStack, StateError, VarSlot,
};
use crate::value::{
    Value, VarFlags, dedup_small_bytes_in_place, join_small_bytes, split_small_bytes,
};

/// Result of attempting to mutate an existing variable slot in place without cloning its [`Value`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum InPlaceOutcome {
    /// The existing target slot's value was mutated in place and all scope invariants
    /// (`READONLY`, scope flags, `UNIQUE`, `tied_peer`, export invalidation) were enforced.
    Mutated,
    /// No existing `ScopeCell::Slot` with a compatible `Some(Value)` was found in the assignment
    /// target frame (for example, unset variable, `UnsetShadow`, numeric coercion, or
    /// `AssignScope::Local` shadowing an outer frame); caller should fall back to
    /// [`ScopeStack::set_var`].
    Fallback,
}

impl ScopeStack {
    /// Pure zero-mutation preflight verifying that assigning to `name` in `scope` is permitted
    /// (follows nameref chains and rejects `READONLY` targets and nameref cycles without mutating
    /// any slot or scope epoch). Returns the resolved existing slot, if any.
    pub fn check_writable(
        &self,
        name: Symbol,
        scope: AssignScope,
        mode: ScopeLookupMode,
    ) -> Result<Option<&VarSlot>, StateError> {
        let (target_name, target_frame, existing_slot) =
            self.locate_assign_target(name, scope, mode)?;
        if let Some(idx) = existing_slot
            && let ScopeCell::Slot(slot) = &self.frames[target_frame].slots[idx]
        {
            if slot.flags.contains(VarFlags::READONLY) {
                return Err(StateError::ReadonlyVariable { name: target_name });
            }
            return Ok(Some(slot));
        }
        Ok(None)
    }

    /// Maximum number of recycled frame slot buffers retained in [`ScopeStack::frame_storage_pool`].
    const MAX_FRAME_POOL: usize = 16;

    /// Builds a [`ScopeFrame`] reusing a pooled slot buffer when available.
    #[must_use]
    pub fn take_recycled_frame(&mut self, kind: ScopeKind) -> ScopeFrame {
        if let Some((slots, index)) = self.frame_storage_pool.pop() {
            ScopeFrame {
                kind,
                slots,
                index,
                touched_export: false,
                getopts_cursor: None,
            }
        } else {
            ScopeFrame::new(kind)
        }
    }

    /// Returns the index of the innermost frame owning a binding for `optind_sym`, or `0`.
    #[must_use]
    pub fn optind_owner_frame(&self, optind_sym: Symbol) -> usize {
        for (idx, frame) in self.frames.iter().enumerate().rev() {
            if let Some(slot_idx) = frame.find_slot(optind_sym)
                && matches!(frame.slots[slot_idx], ScopeCell::Slot(_))
            {
                return idx;
            }
        }
        GLOBAL_FRAME_IDX
    }

    /// Reads the `getopts` cursor `(optind, char_offset)` associated with the active `OPTIND`.
    #[must_use]
    pub fn getopts_cursor_for(&self, optind_sym: Symbol) -> Option<(usize, usize)> {
        self.frames[self.optind_owner_frame(optind_sym)].getopts_cursor
    }

    /// Updates the `getopts` cursor associated with the active `OPTIND` owner frame.
    pub fn set_getopts_cursor_for(&mut self, optind_sym: Symbol, cursor: Option<(usize, usize)>) {
        self.optind_sym = Some(optind_sym);
        let owner = self.optind_owner_frame(optind_sym);
        self.frames[owner].getopts_cursor = cursor;
    }

    /// Returns a popped frame's slot buffers to the reuse pool, preserving heap capacities.
    pub fn recycle_frame(&mut self, frame: ScopeFrame) {
        self.recycle_frame_storage(frame.slots, frame.index);
    }

    pub(crate) fn recycle_frame_storage(
        &mut self,
        mut slots: Vec<ScopeCell>,
        mut index: Option<FxHashMap<Symbol, u32>>,
    ) {
        if self.frame_storage_pool.len() >= Self::MAX_FRAME_POOL
            || (slots.capacity() == 0 && index.is_none())
        {
            return;
        }
        slots.clear();
        if let Some(ref mut map) = index {
            map.clear();
        }
        self.frame_storage_pool.push((slots, index));
    }

    pub(crate) fn mark_export_change(&mut self, frame_idx: usize) {
        self.frames[frame_idx].touched_export = true;
        self.invalidate_env_cache();
    }

    pub(crate) fn has_exported_ancestor(&self, frame_idx: usize, name: Symbol) -> bool {
        for frame in &self.frames[..frame_idx] {
            if let Some(idx) = frame.find_slot(name)
                && matches!(
                    frame.slots[idx],
                    ScopeCell::Slot(ref s) if s.flags.contains(VarFlags::EXPORT)
                )
            {
                return true;
            }
        }
        false
    }

    /// Pre-sizes the global scope frame and its hash index for a bulk environment import.
    pub(crate) fn reserve_global_env(&mut self, expected_len: usize) {
        let frame = &mut self.frames[GLOBAL_FRAME_IDX];
        frame.slots.reserve(expected_len);
        if expected_len > 8 && frame.index.is_none() {
            let mut map =
                FxHashMap::with_capacity_and_hasher(expected_len + 16, Default::default());
            for (idx, cell) in frame.slots.iter().enumerate() {
                if let ScopeCell::Slot(slot) = cell {
                    let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
                    map.insert(slot.name, idx_u32);
                }
            }
            frame.index = Some(map);
        } else if let Some(ref mut map) = frame.index {
            map.reserve(expected_len);
        }
    }

    /// Inserts one exported global variable during bulk startup seeding without per-var epoch bumps.
    #[inline]
    pub(crate) fn seed_global_env_raw(&mut self, name: Symbol, val: SmallBytes) {
        let frame = &mut self.frames[GLOBAL_FRAME_IDX];
        let slot = VarSlot::new(name, Some(Value::Scalar(val)), VarFlags::EXPORT);
        if let Some(ref mut map) = frame.index {
            if let Some(&existing) = map.get(&name) {
                frame.slots[existing as usize] = ScopeCell::Slot(slot);
            } else {
                let idx = frame.slots.len();
                let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
                frame.slots.push(ScopeCell::Slot(slot));
                map.insert(name, idx_u32);
            }
        } else if let Some(idx) = frame.find_slot(name) {
            frame.slots[idx] = ScopeCell::Slot(slot);
        } else {
            frame.slots.push(ScopeCell::Slot(slot));
        }
    }

    /// Takes the array out of a slot whose first element a scalar assignment writes.
    ///
    /// Where arrays count from zero, `a=x` means `a[0]=x` for an existing array `a`. Only Bash
    /// extends that to associative arrays, through the key `0`.
    pub(crate) fn take_array_for_scalar(
        &mut self,
        frame: usize,
        slot: usize,
        dialect: DialectId,
    ) -> Option<Value> {
        let ScopeCell::Slot(slot) = &mut self.frames[frame].slots[slot] else {
            return None;
        };
        let keeps_assoc = dialect != DialectId::Zsh;
        match &slot.value {
            Some(v) if v.is_indexed_array() => slot.value.take(),
            Some(Value::AssocArray(_)) if keeps_assoc => slot.value.take(),
            None if keeps_assoc && slot.flags.contains(VarFlags::ASSOC) => {
                Some(Value::AssocArray(Box::default()))
            }
            None if slot.flags.contains(VarFlags::ARRAY) => Some(if dialect == DialectId::Zsh {
                Value::DenseArray(Vec::new())
            } else {
                Value::SparseArray(Box::default())
            }),
            _ => None,
        }
    }

    /// Finalizes a bulk environment seed with a single epoch + export-cache bump.
    pub(crate) fn finish_bulk_env_seed(&mut self) {
        self.bump_epoch_pub();
        self.mark_export_change(GLOBAL_FRAME_IDX);
    }

    /// Mutates an existing variable's [`Value`] in place in its assignment target frame without
    /// cloning the container (`DenseArray`, `SparseArray`, `AssocArray`).
    ///
    /// Enforces `READONLY` (including tied peers), scope flags, `allexport`, `UNIQUE`,
    /// `tied_peer` synchronization, and export cache invalidation identically to
    /// [`Self::set_var`].
    ///
    /// Returns [`InPlaceOutcome::Fallback`] without mutating the slot when the target frame has
    /// no initialized `Slot`, when a scalar has the `INTEGER` or `FLOAT` attribute, or when
    /// `mutate` returns `false`. Callers are responsible for honoring `policy.nul_in_scalar` on
    /// any newly inserted bytes so existing container elements are not rescanned.
    pub fn mutate_var_in_place<F>(
        &mut self,
        name: Symbol,
        scope: AssignScope,
        policy: &SemanticsPolicy,
        mutate: F,
    ) -> Result<InPlaceOutcome, StateError>
    where
        F: FnOnce(&mut Value) -> bool,
    {
        let mode = policy.scope_mode;
        let (target_name, target_frame, Some(idx)) =
            self.locate_assign_target(name, scope, mode)?
        else {
            return Ok(InPlaceOutcome::Fallback);
        };
        let (old_flags, tied_peer, is_array) = match &self.frames[target_frame].slots[idx] {
            ScopeCell::Slot(slot) if let Some(val) = &slot.value => {
                (slot.flags, slot.tied_peer, val.is_array())
            }
            _ => return Ok(InPlaceOutcome::Fallback),
        };
        if old_flags.contains(VarFlags::READONLY) {
            return Err(StateError::ReadonlyVariable { name: target_name });
        }
        if let Some((peer_sym, _)) = tied_peer
            && self.is_readonly_in_scope(peer_sym, target_frame, mode)
        {
            return Err(StateError::ReadonlyVariable { name: peer_sym });
        }

        let mut new_flags = old_flags;
        apply_scope_flags(&mut new_flags, scope, target_frame);
        if self.allexport {
            new_flags |= VarFlags::EXPORT;
        }
        if !is_array && new_flags.intersects(VarFlags::INTEGER | VarFlags::FLOAT) {
            return Ok(InPlaceOutcome::Fallback);
        }

        let mutated = {
            let ScopeCell::Slot(ref mut slot) = self.frames[target_frame].slots[idx] else {
                return Ok(InPlaceOutcome::Fallback);
            };
            let Some(ref mut val) = slot.value else {
                return Ok(InPlaceOutcome::Fallback);
            };
            if !mutate(val) {
                return Ok(InPlaceOutcome::Fallback);
            }
            if matches!(val, Value::Scalar(_) | Value::Integer(_) | Value::Float(_))
                && scope != AssignScope::Array
            {
                new_flags.remove(VarFlags::ARRAY | VarFlags::ASSOC);
            }
            if scope == AssignScope::Array && !val.is_array() {
                *val = Value::DenseArray(vec![val.to_scalar_bytes(b' ')]);
            }
            if new_flags.contains(VarFlags::UNIQUE) {
                val.apply_unique();
            }
            slot.flags = new_flags;
            true
        };
        if !mutated {
            return Ok(InPlaceOutcome::Fallback);
        }
        if new_flags.contains(VarFlags::PRIVATE) {
            self.has_private_vars = true;
        }
        if new_flags.contains(VarFlags::EXPORT)
            || old_flags.contains(VarFlags::EXPORT)
            || (target_frame > GLOBAL_FRAME_IDX
                && self.has_exported_ancestor(target_frame, target_name))
        {
            self.mark_export_change(target_frame);
        }

        if let Some((peer_sym, sep)) = tied_peer {
            let peer_unique = self
                .find_peer_flags(peer_sym, target_frame, mode)
                .is_some_and(|f| f.contains(VarFlags::UNIQUE));
            let dedup = new_flags.contains(VarFlags::UNIQUE) || peer_unique;
            let primary_is_scalar = new_flags.contains(VarFlags::PATH_SPLIT);
            let peer_val = {
                let ScopeCell::Slot(ref mut slot) = self.frames[target_frame].slots[idx] else {
                    return Ok(InPlaceOutcome::Mutated);
                };
                let Some(ref mut val) = slot.value else {
                    return Ok(InPlaceOutcome::Mutated);
                };
                if primary_is_scalar {
                    let raw = val.to_scalar_bytes(sep);
                    let mut elems = split_small_bytes(raw.as_bytes(), sep);
                    if dedup {
                        dedup_small_bytes_in_place(&mut elems);
                    }
                    *val = Value::Scalar(join_small_bytes(elems.iter(), sep));
                    Value::DenseArray(elems)
                } else {
                    if !matches!(val, Value::DenseArray(_)) {
                        *val = Value::DenseArray(val.as_slice_elements());
                    }
                    if dedup {
                        val.apply_unique();
                    }
                    Value::Scalar(val.to_scalar_bytes(sep))
                }
            };
            self.sync_tied_peer(target_frame, peer_sym, peer_val, target_name, sep, mode);
        }

        Ok(InPlaceOutcome::Mutated)
    }

    /// Ties a scalar variable and an array variable with separator `sep` (`typeset -T`).
    ///
    /// Synchronizes their initial values immediately if either side is already populated.
    pub fn tie_vars(
        &mut self,
        scalar: Symbol,
        array: Symbol,
        sep: u8,
        local: bool,
    ) -> Result<(), StateError> {
        if scalar == array {
            return Err(StateError::InvalidTiedPair { scalar, array });
        }
        let frame_idx = if local {
            self.local_target_frame_idx()
        } else {
            GLOBAL_FRAME_IDX
        };

        let scalar_slot = self.frames[frame_idx].find_slot(scalar);
        let array_slot = self.frames[frame_idx].find_slot(array);

        let scalar_existing = scalar_slot.and_then(|i| match &self.frames[frame_idx].slots[i] {
            ScopeCell::Slot(s) => Some(s.clone()),
            _ => None,
        });
        let array_existing = array_slot.and_then(|i| match &self.frames[frame_idx].slots[i] {
            ScopeCell::Slot(s) => Some(s.clone()),
            _ => None,
        });

        if scalar_existing
            .as_ref()
            .is_some_and(|s| s.flags.contains(VarFlags::READONLY))
        {
            return Err(StateError::ReadonlyVariable { name: scalar });
        }
        if array_existing
            .as_ref()
            .is_some_and(|s| s.flags.contains(VarFlags::READONLY))
        {
            return Err(StateError::ReadonlyVariable { name: array });
        }

        let mut scalar_flags = scalar_existing
            .as_ref()
            .map_or(VarFlags::empty(), |s| s.flags)
            | VarFlags::PATH_SPLIT;
        let mut array_flags = array_existing
            .as_ref()
            .map_or(VarFlags::empty(), |s| s.flags)
            | VarFlags::ARRAY;
        if frame_idx > GLOBAL_FRAME_IDX {
            scalar_flags |= VarFlags::LOCAL;
            array_flags |= VarFlags::LOCAL;
        }
        let dedup =
            scalar_flags.contains(VarFlags::UNIQUE) || array_flags.contains(VarFlags::UNIQUE);
        let already_tied = scalar_existing
            .as_ref()
            .is_some_and(|s| s.tied_peer.is_some_and(|(p, _)| p == array));

        let scalar_existing_val = scalar_existing.and_then(|s| s.value);
        let array_existing_val = array_existing.and_then(|s| s.value);
        let (scalar_val, array_val) = if already_tied && let Some(val) = array_existing_val {
            let joined = val.to_scalar_bytes(sep);
            let (s, a) = split_tied_pair(Value::Scalar(joined), sep, true, dedup);
            (Some(s), Some(a))
        } else if let Some(val) = scalar_existing_val {
            let (s, a) = split_tied_pair(val, sep, true, dedup);
            (Some(s), Some(a))
        } else if let Some(val) = array_existing_val {
            let (a, s) = split_tied_pair(val, sep, false, dedup);
            (Some(s), Some(a))
        } else {
            (None, None)
        };

        self.write_slot_in_frame(
            frame_idx,
            scalar_slot,
            VarSlot {
                name: scalar,
                value: scalar_val,
                flags: scalar_flags,
                tied_peer: Some((array, sep)),
                justify_width: 0,
            },
        );
        self.write_slot_in_frame(
            frame_idx,
            array_slot,
            VarSlot {
                name: array,
                value: array_val,
                flags: array_flags,
                tied_peer: Some((scalar, sep)),
                justify_width: 0,
            },
        );
        Ok(())
    }

    /// Returns a cached `Arc<[NulFreeBytes]>` snapshot of all visible exported variables,
    /// rebuilding only when [`Self::export_epoch`] advances.
    #[must_use]
    pub fn export_env_pairs_cached(&mut self, interner: &Interner) -> Arc<[NulFreeBytes]> {
        if let Some((epoch, ref cached)) = self.cached_envp
            && epoch == self.export_epoch
        {
            return Arc::clone(cached);
        }
        let built: Arc<[NulFreeBytes]> = Arc::from(self.export_env_pairs(interner));
        self.cached_envp = Some((self.export_epoch, Arc::clone(&built)));
        built
    }

    /// Formats all currently visible exported variables as `KEY=VALUE` [`NulFreeBytes`]
    /// pairs suitable for `SpawnSpec::envp`, sorted deterministically.
    ///
    /// Variables carrying [`VarFlags::PATH_SPLIT`] join array values with their tied
    /// separator (default `:`). Embedded NUL bytes in values are truncated at the first NUL
    /// to match POSIX `execve` C-string semantics.
    #[must_use]
    pub fn export_env_pairs(&self, interner: &Interner) -> Vec<NulFreeBytes> {
        let mut envp =
            if self.frames.len() == GLOBAL_FRAME_IDX + 1 && self.frames[0].slots.is_empty() {
                let global_slots = &self.frames[GLOBAL_FRAME_IDX].slots;
                let mut out = Vec::with_capacity(global_slots.len());
                for cell in global_slots {
                    if let ScopeCell::Slot(slot) = cell
                        && slot.flags.contains(VarFlags::EXPORT)
                        && let Some(entry) = format_exported_slot(slot, interner)
                    {
                        out.push(entry);
                    }
                }
                out
            } else {
                let mut visible: FxHashMap<Symbol, Option<&VarSlot>> = FxHashMap::default();
                for frame in &self.frames {
                    if let Some(ref index) = frame.index {
                        for (&sym, &slot_idx) in index {
                            match &frame.slots[slot_idx as usize] {
                                ScopeCell::Slot(slot) if slot.flags.contains(VarFlags::EXPORT) => {
                                    visible.insert(sym, Some(slot));
                                }
                                ScopeCell::Slot(_) | ScopeCell::UnsetShadow => {
                                    visible.insert(sym, None);
                                }
                                ScopeCell::Nameref { .. } => {}
                            }
                        }
                    } else {
                        for cell in &frame.slots {
                            if let ScopeCell::Slot(slot) = cell {
                                if slot.flags.contains(VarFlags::EXPORT) {
                                    visible.insert(slot.name, Some(slot));
                                } else {
                                    visible.insert(slot.name, None);
                                }
                            }
                        }
                    }
                }
                let mut out = Vec::with_capacity(visible.len());
                for slot in visible.into_values().flatten() {
                    if let Some(entry) = format_exported_slot(slot, interner) {
                        out.push(entry);
                    }
                }
                out
            };
        envp.sort_unstable();
        envp
    }

    pub(crate) fn sync_tied_peer(
        &mut self,
        preferred_frame: usize,
        peer_sym: Symbol,
        peer_val: Value,
        primary_sym: Symbol,
        sep: u8,
        mode: ScopeLookupMode,
    ) {
        let peer_loc = self.frames[preferred_frame]
            .find_slot(peer_sym)
            .map(|slot| (preferred_frame, slot))
            .or_else(|| self.find_cell_in_visible_frames(peer_sym, mode));
        match peer_loc {
            Some((frame_idx, slot_idx)) => {
                let (flags, tied_peer, justify_width) =
                    match &self.frames[frame_idx].slots[slot_idx] {
                        ScopeCell::Slot(existing) => {
                            (existing.flags, existing.tied_peer, existing.justify_width)
                        }
                        _ => (VarFlags::empty(), Some((primary_sym, sep)), 0),
                    };
                self.write_slot_in_frame(
                    frame_idx,
                    Some(slot_idx),
                    VarSlot {
                        name: peer_sym,
                        value: Some(peer_val),
                        flags,
                        tied_peer: tied_peer.or(Some((primary_sym, sep))),
                        justify_width,
                    },
                );
            }
            None => {
                let flags = if preferred_frame > GLOBAL_FRAME_IDX {
                    VarFlags::LOCAL
                } else {
                    VarFlags::empty()
                };
                self.write_slot_in_frame(
                    preferred_frame,
                    None,
                    VarSlot {
                        name: peer_sym,
                        value: Some(peer_val),
                        flags,
                        tied_peer: Some((primary_sym, sep)),
                        justify_width: 0,
                    },
                );
            }
        }
    }

    /// Resolves the innermost visible frame and slot index for `name`, enforcing
    /// `VarFlags::PRIVATE` frame-depth visibility and `ScopeLookupMode::Lexical` barriers.
    pub(crate) fn find_cell_in_visible_frames(
        &self,
        name: Symbol,
        mode: ScopeLookupMode,
    ) -> Option<(usize, usize)> {
        let active_local_frame = if self.has_private_vars {
            self.local_target_frame_idx()
        } else {
            usize::MAX
        };
        let mut idx = self.frames.len();
        while idx > 0 {
            idx -= 1;
            let frame = &self.frames[idx];
            if let Some(slot) = frame.find_slot(name)
                && (!self.has_private_vars
                    || idx == active_local_frame
                    || !matches!(
                        &frame.slots[slot],
                        ScopeCell::Slot(s) if s.flags.contains(VarFlags::PRIVATE)
                    ))
            {
                return Some((idx, slot));
            }
            if mode == ScopeLookupMode::Lexical
                && matches!(
                    frame.kind,
                    ScopeKind::Function {
                        lexical_barrier: true,
                        ..
                    }
                )
                && idx > GLOBAL_FRAME_IDX
            {
                idx = GLOBAL_FRAME_IDX + 1;
            }
        }
        None
    }

    pub(super) fn env_prefix_target_frame_idx(&self) -> usize {
        for (idx, frame) in self.frames.iter().enumerate().rev() {
            if matches!(frame.kind, ScopeKind::TempEnv) {
                return idx;
            }
        }
        self.frames.len().saturating_sub(1)
    }

    pub(crate) fn is_readonly_in_scope(
        &self,
        sym: Symbol,
        preferred_frame: usize,
        mode: ScopeLookupMode,
    ) -> bool {
        self.find_peer_flags(sym, preferred_frame, mode)
            .is_some_and(|f| f.contains(VarFlags::READONLY))
    }

    /// Seeds a special exported integer global (e.g. `SHLVL`) whose flags survive `unset`.
    pub(crate) fn seed_global_special_int(&mut self, name: Symbol, val: i64) {
        let frame = &mut self.frames[GLOBAL_FRAME_IDX];
        let existing = frame.find_slot(name);
        let flags = VarFlags::EXPORT | VarFlags::INTEGER | VarFlags::SPECIAL;
        let slot = VarSlot::new(name, Some(Value::Integer(val)), flags);
        match existing {
            Some(idx) => frame.slots[idx] = ScopeCell::Slot(slot),
            None => {
                frame.push_slot(slot);
            }
        }
        self.mark_export_change(GLOBAL_FRAME_IDX);
    }

    /// Clears a slot on `unset_var`, preserving special exported global flags (e.g. `SHLVL`).
    pub(crate) fn clear_unset_cell(&mut self, frame: usize, slot: usize) {
        if frame == GLOBAL_FRAME_IDX
            && let ScopeCell::Slot(ref mut var_slot) = self.frames[frame].slots[slot]
            && var_slot
                .flags
                .contains(VarFlags::SPECIAL | VarFlags::EXPORT)
        {
            var_slot.value = None;
            return;
        }
        self.frames[frame].slots[slot] = ScopeCell::UnsetShadow;
    }

    pub(super) fn find_peer_flags(
        &self,
        sym: Symbol,
        preferred_frame: usize,
        mode: ScopeLookupMode,
    ) -> Option<VarFlags> {
        if let Some(slot_idx) = self.frames[preferred_frame].find_slot(sym)
            && let ScopeCell::Slot(slot) = &self.frames[preferred_frame].slots[slot_idx]
        {
            return Some(slot.flags);
        }
        self.get(sym, mode).map(|slot| slot.flags)
    }
}

/// Computes `(primary_val, peer_val)` for a tied scalar/array pair with separator `sep`.
pub(crate) fn split_tied_pair(
    val: Value,
    sep: u8,
    primary_is_scalar: bool,
    dedup: bool,
) -> (Value, Value) {
    let mut elems = if primary_is_scalar {
        let raw = val.to_scalar_bytes(sep);
        split_small_bytes(raw.as_bytes(), sep)
    } else {
        val.as_slice_elements()
    };
    if dedup {
        dedup_small_bytes_in_place(&mut elems);
    }
    let joined = join_small_bytes(elems.iter(), sep);
    if primary_is_scalar {
        (Value::Scalar(joined), Value::DenseArray(elems))
    } else {
        (Value::DenseArray(elems), Value::Scalar(joined))
    }
}

pub(crate) fn apply_scope_flags(flags: &mut VarFlags, scope: AssignScope, target_frame: usize) {
    match scope {
        AssignScope::Default | AssignScope::Global | AssignScope::Array | AssignScope::Assoc => {}
        AssignScope::EnvPrefix | AssignScope::Export => *flags |= VarFlags::EXPORT,
        AssignScope::Local => {
            if target_frame > GLOBAL_FRAME_IDX {
                *flags |= VarFlags::LOCAL;
            }
        }
        AssignScope::Readonly => *flags |= VarFlags::READONLY,
        AssignScope::Integer => {
            flags.remove(VarFlags::FLOAT);
            *flags |= VarFlags::INTEGER;
        }
        AssignScope::Float => {
            flags.remove(VarFlags::INTEGER);
            *flags |= VarFlags::FLOAT;
        }
    }
}

pub(crate) fn prepare_value(
    val: Value,
    scope: AssignScope,
    flags: VarFlags,
    nul_policy: NulPolicy,
) -> Value {
    let val = if nul_policy == NulPolicy::StripSilent {
        val.strip_nuls()
    } else {
        val
    };
    // The elements of an array have been converted one by one.
    let mut val = if val.is_array() {
        val
    } else if flags.contains(VarFlags::INTEGER) {
        Value::Integer(val.to_int())
    } else if flags.contains(VarFlags::FLOAT) {
        Value::Float(val.to_float())
    } else if scope == AssignScope::Array {
        Value::DenseArray(vec![val.to_scalar_bytes(b' ')])
    } else {
        val
    };
    if flags.contains(VarFlags::UNIQUE) {
        val.apply_unique();
    }
    val
}

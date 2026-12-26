//! Nameref inspection, subscripted nameref chain resolution, and Bash dynamic-scope `unset`.

use osh_core::{Interner, NulFreeBytes, SmallBytes, Symbol};
use rustc_hash::FxHashMap;

use crate::number_format::format_exported_slot;
use crate::scope::{
    GLOBAL_FRAME_IDX, LookupHit, MAX_NAMEREF_HOPS, ScopeCell, ScopeKind, ScopeStack, StateError,
    VarSlot,
};
use crate::value::VarFlags;

/// Lookup metadata returned by [`ScopeStack::lookup_nameref_cell`].
pub type NamerefCellInfo<'a> = (
    usize,
    usize,
    Option<Symbol>,
    Option<&'a SmallBytes>,
    VarFlags,
);

impl ScopeStack {
    /// Declares an uninitialized nameref (`declare -n name`) in the active local frame (or
    /// global frame when `global` is `true`).
    pub fn declare_nameref_empty(&mut self, name: Symbol, flags: VarFlags, global: bool) {
        let frame_idx = if global {
            GLOBAL_FRAME_IDX
        } else {
            self.local_target_frame_idx()
        };
        self.declare_nameref_opt_in_frame(frame_idx, name, None, None, flags);
    }

    /// Declares a nameref (`declare -n name=target` or `declare -n name='arr[idx]'`) in the
    /// active local frame.
    pub fn declare_nameref_sub(
        &mut self,
        name: Symbol,
        target: Symbol,
        subscript: Option<SmallBytes>,
        flags: VarFlags,
    ) {
        let frame_idx = self.local_target_frame_idx();
        self.declare_nameref_opt_in_frame(frame_idx, name, Some(target), subscript, flags);
    }

    /// Declares or updates a nameref in the specified scope frame.
    pub fn declare_nameref_in_frame(
        &mut self,
        frame_idx: usize,
        name: Symbol,
        target: Symbol,
        subscript: Option<SmallBytes>,
        flags: VarFlags,
    ) {
        self.declare_nameref_opt_in_frame(frame_idx, name, Some(target), subscript, flags);
    }

    /// Declares or updates a nameref (with optional target) in the specified scope frame.
    pub fn declare_nameref_opt_in_frame(
        &mut self,
        frame_idx: usize,
        name: Symbol,
        target: Option<Symbol>,
        subscript: Option<SmallBytes>,
        flags: VarFlags,
    ) {
        self.note_export_sym(name);
        if subscript.is_some() {
            self.has_sub_namerefs = true;
        }
        self.frames[frame_idx].set_non_slot_cell(
            name,
            ScopeCell::Nameref {
                name,
                target,
                subscript,
                flags,
            },
        );
        self.bump_epoch_pub();
        self.mark_export_change(frame_idx);
    }

    /// Returns `(frame, slot, target, subscript, flags)` if `name` resolves directly to a
    /// [`ScopeCell::Nameref`] in visible frames.
    #[must_use]
    pub fn lookup_nameref_cell(&self, name: Symbol) -> Option<NamerefCellInfo<'_>> {
        let (frame, slot) = self.find_cell_in_visible_frames(name)?;
        match &self.frames[frame].slots[slot] {
            ScopeCell::Nameref {
                target,
                subscript,
                flags,
                ..
            } => Some((frame, slot, *target, subscript.as_ref(), *flags)),
            _ => None,
        }
    }

    /// Returns `(slot, target, subscript, flags)` if `name` is directly a nameref in `frame_idx`.
    #[must_use]
    pub fn lookup_nameref_in_frame(
        &self,
        frame_idx: usize,
        name: Symbol,
    ) -> Option<(usize, Option<Symbol>, Option<&SmallBytes>, VarFlags)> {
        let slot = self.frames[frame_idx].find_slot(name)?;
        match &self.frames[frame_idx].slots[slot] {
            ScopeCell::Nameref {
                target,
                subscript,
                flags,
                ..
            } => Some((slot, *target, subscript.as_ref(), *flags)),
            _ => None,
        }
    }

    /// Updates the `flags` (and/or `target`/`subscript`) of an existing nameref cell in place.
    pub fn update_nameref_cell(
        &mut self,
        frame_idx: usize,
        name: Symbol,
        new_target: Option<(Symbol, Option<SmallBytes>)>,
        add_flags: VarFlags,
        rem_flags: VarFlags,
    ) {
        let Some(slot_idx) = self.frames[frame_idx].find_slot(name) else {
            return;
        };
        self.note_export_sym(name);
        if let ScopeCell::Nameref {
            ref mut target,
            ref mut subscript,
            ref mut flags,
            ..
        } = self.frames[frame_idx].slots[slot_idx]
        {
            if let Some((nt, nsub)) = new_target {
                if nsub.is_some() {
                    self.has_sub_namerefs = true;
                }
                *target = Some(nt);
                *subscript = nsub;
            }
            *flags = (*flags | add_flags).difference(rem_flags);
        }
        self.bump_epoch_pub();
        self.mark_export_change(frame_idx);
    }

    /// Converts a [`ScopeCell::Nameref`] at `(frame_idx, name)` back to a plain [`VarSlot`]
    /// (`declare +n`), preserving its target string as scalar value unless `clear_val` is set.
    pub fn remove_nameref_attr(
        &mut self,
        frame_idx: usize,
        name: Symbol,
        scalar_val: Option<SmallBytes>,
        add_flags: VarFlags,
        rem_flags: VarFlags,
    ) {
        let Some(slot_idx) = self.frames[frame_idx].find_slot(name) else {
            return;
        };
        let old_flags = match &self.frames[frame_idx].slots[slot_idx] {
            ScopeCell::Nameref { flags, .. } => *flags,
            _ => return,
        };
        self.note_export_sym(name);
        let new_flags = (old_flags | add_flags).difference(rem_flags);
        let value = scalar_val.map(crate::value::Value::Scalar);
        self.frames[frame_idx].slots[slot_idx] =
            ScopeCell::Slot(VarSlot::new(name, value, new_flags));
        self.bump_epoch_pub();
        self.mark_export_change(frame_idx);
    }

    /// Follows any plain nameref chain starting at `name` for Bash `declare`/`readonly`/`export`,
    /// returning the final target symbol and whether the chain ended at an uninitialized nameref.
    pub fn resolve_nameref_for_declare(
        &self,
        name: Symbol,
        local_only: bool,
        mkglobal: bool,
    ) -> Result<(Symbol, Option<SmallBytes>, bool, Option<usize>), StateError> {
        let mut current = name;
        let mut last_frame = None;
        for hops in 0..=MAX_NAMEREF_HOPS {
            let cell = if mkglobal && hops == 0 {
                self.frames[GLOBAL_FRAME_IDX]
                    .find_slot(current)
                    .map(|si| (GLOBAL_FRAME_IDX, si))
            } else if local_only && hops == 0 {
                let lf = self.local_target_frame_idx();
                self.frames[lf].find_slot(current).map(|si| (lf, si))
            } else {
                self.find_cell_in_visible_frames(current)
            };
            let Some((frame, slot)) = cell else {
                return Ok((current, None, false, last_frame));
            };
            match &self.frames[frame].slots[slot] {
                ScopeCell::Nameref {
                    target, subscript, ..
                } => {
                    let Some(target) = *target else {
                        return Ok((current, None, true, Some(frame)));
                    };
                    if let Some(sub) = subscript {
                        return Ok((target, Some(sub.clone()), false, Some(frame)));
                    }
                    if hops == MAX_NAMEREF_HOPS {
                        return Err(StateError::NamerefCycle { name, hops });
                    }
                    current = target;
                    last_frame = Some(frame);
                }
                ScopeCell::Slot(_) | ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone => {
                    return Ok((current, None, false, Some(frame)));
                }
            }
        }
        Err(StateError::NamerefCycle {
            name,
            hops: MAX_NAMEREF_HOPS,
        })
    }

    /// Returns the immediate nameref target, optional subscript, and flags if `name` resolves
    /// directly to a [`ScopeCell::Nameref`] in visible frames (used by `[[ -R r ]]`, `${!r}`,
    /// and `declare -p r`).
    #[must_use]
    pub fn lookup_nameref_direct(
        &self,
        name: Symbol,
    ) -> Option<(Option<Symbol>, Option<&SmallBytes>, VarFlags)> {
        let (frame, slot) = self.find_cell_in_visible_frames(name)?;
        match &self.frames[frame].slots[slot] {
            ScopeCell::Nameref {
                target,
                subscript,
                flags,
                ..
            } => Some((*target, subscript.as_ref(), *flags)),
            _ => None,
        }
    }

    /// Follows any nameref chain starting at `name` and returns `Some((target_sym, subscript))`
    /// if the chain lands on a subscripted nameref such as `declare -n r='a[1]'`.
    pub fn resolve_nameref_subscript(
        &self,
        name: Symbol,
    ) -> Result<Option<(Symbol, SmallBytes)>, StateError> {
        if !self.has_sub_namerefs {
            return Ok(None);
        }
        let mut current = name;
        for hops in 0..=MAX_NAMEREF_HOPS {
            let Some((frame, slot)) = self.find_cell_in_visible_frames(current) else {
                return Ok(None);
            };
            match &self.frames[frame].slots[slot] {
                ScopeCell::Nameref {
                    target: Some(target),
                    subscript: Some(sub),
                    ..
                } => return Ok(Some((*target, sub.clone()))),
                ScopeCell::Nameref {
                    target,
                    subscript: None,
                    ..
                } => {
                    let Some(target) = *target else {
                        return Ok(None);
                    };
                    if hops == MAX_NAMEREF_HOPS {
                        return Err(StateError::NamerefCycle { name, hops });
                    }
                    current = target;
                }
                ScopeCell::Nameref { target: None, .. }
                | ScopeCell::Slot(_)
                | ScopeCell::UnsetShadow { .. }
                | ScopeCell::Tombstone => return Ok(None),
            }
        }
        Err(StateError::NamerefCycle {
            name,
            hops: MAX_NAMEREF_HOPS,
        })
    }

    /// Unsets the nameref binding itself without following it (`unset -n r`).
    ///
    /// Returns `Ok(true)` if a binding existed and was removed, or `Err(ReadonlyVariable)` if
    /// the nameref (or plain variable) is marked `readonly`.
    pub fn unset_nameref_self(&mut self, name: Symbol) -> Result<bool, StateError> {
        let Some((frame, slot)) = self.find_cell_in_visible_frames(name) else {
            return Ok(false);
        };
        let is_readonly = match &self.frames[frame].slots[slot] {
            ScopeCell::Nameref { flags, .. } => flags.contains(VarFlags::READONLY),
            ScopeCell::Slot(_) | ScopeCell::UnsetShadow { .. } | ScopeCell::Tombstone => {
                return Ok(false);
            }
        };
        if is_readonly {
            return Err(StateError::ReadonlyVariable { name });
        }
        self.note_export_sym(name);
        let active_local = self.local_target_frame_idx();
        let erase_binding = frame > GLOBAL_FRAME_IDX && frame < active_local;
        self.frames[frame].ensure_index();
        if erase_binding {
            if let Some(ref mut map) = self.frames[frame].index {
                map.remove(&name);
            }
            self.frames[frame].slots[slot] = ScopeCell::Tombstone;
        } else {
            self.frames[frame].slots[slot] = ScopeCell::UnsetShadow { name };
        }
        self.bump_epoch_pub();
        self.mark_export_change(frame);
        Ok(true)
    }

    /// Unsets `name` with Bash dynamic-scoping rules: when `reveal_outer` is `true` (default
    /// Bash behavior with `localvar_unset` off) and the resolved binding lives in an enclosing
    /// function frame (`GLOBAL_FRAME_IDX < frame < active_local`), the slot is removed from
    /// that frame so any outer/global binding becomes visible again.
    pub fn unset_var_bash(&mut self, name: Symbol, reveal_outer: bool) -> Result<bool, StateError> {
        let (resolved, hit) = self.resolve_symbol(name)?;
        let LookupHit::Slot { frame, slot } = hit else {
            return Ok(false);
        };
        let (is_readonly, tied_peer) = match &self.frames[frame].slots[slot] {
            ScopeCell::Slot(var_slot) => (
                var_slot.flags.contains(VarFlags::READONLY),
                var_slot.tied_peer,
            ),
            _ => return Ok(false),
        };
        if is_readonly {
            return Err(StateError::ReadonlyVariable { name: resolved });
        }
        if let Some((peer_sym, _)) = tied_peer
            && self.is_readonly_in_scope(peer_sym, frame)
        {
            return Err(StateError::ReadonlyVariable { name: peer_sym });
        }

        let active_local = self.local_target_frame_idx();
        self.note_export_sym(resolved);
        self.bash_assoc_default_buckets.retain(|&s| s != resolved);
        self.frames[frame].ensure_index();
        if reveal_outer && frame > GLOBAL_FRAME_IDX && frame < active_local {
            if let Some(ref mut map) = self.frames[frame].index {
                map.remove(&resolved);
            }
            self.frames[frame].slots[slot] = ScopeCell::Tombstone;
        } else if reveal_outer
            && frame == active_local
            && frame > GLOBAL_FRAME_IDX
            && matches!(
                &self.frames[frame].slots[slot],
                ScopeCell::Slot(vs) if vs.flags.contains(VarFlags::LOCAL)
            )
        {
            let keep_tempenv_export = matches!(
                &self.frames[frame].slots[slot],
                ScopeCell::Slot(vs) if vs.value.is_some()
            ) && self.frames[..frame]
                .iter()
                .rev()
                .take_while(|f| matches!(f.kind, ScopeKind::TempEnv))
                .any(|f| {
                    f.find_slot(resolved).is_some_and(|ti| {
                        matches!(
                            &f.slots[ti],
                            ScopeCell::Slot(ts) if ts.flags.contains(VarFlags::EXPORT)
                        )
                    })
                });
            if let ScopeCell::Slot(ref mut var_slot) = self.frames[frame].slots[slot] {
                var_slot.value = None;
                var_slot.flags = if keep_tempenv_export {
                    VarFlags::LOCAL | VarFlags::EXPORT
                } else {
                    VarFlags::LOCAL
                };
            }
        } else {
            self.clear_unset_cell(frame, slot);
        }
        if let Some((peer_sym, _)) = tied_peer
            && let Some(peer_slot) = self.frames[frame].find_slot(peer_sym)
        {
            self.note_export_sym(peer_sym);
            self.frames[frame].slots[peer_slot] = ScopeCell::UnsetShadow { name: peer_sym };
        }
        self.bump_epoch_pub();
        self.mark_export_change(frame);
        Ok(true)
    }

    /// Follows plain namerefs for `AssignScope::EnvPrefix` (`ref=val cmd`).
    pub(crate) fn resolve_nameref_for_tempenv(&self, name: Symbol) -> Symbol {
        let mut current = name;
        for _ in 0..=MAX_NAMEREF_HOPS {
            let Some((frame, slot)) = self.find_cell_in_visible_frames(current) else {
                return current;
            };
            match &self.frames[frame].slots[slot] {
                ScopeCell::Nameref {
                    target: Some(target),
                    subscript: None,
                    ..
                } => {
                    current = *target;
                }
                _ => return current,
            }
        }
        current
    }

    pub(crate) fn resolve_symbol_slow(
        &self,
        name: Symbol,
    ) -> Result<(Symbol, LookupHit), StateError> {
        let mut current = name;
        for hops in 0..=MAX_NAMEREF_HOPS {
            match self.find_cell_in_visible_frames(current) {
                Some((frame, slot)) => match &self.frames[frame].slots[slot] {
                    ScopeCell::Slot(_) => {
                        return Ok((current, LookupHit::Slot { frame, slot }));
                    }
                    ScopeCell::UnsetShadow { .. } => {
                        return Ok((current, LookupHit::UnsetShadow { frame, slot }));
                    }
                    ScopeCell::Tombstone => {
                        return Ok((current, LookupHit::Missing));
                    }
                    ScopeCell::Nameref {
                        subscript: Some(_), ..
                    } => {
                        return Ok((current, LookupHit::Missing));
                    }
                    ScopeCell::Nameref { target, .. } => {
                        let Some(target) = *target else {
                            return Ok((current, LookupHit::Missing));
                        };
                        if hops == MAX_NAMEREF_HOPS {
                            return Err(StateError::NamerefCycle { name, hops });
                        }
                        current = target;
                    }
                },
                None => return Ok((current, LookupHit::Missing)),
            }
        }
        Err(StateError::NamerefCycle {
            name,
            hops: MAX_NAMEREF_HOPS,
        })
    }

    /// Classifies a nameref cycle in Bash mode: returns `(is_circular, fallback_global_slot)`.
    #[must_use]
    pub fn resolve_bash_nameref_cycle_fallback(&self, name: Symbol) -> (bool, Option<&VarSlot>) {
        let mut current = name;
        let mut prev = name;
        let mut orig_frame = None;
        let mut circular = false;
        for hops in 0..=MAX_NAMEREF_HOPS {
            let Some((frame, slot)) = self.find_cell_in_visible_frames(current) else {
                break;
            };
            if hops == 0 {
                orig_frame = Some(frame);
            }
            let ScopeCell::Nameref {
                target: Some(target),
                subscript: None,
                ..
            } = &self.frames[frame].slots[slot]
            else {
                break;
            };
            if hops > 0 && (*target == name || *target == prev) {
                circular = true;
                break;
            }
            if *target == name && hops == 0 {
                circular = true;
                break;
            }
            prev = current;
            current = *target;
        }
        let fallback = if orig_frame.is_some_and(|f| f > GLOBAL_FRAME_IDX) {
            self.frames[GLOBAL_FRAME_IDX]
                .find_slot(name)
                .and_then(|si| match &self.frames[GLOBAL_FRAME_IDX].slots[si] {
                    ScopeCell::Slot(s) => Some(s),
                    _ => None,
                })
        } else {
            None
        };
        (circular, fallback)
    }

    pub(super) fn export_env_pairs_slow(&self, interner: &Interner) -> Vec<NulFreeBytes> {
        enum ExportItem<'a> {
            Slot(&'a VarSlot),
            Nameref(Symbol, Symbol, Option<&'a SmallBytes>),
        }
        let mut visible: FxHashMap<Symbol, Option<ExportItem<'_>>> = FxHashMap::default();
        for frame in &self.frames {
            let is_bash_fn = matches!(
                frame.kind,
                ScopeKind::Function {
                    dialect: osh_core::DialectId::Bash,
                    ..
                }
            );
            if let Some(ref index) = frame.index {
                for (&sym, &slot_idx) in index {
                    match &frame.slots[slot_idx as usize] {
                        ScopeCell::Slot(slot) if slot.flags.contains(VarFlags::EXPORT) => {
                            visible.insert(sym, Some(ExportItem::Slot(slot)));
                        }
                        ScopeCell::Slot(slot) if is_bash_fn && slot.value.is_none() => {}
                        ScopeCell::Nameref {
                            target: Some(target),
                            subscript,
                            flags,
                            ..
                        } if flags.contains(VarFlags::EXPORT) => {
                            visible.insert(
                                sym,
                                Some(ExportItem::Nameref(*target, sym, subscript.as_ref())),
                            );
                        }
                        ScopeCell::Slot(_)
                        | ScopeCell::UnsetShadow { .. }
                        | ScopeCell::Nameref { .. } => {
                            visible.insert(sym, None);
                        }
                        ScopeCell::Tombstone => {}
                    }
                }
            } else {
                for cell in &frame.slots {
                    if let ScopeCell::Slot(slot) = cell {
                        if slot.flags.contains(VarFlags::EXPORT) {
                            visible.insert(slot.name, Some(ExportItem::Slot(slot)));
                        } else if !(is_bash_fn && slot.value.is_none()) {
                            visible.insert(slot.name, None);
                        }
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(visible.len());
        for item in visible.into_values().flatten() {
            match item {
                ExportItem::Slot(slot) => {
                    if let Some(entry) = format_exported_slot(slot, interner) {
                        out.push(entry);
                    }
                }
                ExportItem::Nameref(target, sym, sub) => {
                    if let (Some(k), Some(t)) =
                        (interner.try_resolve(sym), interner.try_resolve(target))
                    {
                        let mut buf = Vec::with_capacity(k.len() + t.len() + 8);
                        buf.extend_from_slice(k);
                        buf.push(b'=');
                        buf.extend_from_slice(t);
                        if let Some(s) = sub {
                            buf.push(b'[');
                            buf.extend_from_slice(s.as_bytes());
                            buf.push(b']');
                        }
                        if let Some(nul) = buf.iter().position(|&b| b == 0) {
                            buf.truncate(nul);
                        }
                        if let Ok(entry) = NulFreeBytes::new(buf) {
                            out.push(entry);
                        }
                    }
                }
            }
        }
        out
    }

    pub(crate) fn append_exported_bash_funcs(
        &self,
        interner: &Interner,
        out: &mut Vec<NulFreeBytes>,
    ) {
        for (sym, body) in &self.bash_exported_funcs {
            let Some(name) = interner.try_resolve(*sym) else {
                continue;
            };
            let mut buf = Vec::with_capacity(10 + name.len() + 3 + body.len());
            buf.extend_from_slice(b"BASH_FUNC_");
            buf.extend_from_slice(name);
            buf.extend_from_slice(b"%%=");
            buf.extend_from_slice(body.as_bytes());
            if let Some(nul) = buf.iter().position(|&b| b == 0) {
                buf.truncate(nul);
            }
            if let Ok(entry) = NulFreeBytes::new(buf) {
                out.push(entry);
            }
        }
    }

    /// Registers or updates an exported Bash function definition (`export -f`).
    pub fn set_exported_bash_func(&mut self, sym: Symbol, body: SmallBytes) {
        if let Some(slot) = self.bash_exported_funcs.iter_mut().find(|(s, _)| *s == sym) {
            slot.1 = body;
        } else {
            self.bash_exported_funcs.push((sym, body));
        }
        self.mark_export_change(GLOBAL_FRAME_IDX);
    }

    /// Removes an exported Bash function (`export -nf` / `unset -f`), returning `true` if present.
    pub fn remove_exported_bash_func(&mut self, sym: Symbol) -> bool {
        let Some(pos) = self.bash_exported_funcs.iter().position(|(s, _)| *s == sym) else {
            return false;
        };
        self.bash_exported_funcs.remove(pos);
        self.mark_export_change(GLOBAL_FRAME_IDX);
        true
    }

    /// Returns `true` when `sym` is marked as an exported Bash function (`export -f`).
    #[must_use]
    pub fn is_exported_bash_func(&self, sym: Symbol) -> bool {
        self.bash_exported_funcs.iter().any(|(s, _)| *s == sym)
    }

    /// Marks `sym` as a readonly Bash function (`readonly -f` / `declare -rf`).
    pub fn set_readonly_bash_func(&mut self, sym: Symbol) {
        if !self.bash_readonly_funcs.contains(&sym) {
            self.bash_readonly_funcs.push(sym);
        }
    }

    /// Returns `true` when `sym` is marked as a readonly Bash function.
    #[must_use]
    pub fn is_readonly_bash_func(&self, sym: Symbol) -> bool {
        self.bash_readonly_funcs.contains(&sym)
    }

    /// Temporarily hides non-global bindings of `sym` while evaluating `declare -g name=(...)`.
    pub fn hide_non_global_cells(&mut self, sym: Symbol) -> Vec<(usize, usize, ScopeCell)> {
        let mut hidden = Vec::new();
        for (fi, frame) in self.frames.iter_mut().enumerate().skip(1) {
            if let Some(si) = frame.find_slot(sym) {
                let cell = std::mem::replace(&mut frame.slots[si], ScopeCell::Tombstone);
                if let Some(ref mut map) = frame.index {
                    map.remove(&sym);
                }
                hidden.push((fi, si, cell));
            }
        }
        if !hidden.is_empty() {
            self.bump_epoch_pub();
        }
        hidden
    }

    /// Restores cells previously hidden by [`Self::hide_non_global_cells`].
    pub fn restore_non_global_cells(
        &mut self,
        sym: Symbol,
        hidden: Vec<(usize, usize, ScopeCell)>,
    ) {
        if hidden.is_empty() {
            return;
        }
        for (fi, si, cell) in hidden {
            let frame = &mut self.frames[fi];
            frame.slots[si] = cell;
            if let Some(ref mut map) = frame.index {
                map.insert(sym, si as u32);
            }
        }
        self.bump_epoch_pub();
    }
}

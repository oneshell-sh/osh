//! Nameref inspection, subscripted nameref chain resolution, and Bash dynamic-scope `unset`.

use osh_core::{ScopeLookupMode, SmallBytes, Symbol};

use crate::scope::{
    GLOBAL_FRAME_IDX, LookupHit, MAX_NAMEREF_HOPS, ScopeCell, ScopeStack, StateError,
};
use crate::value::VarFlags;

impl ScopeStack {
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
        if subscript.is_some() {
            self.has_sub_namerefs = true;
        }
        self.frames[frame_idx].set_non_slot_cell(
            name,
            ScopeCell::Nameref {
                target,
                subscript,
                flags,
            },
        );
        self.bump_epoch_pub();
        self.mark_export_change(frame_idx);
    }

    /// Returns the immediate nameref target, optional subscript, and flags if `name` resolves
    /// directly to a [`ScopeCell::Nameref`] in visible frames (used by `[[ -R r ]]`, `${!r}`,
    /// and `declare -p r`).
    #[must_use]
    pub fn lookup_nameref_direct(
        &self,
        name: Symbol,
        mode: ScopeLookupMode,
    ) -> Option<(Symbol, Option<&SmallBytes>, VarFlags)> {
        let (frame, slot) = self.find_cell_in_visible_frames(name, mode)?;
        match &self.frames[frame].slots[slot] {
            ScopeCell::Nameref {
                target,
                subscript,
                flags,
            } => Some((*target, subscript.as_ref(), *flags)),
            _ => None,
        }
    }

    /// Follows any nameref chain starting at `name` and returns `Some((target_sym, subscript))`
    /// if the chain lands on a subscripted nameref such as `declare -n r='a[1]'`.
    pub fn resolve_nameref_subscript(
        &self,
        name: Symbol,
        mode: ScopeLookupMode,
    ) -> Result<Option<(Symbol, SmallBytes)>, StateError> {
        if !self.has_sub_namerefs {
            return Ok(None);
        }
        let mut current = name;
        for hops in 0..=MAX_NAMEREF_HOPS {
            let Some((frame, slot)) = self.find_cell_in_visible_frames(current, mode) else {
                return Ok(None);
            };
            match &self.frames[frame].slots[slot] {
                ScopeCell::Nameref {
                    target,
                    subscript: Some(sub),
                    ..
                } => return Ok(Some((*target, sub.clone()))),
                ScopeCell::Nameref {
                    target,
                    subscript: None,
                    ..
                } => {
                    if hops == MAX_NAMEREF_HOPS {
                        return Err(StateError::NamerefCycle { name, hops });
                    }
                    current = *target;
                }
                ScopeCell::Slot(_) | ScopeCell::UnsetShadow => return Ok(None),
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
    pub fn unset_nameref_self(
        &mut self,
        name: Symbol,
        mode: ScopeLookupMode,
    ) -> Result<bool, StateError> {
        let Some((frame, slot)) = self.find_cell_in_visible_frames(name, mode) else {
            return Ok(false);
        };
        let is_readonly = match &self.frames[frame].slots[slot] {
            ScopeCell::Nameref { flags, .. } => flags.contains(VarFlags::READONLY),
            ScopeCell::Slot(var_slot) => var_slot.flags.contains(VarFlags::READONLY),
            ScopeCell::UnsetShadow => return Ok(false),
        };
        if is_readonly {
            return Err(StateError::ReadonlyVariable { name });
        }
        let active_local = self.local_target_frame_idx();
        let erase_binding = frame > GLOBAL_FRAME_IDX && frame < active_local;
        self.frames[frame].ensure_index();
        if erase_binding {
            if let Some(ref mut map) = self.frames[frame].index {
                map.remove(&name);
            }
            self.frames[frame].slots[slot] = ScopeCell::UnsetShadow;
        } else {
            self.frames[frame].slots[slot] = ScopeCell::UnsetShadow;
        }
        self.bump_epoch_pub();
        self.mark_export_change(frame);
        Ok(true)
    }

    /// Unsets `name` with Bash dynamic-scoping rules: when `reveal_outer` is `true` (default
    /// Bash behavior with `localvar_unset` off) and the resolved binding lives in an enclosing
    /// function frame (`GLOBAL_FRAME_IDX < frame < active_local`), the slot is removed from
    /// that frame so any outer/global binding becomes visible again.
    pub fn unset_var_bash(
        &mut self,
        name: Symbol,
        mode: ScopeLookupMode,
        reveal_outer: bool,
    ) -> Result<bool, StateError> {
        let (resolved, hit) = self.resolve_symbol(name, mode)?;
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
            && self.is_readonly_in_scope(peer_sym, frame, mode)
        {
            return Err(StateError::ReadonlyVariable { name: peer_sym });
        }

        let active_local = self.local_target_frame_idx();
        self.frames[frame].ensure_index();
        if reveal_outer && frame > GLOBAL_FRAME_IDX && frame < active_local {
            if let Some(ref mut map) = self.frames[frame].index {
                map.remove(&resolved);
            }
            self.frames[frame].slots[slot] = ScopeCell::UnsetShadow;
        } else {
            self.clear_unset_cell(frame, slot);
        }
        if let Some((peer_sym, _)) = tied_peer
            && let Some(peer_slot) = self.frames[frame].find_slot(peer_sym)
        {
            self.frames[frame].slots[peer_slot] = ScopeCell::UnsetShadow;
        }
        self.bump_epoch_pub();
        self.mark_export_change(frame);
        Ok(true)
    }
}

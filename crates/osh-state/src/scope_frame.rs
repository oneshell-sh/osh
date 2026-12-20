//! One frame of the scope stack.

use osh_core::{NulPolicy, ScopeLookupMode, SemanticsPolicy, SmallBytes, Symbol};
use osh_hir::AssignScope;
use rustc_hash::FxHashMap;

use crate::scope::{
    GLOBAL_FRAME_IDX, LookupHit, ScopeCell, ScopeKind, ScopeStack, StateError, VarSlot,
};
use crate::value::{Value, VarFlags};

/// Slot count threshold above which a [`ScopeFrame`] builds its lazy hash index.
const LINEAR_SCAN_LIMIT: usize = 8;

/// Single scope frame holding dense variable slots and a lazy symbol-to-slot index.
#[derive(Clone, Debug)]
pub struct ScopeFrame {
    pub kind: ScopeKind,
    pub slots: Vec<ScopeCell>,
    /// Where each name is in `slots`. Namerefs and unset marks can only be found through it, so it
    /// must not be dropped.
    pub(crate) index: Option<FxHashMap<Symbol, u32>>,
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
            touched_export: false,
            getopts_cursor: None,
        }
    }

    /// Finds the dense slot index for `name` within this frame.
    #[inline]
    #[must_use]
    pub fn find_slot(&self, name: Symbol) -> Option<usize> {
        if let Some(ref map) = self.index {
            map.get(&name).map(|&idx| idx as usize)
        } else {
            self.slots
                .iter()
                .position(|cell| matches!(cell, ScopeCell::Slot(slot) if slot.name == name))
        }
    }

    /// Materializes `self.index` if not already populated.
    pub(crate) fn ensure_index(&mut self) -> &mut FxHashMap<Symbol, u32> {
        if self.index.is_none() {
            let mut map = FxHashMap::with_capacity_and_hasher(self.slots.len(), Default::default());
            for (idx, cell) in self.slots.iter().enumerate() {
                if let ScopeCell::Slot(slot) = cell {
                    let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
                    map.insert(slot.name, idx_u32);
                }
            }
            self.index = Some(map);
        }
        self.index.as_mut().expect("index just initialized")
    }

    pub(crate) fn push_slot(&mut self, slot: VarSlot) -> usize {
        let name = slot.name;
        let idx = self.slots.len();
        self.slots.push(ScopeCell::Slot(slot));
        if let Some(ref mut map) = self.index {
            let idx_u32 = u32::try_from(idx).expect("scope frame exceeded u32::MAX slots");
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
            self.slots[idx as usize] = ScopeCell::UnsetShadow;
        }
    }

    /// Every name that this frame knows about, in no particular order.
    pub fn cells(&self) -> impl Iterator<Item = (Symbol, &ScopeCell)> {
        let indexed = self.index.iter().flatten();
        let indexed = indexed.map(|(&name, &idx)| (name, &self.slots[idx as usize]));
        // Without an index there are only slots, which know their name.
        let unindexed = if self.index.is_none() {
            &self.slots[..]
        } else {
            &[]
        };
        indexed.chain(unindexed.iter().filter_map(|cell| match cell {
            ScopeCell::Slot(slot) => Some((slot.name, cell)),
            ScopeCell::Nameref { .. } | ScopeCell::UnsetShadow => None,
        }))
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
                    ScopeCell::UnsetShadow => {
                        visible.insert(name, None);
                    }
                    ScopeCell::Slot(_) | ScopeCell::Nameref { .. } => {}
                }
            }
        }
        visible
    }
}

impl ScopeStack {
    /// Updates an existing plain scalar slot in place with a single lookup. Returns `Ok(None)`
    /// when stored, or `Ok(Some(val))` when the caller should fall back to [`Self::set_var`].
    pub fn try_set_plain_scalar(
        &mut self,
        name: Symbol,
        val: SmallBytes,
        scope: AssignScope,
        policy: &SemanticsPolicy,
    ) -> Result<Option<SmallBytes>, StateError> {
        if self.allexport
            || !matches!(scope, AssignScope::Default | AssignScope::Global)
            || (policy.nul_in_scalar != NulPolicy::Allow && val.as_bytes().contains(&0))
        {
            return Ok(Some(val));
        }
        let (target, frame_idx, slot_idx) = if scope == AssignScope::Global {
            let Some(idx) = self.frames[GLOBAL_FRAME_IDX].find_slot(name) else {
                return Ok(Some(val));
            };
            (name, GLOBAL_FRAME_IDX, idx)
        } else {
            match self.resolve_symbol(name, policy.scope_mode)? {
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
    pub fn is_plain_scalar_slot(&self, name: Symbol, mode: ScopeLookupMode) -> bool {
        if self.allexport || self.has_sub_namerefs || self.has_private_vars {
            return false;
        }
        let Ok((target, LookupHit::Slot { frame, slot })) = self.resolve_symbol(name, mode) else {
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
        policy: &SemanticsPolicy,
    ) -> bool {
        if self.has_sub_namerefs
            || self.has_private_vars
            || (policy.nul_in_scalar != NulPolicy::Allow && val.as_bytes().contains(&0))
        {
            return false;
        }
        match self.resolve_symbol(name, policy.scope_mode) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namerefs_survive_adding_and_removing_slots() {
        let [plain, nameref, later] = [Symbol(1), Symbol(2), Symbol(3)];
        let mut frame = ScopeFrame::new(ScopeKind::Global);
        frame.put_slot(VarSlot::new(plain, None, VarFlags::empty()));
        frame.set_non_slot_cell(
            nameref,
            ScopeCell::Nameref {
                target: plain,
                subscript: None,
                flags: VarFlags::empty(),
            },
        );
        frame.put_slot(VarSlot::new(later, None, VarFlags::ARRAY));
        frame.remove_slot(plain);

        let mut names: Vec<Symbol> = frame.cells().map(|(name, _)| name).collect();
        names.sort_unstable();
        assert_eq!(names, [nameref, later]);
    }
}

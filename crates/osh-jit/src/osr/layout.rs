//! Places variables, flags, and control values in the slots that native code shares with the VM.

use crate::mir::{LocalSlot, LocalSlotMeta, MirBuilder, MirTy};
use osh_core::{SmallBytes, Symbol};
use rustc_hash::FxHashMap;

use crate::osr::lower_ctx::PatternTable;
use crate::osr::plan::{BytesOrigin, BytesVar, Footprint, IntOrigin, IntVar};

/// Finds the slot of a variable or positional parameter.
#[derive(Default, Debug)]
pub struct VarIndex {
    pub ints: FxHashMap<Symbol, usize>,
    pub pos_ints: FxHashMap<u32, usize>,
    pub arg_count: Option<usize>,
    pub bytes: FxHashMap<Symbol, usize>,
    pub pos_bytes: FxHashMap<u32, usize>,
}

impl VarIndex {
    pub(super) fn new(ints: &[IntVar], bytes: &[BytesVar]) -> Self {
        let mut index = Self::default();
        for (idx, var) in ints.iter().enumerate() {
            match var.origin {
                IntOrigin::Global(sym) | IntOrigin::Local(sym) => {
                    index.ints.insert(sym, idx);
                }
                IntOrigin::Positional(pos) => {
                    index.pos_ints.insert(pos, idx);
                }
                IntOrigin::ArgCount => index.arg_count = Some(idx),
            }
        }
        for (idx, var) in bytes.iter().enumerate() {
            match var.origin {
                BytesOrigin::Global(sym) | BytesOrigin::Local(sym) => {
                    index.bytes.insert(sym, idx);
                }
                BytesOrigin::Positional(pos) => {
                    index.pos_bytes.insert(pos, idx);
                }
                BytesOrigin::Lent(_) => {}
            }
        }
        index
    }
}

/// Variables with their native slots and dirty flags.
#[derive(Debug)]
pub struct VarTable {
    pub ints: Vec<IntVar>,
    pub bytes: Vec<BytesVar>,
    pub index: VarIndex,
    /// For each variable, the position of its flag in `dirty_slots`.
    pub int_dirty: Vec<Option<usize>>,
    pub bytes_dirty: Vec<Option<usize>>,
    pub dirty_slots: Vec<LocalSlot>,
}

pub fn add_slot(b: &mut MirBuilder, name: Symbol, ty: MirTy) -> LocalSlot {
    b.add_local(LocalSlotMeta {
        name,
        speculated_ty: ty,
        escapes_to_dynamic: false,
    })
}

impl VarTable {
    /// Allocates a slot for each variable of `footprint` and for each dirty flag.
    pub fn allocate(b: &mut MirBuilder, footprint: &Footprint) -> Self {
        let mut ints = footprint.int_vars.clone();
        let mut bytes = footprint.bytes_vars.clone();
        for var in &mut ints {
            var.slot = add_slot(b, var.mir_name(), MirTy::Int64);
        }
        for var in &mut bytes {
            var.slot = add_slot(b, var.mir_name(), MirTy::Bytes);
        }
        let mut dirty_slots = Vec::new();
        let mut add_flag = |is_needed: bool| {
            is_needed.then(|| {
                let slot = add_slot(b, Symbol(0), MirTy::Int64);
                dirty_slots.push(slot);
                (slot, dirty_slots.len() - 1)
            })
        };
        let mut int_dirty = Vec::with_capacity(ints.len());
        for var in &mut ints {
            let flag = add_flag(var.conditionally_written);
            var.dirty_slot = flag.map(|(slot, _)| slot);
            int_dirty.push(flag.map(|(_, idx)| idx));
        }
        let mut bytes_dirty = Vec::with_capacity(bytes.len());
        for var in &mut bytes {
            let flag = add_flag(var.conditionally_written);
            var.dirty_slot = flag.map(|(slot, _)| slot);
            bytes_dirty.push(flag.map(|(_, idx)| idx));
        }
        Self {
            index: VarIndex::new(&ints, &bytes),
            ints,
            bytes,
            int_dirty,
            bytes_dirty,
            dirty_slots,
        }
    }

    pub fn slot_count(&self) -> usize {
        self.ints.len() + self.bytes.len() + self.dirty_slots.len()
    }
}

/// Slots that steer native code and report how it ended.
#[derive(Copy, Clone, Debug)]
pub struct ControlSlots {
    pub epoch: LocalSlot,
    pub status: LocalSlot,
    /// Nonzero once native code has results to write back.
    pub body_ran: LocalSlot,
}

impl ControlSlots {
    pub const COUNT: usize = 3;

    pub fn allocate(b: &mut MirBuilder) -> Self {
        let mut add = || add_slot(b, Symbol(0), MirTy::Int64);
        Self {
            epoch: add(),
            status: add(),
            body_ran: add(),
        }
    }
}

/// Everything the VM needs to fill the slots, run the code, and read the results.
#[derive(Clone, Debug)]
pub struct SlotLayout {
    /// The footprint of the plan, with slots assigned.
    pub footprint: Footprint,
    pub control: ControlSlots,
    pub total_local_slots: usize,
    pub trim_pat_indices: Vec<usize>,
    pub match_pat_raws: Vec<(usize, SmallBytes)>,
    pub inlined_funcs: Vec<(Symbol, u64)>,
    pub max_inline_depth: u8,
}

impl SlotLayout {
    pub(super) fn new(
        footprint: &Footprint,
        vars: VarTable,
        control: ControlSlots,
        patterns: PatternTable,
    ) -> Self {
        Self {
            total_local_slots: vars.slot_count() + ControlSlots::COUNT,
            footprint: Footprint {
                int_vars: vars.ints,
                bytes_vars: vars.bytes,
                ..footprint.clone()
            },
            control,
            trim_pat_indices: patterns.trims,
            match_pat_raws: patterns.matches,
            inlined_funcs: Vec::new(),
            max_inline_depth: 0,
        }
    }
}

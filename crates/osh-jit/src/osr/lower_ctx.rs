//! State shared by everything that lowers native plans to SSA MIR.

use crate::mir::{
    CmpOp, CompiledPattern, DeoptPointId, LocalSlot, MirBlockId, MirBuilder, MirTy, MirVal,
};
use osh_core::{ArrayBase, SmallBytes, Span};
use osh_hir::HirUnit;
use rustc_hash::FxHashMap;

use crate::osr::layout::VarTable;
use crate::osr::plan::{ArithExists, ArrayVar, BytesOrigin};

/// SSA values of all variables at one point, passed as arguments where control flow merges.
#[derive(Clone)]
pub(super) struct LiveState {
    pub(super) ints: Vec<MirVal>,
    pub(super) bytes: Vec<MirVal>,
    /// Flags of variables that only some paths write.
    pub(super) dirty: Vec<MirVal>,
    pub(super) status: MirVal,
    /// Position of a `repeat` or `for x in ...` loop.
    pub(super) iter: Option<MirVal>,
    /// Iterations left until the next safepoint of a strip-mined loop.
    pub(super) rem: Option<MirVal>,
}

impl LiveState {
    pub(super) fn to_args(&self, include_rem: bool) -> Vec<MirVal> {
        self.to_args_with_status(self.status, include_rem)
    }

    pub(super) fn to_args_with_status(&self, status: MirVal, include_rem: bool) -> Vec<MirVal> {
        let mut out = Vec::with_capacity(self.ints.len() + self.bytes.len() + self.dirty.len() + 3);
        out.extend_from_slice(&self.ints);
        out.extend_from_slice(&self.bytes);
        out.extend_from_slice(&self.dirty);
        out.push(status);
        out.extend(self.iter);
        if include_rem {
            out.extend(self.rem);
        }
        out
    }
}

/// Jump targets of a loop.
#[derive(Copy, Clone)]
pub(super) struct LoopTargets {
    pub(super) latch_bb: MirBlockId,
    pub(super) after_bb: MirBlockId,
}

/// Lowers one unit: the body of a loop, a function, or a function inlined into a loop.
pub(super) struct LowerCtx<'a> {
    pub(super) b: &'a mut MirBuilder,
    pub(super) unit: &'a HirUnit,
    pub(super) vars: &'a VarTable,
    pub(super) exists: &'a ArithExists,
    pub(super) array_vars: &'a [ArrayVar],
    /// Array slots of the enclosing loop for the slots of an inlined function.
    pub(super) array_slots: Option<&'a [u16]>,
    pub(super) assoc_slots: Option<&'a [u16]>,
    pub(super) array_base: ArrayBase,
    /// Code after this point may deoptimize and replay, so values from the last commit must stay.
    pub(super) has_fallible: bool,
    /// Scratch results may be recycled while a variable still refers to them.
    pub(super) copies_scratch: bool,
    /// Unquoted expansions undergo field splitting or globbing.
    pub(super) args_split: bool,
    pub(super) has_iter: bool,
    pub(super) has_rem: bool,
    /// Where `return` goes. Also ends blocks that no path reaches.
    pub(super) end_bb: MirBlockId,
    pub(super) loop_stack: Vec<LoopTargets>,
    pub(super) expected_epoch: MirVal,
    /// Gives up on this run of the code and lets Tier-1 repeat it.
    pub(super) deopt_fallback: DeoptPointId,
    pub(super) deopt_loop: DeoptPointId,
    pub(super) span: Span,
    pub(super) patterns: PatternTable,
}

/// Literals and patterns that the code refers to.
#[derive(Default)]
pub(super) struct PatternTable {
    literals: FxHashMap<SmallBytes, u32>,
    pub(super) trims: Vec<usize>,
    pub(super) matches: Vec<(usize, SmallBytes)>,
}

impl PatternTable {
    pub(super) fn literal(&mut self, b: &mut MirBuilder, bytes: &SmallBytes) -> u32 {
        if let Some(&idx) = self.literals.get(bytes) {
            return idx;
        }
        let idx = b.add_literal(bytes.clone());
        self.literals.insert(bytes.clone(), idx);
        idx
    }
}

impl LowerCtx<'_> {
    pub(super) fn add_state_params(&mut self, bb: MirBlockId, include_rem: bool) -> LiveState {
        let mut params = |n: usize, ty: MirTy| -> Vec<MirVal> {
            (0..n).map(|_| self.b.add_block_param(bb, ty)).collect()
        };
        let ints = params(self.vars.ints.len(), MirTy::Int64);
        let bytes = params(self.vars.bytes.len(), MirTy::Bytes);
        let dirty = params(self.vars.dirty_slots.len(), MirTy::Int64);
        let status = self.b.add_block_param(bb, MirTy::Int64);
        let iter = self
            .has_iter
            .then(|| self.b.add_block_param(bb, MirTy::Int64));
        let rem = (include_rem && self.has_rem).then(|| self.b.add_block_param(bb, MirTy::Int64));
        LiveState {
            ints,
            bytes,
            dirty,
            status,
            iter,
            rem,
        }
    }

    pub(super) fn set_int(&mut self, idx: usize, val: MirVal, live: &mut LiveState) {
        live.ints[idx] = val;
        if let Some(flag) = self.vars.int_dirty[idx] {
            live.dirty[flag] = self.b.const_int(1, self.span);
        }
    }

    pub(super) fn set_bytes(&mut self, idx: usize, val: MirVal, live: &mut LiveState) {
        live.bytes[idx] = val;
        if let Some(flag) = self.vars.bytes_dirty[idx] {
            live.dirty[flag] = self.b.const_int(1, self.span);
        }
    }

    /// Stores every written variable for the writeback, with the flags, the loop position, and
    /// the status.
    pub(super) fn store_outputs(
        &mut self,
        state: &LiveState,
        iter_slot: Option<LocalSlot>,
        status_slot: LocalSlot,
    ) {
        for (var, &val) in self.vars.ints.iter().zip(&state.ints) {
            if var.global().is_some() && var.uses.written {
                self.b.store_local_int(var.slot, val, self.span);
            }
        }
        for (var, &val) in self.vars.bytes.iter().zip(&state.bytes) {
            let is_kept = matches!(var.origin, BytesOrigin::Global(_) | BytesOrigin::Lent(_));
            if is_kept && var.written {
                self.b.store_local_bytes(var.slot, val, self.span);
            }
        }
        for (&slot, &val) in self.vars.dirty_slots.iter().zip(&state.dirty) {
            self.b.store_local_int(slot, val, self.span);
        }
        if let (Some(slot), Some(val)) = (iter_slot, state.iter) {
            self.b.store_local_int(slot, val, self.span);
        }
        self.b.store_local_int(status_slot, state.status, self.span);
    }

    pub(super) fn literal(&mut self, bytes: &SmallBytes) -> MirVal {
        let idx = self.patterns.literal(self.b, bytes);
        self.b.const_bytes(idx, self.span)
    }

    pub(super) fn register_trim_pattern(&mut self, pat: &CompiledPattern) -> u32 {
        let idx = self.b.add_pattern(pat.clone());
        self.patterns.trims.push(idx as usize);
        idx
    }

    pub(super) fn register_match_pattern(
        &mut self,
        pat: &CompiledPattern,
        raw: &SmallBytes,
    ) -> u32 {
        let idx = self.b.add_pattern(pat.clone());
        self.patterns.matches.push((idx as usize, raw.clone()));
        idx
    }

    pub(super) fn array_slot(&self, slot: u16) -> u16 {
        self.array_slots.map_or(slot, |map| map[slot as usize])
    }

    pub(super) fn assoc_slot(&self, slot: u16) -> u16 {
        self.assoc_slots.map_or(slot, |map| map[slot as usize])
    }

    pub(super) fn const_bool(&mut self, val: bool) -> MirVal {
        let zero = self.b.const_int(0, self.span);
        let op = if val { CmpOp::Eq } else { CmpOp::Ne };
        self.b.icmp(op, zero, zero, self.span)
    }

    pub(super) fn bool_to_int(&mut self, cond: MirVal) -> MirVal {
        self.select_int(cond, 1, 0)
    }

    pub(super) fn bool_to_status(&mut self, cond: MirVal) -> MirVal {
        self.select_int(cond, 0, 1)
    }

    fn select_int(&mut self, cond: MirVal, on_true: i64, on_false: i64) -> MirVal {
        let t_bb = self.b.create_block();
        let f_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let res = self.b.add_block_param(merge_bb, MirTy::Int64);
        self.b.branch(cond, t_bb, vec![], f_bb, vec![]);
        for (bb, val) in [(t_bb, on_true), (f_bb, on_false)] {
            self.b.switch_to_block(bb);
            let val = self.b.const_int(val, self.span);
            self.b.jump(merge_bb, vec![val]);
        }
        self.b.switch_to_block(merge_bb);
        res
    }
}

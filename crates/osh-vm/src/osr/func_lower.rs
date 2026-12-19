//! Top-level SSA MIR builder and statement lowering for Whole-Function Tier-2 Forge JIT.

use osh_core::{ArrayBase, DialectId, SmallBytes, Span, Symbol};
use osh_hir::{HirUnit, WordId};
use osh_mir::{
    CmpOp, CompiledPattern, DeoptPoint, DeoptPointId, LocalSlot, LocalSlotMeta, MirBlockId,
    MirBuilder, MirFunction, MirTy, MirVal,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::osr::func_lower_expr::count_scratch_uses;
use crate::osr::func_plan::{
    FuncBytesExpr, FuncBytesOrigin, FuncBytesVar, FuncCond, FuncIntOrigin, FuncIntVar, FuncPlan,
    FuncStmt,
};
use crate::osr::plan::{OsrArrayVar, OsrAssocVar};

/// Dedicated `DeoptPointId` emitted for speculative cold-path fallbacks (`FuncStmt::DeoptFallback`).
pub(super) const DEOPT_FALLBACK_ID: u32 = 1;

/// Complete slot layout binding MIR `LocalSlot`s to function variables, args, and patterns.
#[derive(Clone, Debug)]
pub(super) struct FuncSlotLayout {
    pub(super) int_vars: Vec<FuncIntVar>,
    pub(super) bytes_vars: Vec<FuncBytesVar>,
    pub(super) array_vars: Vec<OsrArrayVar>,
    pub(super) assoc_vars: Vec<OsrAssocVar>,
    pub(super) epoch_slot: LocalSlot,
    pub(super) status_slot: LocalSlot,
    pub(super) body_ran_slot: LocalSlot,
    pub(super) total_local_slots: usize,
    pub(super) max_pos_arg: usize,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) has_local_decl: bool,
    pub(super) checked_builtins: SmallVec<[&'static [u8]; 6]>,
    pub(super) unquoted_args: Option<bool>,
    pub(super) trim_pat_indices: Vec<usize>,
    pub(super) match_pat_raws: Vec<(usize, SmallBytes)>,
}

#[derive(Clone)]
pub(super) struct FuncLiveState {
    pub(super) ints: Vec<MirVal>,
    pub(super) bytes: Vec<MirVal>,
    pub(super) dirty: Vec<MirVal>,
    pub(super) status: MirVal,
}

impl FuncLiveState {
    pub(super) fn to_args(&self) -> Vec<MirVal> {
        let mut out = Vec::with_capacity(self.ints.len() + self.bytes.len() + self.dirty.len() + 1);
        out.extend_from_slice(&self.ints);
        out.extend_from_slice(&self.bytes);
        out.extend_from_slice(&self.dirty);
        out.push(self.status);
        out
    }

    pub(super) fn to_args_with_status(&self, status: MirVal) -> Vec<MirVal> {
        let mut clone = self.clone();
        clone.status = status;
        clone.to_args()
    }
}

pub(super) struct LoopTargets {
    pub(super) latch_bb: MirBlockId,
    pub(super) after_bb: MirBlockId,
}

pub(super) struct FuncLowerCtx<'a> {
    pub(super) b: &'a mut MirBuilder,
    pub(super) unit: &'a HirUnit,
    pub(super) int_vars: &'a [FuncIntVar],
    pub(super) int_index: &'a FxHashMap<Symbol, usize>,
    pub(super) pos_int_index: &'a FxHashMap<u32, usize>,
    pub(super) arg_count_idx: Option<usize>,
    pub(super) int_dirty_idx: &'a [Option<usize>],
    pub(super) bytes_vars: &'a [FuncBytesVar],
    pub(super) bytes_index: &'a FxHashMap<Symbol, usize>,
    pub(super) pos_bytes_index: &'a FxHashMap<u32, usize>,
    pub(super) bytes_dirty_idx: &'a [Option<usize>],
    pub(super) dirty_slots: &'a [LocalSlot],
    pub(super) arith_word_assoc_exists: &'a FxHashMap<WordId, (u16, Symbol, FuncBytesExpr)>,
    pub(super) arith_word_always_one: &'a FxHashSet<WordId>,
    pub(super) array_base: ArrayBase,
    pub(super) has_loops: bool,
    pub(super) has_fallible: bool,
    pub(super) scratch_unsafe: bool,
    pub(super) return_bb: MirBlockId,
    pub(super) expected_epoch: MirVal,
    pub(super) deopt_fallback: DeoptPointId,
    pub(super) deopt_loop: DeoptPointId,
    pub(super) loop_stack: Vec<LoopTargets>,
    pub(super) span: Span,
    pub(super) lit_dedup: FxHashMap<SmallBytes, u32>,
    pub(super) trim_pat_indices: Vec<usize>,
    pub(super) match_pat_raws: Vec<(usize, SmallBytes)>,
}

/// Lowers a [`FuncPlan`] into a verified SSA [`MirFunction`] plus its slot layout.
pub(super) fn build_func_mir(
    unit: &HirUnit,
    plan: &FuncPlan,
    func_name: Symbol,
    dialect: DialectId,
    array_base: ArrayBase,
) -> Option<(MirFunction, FuncSlotLayout)> {
    let span = plan.span;
    let mut b = MirBuilder::new(Some(func_name), dialect);

    let add_slot = |b: &mut MirBuilder, name: Symbol, ty: MirTy| {
        b.add_local(LocalSlotMeta {
            name,
            speculated_ty: ty,
            escapes_to_dynamic: false,
        })
    };

    let mut int_vars = plan.int_vars.clone();
    let mut int_index = FxHashMap::default();
    let mut pos_int_index = FxHashMap::default();
    let mut arg_count_idx = None;
    for (idx, var) in int_vars.iter_mut().enumerate() {
        var.slot = add_slot(&mut b, var.sym_for_mir(), MirTy::Int64);
        match var.origin {
            FuncIntOrigin::Global(sym) | FuncIntOrigin::Local(sym) => {
                int_index.insert(sym, idx);
            }
            FuncIntOrigin::Positional(n) => {
                pos_int_index.insert(n, idx);
            }
            FuncIntOrigin::ArgCount => {
                arg_count_idx = Some(idx);
            }
        }
    }

    let mut bytes_vars = plan.bytes_vars.clone();
    let mut bytes_index = FxHashMap::default();
    let mut pos_bytes_index = FxHashMap::default();
    for (idx, var) in bytes_vars.iter_mut().enumerate() {
        var.slot = add_slot(&mut b, var.sym_for_mir(), MirTy::Bytes);
        match var.origin {
            FuncBytesOrigin::Global(sym) | FuncBytesOrigin::Local(sym) => {
                bytes_index.insert(sym, idx);
            }
            FuncBytesOrigin::Positional(n) => {
                pos_bytes_index.insert(n, idx);
            }
        }
    }

    let mut dirty_slots = Vec::new();
    let mut int_dirty_idx = vec![None; int_vars.len()];
    for (idx, var) in int_vars.iter_mut().enumerate() {
        if var.is_global() && var.uses.written && var.conditionally_written {
            let slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
            var.dirty_slot = Some(slot);
            int_dirty_idx[idx] = Some(dirty_slots.len());
            dirty_slots.push(slot);
        }
    }
    let mut bytes_dirty_idx = vec![None; bytes_vars.len()];
    for (idx, var) in bytes_vars.iter_mut().enumerate() {
        if var.is_global() && var.written && var.conditionally_written {
            let slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
            var.dirty_slot = Some(slot);
            bytes_dirty_idx[idx] = Some(dirty_slots.len());
            dirty_slots.push(slot);
        }
    }

    let epoch_slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
    let status_slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
    let body_ran_slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
    let total_local_slots = int_vars.len() + bytes_vars.len() + dirty_slots.len() + 3;

    let entry = b.create_block();
    let return_bb = b.create_block();

    let deopt_entry = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: SmallVec::new(),
    });
    let deopt_fallback = b.add_deopt_point(DeoptPoint {
        tier1_pc: 1,
        live_mappings: SmallVec::new(),
    });
    debug_assert_eq!(deopt_fallback.0, DEOPT_FALLBACK_ID);
    let deopt_loop = b.add_deopt_point(DeoptPoint {
        tier1_pc: 2,
        live_mappings: SmallVec::new(),
    });

    b.switch_to_block(entry);
    let expected_epoch = b.load_local_int(epoch_slot, span);
    b.guard_epoch(expected_epoch, deopt_entry, span);

    let zero_const = b.const_int(0, span);
    let one_const = b.const_int(1, span);
    let init_status = if matches!(plan.body, FuncStmt::Empty) {
        zero_const
    } else {
        b.load_local_int(status_slot, span)
    };

    let mut lit_dedup = FxHashMap::default();
    let empty_lit = if bytes_vars
        .iter()
        .any(|v| matches!(v.origin, FuncBytesOrigin::Local(_)))
    {
        let idx = b.add_literal(SmallBytes::empty());
        lit_dedup.insert(SmallBytes::empty(), idx);
        Some(idx)
    } else {
        None
    };

    let mut entry_ints = Vec::with_capacity(int_vars.len());
    for var in &int_vars {
        entry_ints.push(match var.origin {
            FuncIntOrigin::Local(_) => zero_const,
            _ => b.load_local_int(var.slot, span),
        });
    }
    let mut entry_bytes = Vec::with_capacity(bytes_vars.len());
    for var in &bytes_vars {
        entry_bytes.push(match var.origin {
            FuncBytesOrigin::Local(_) => {
                b.const_bytes(empty_lit.expect("empty literal allocated"), span)
            }
            _ => b.load_local_bytes(var.slot, span),
        });
    }

    let scratch_unsafe = plan.has_loops || count_scratch_uses(&plan.body) > 24;
    let mut ctx = FuncLowerCtx {
        b: &mut b,
        unit,
        int_vars: &int_vars,
        int_index: &int_index,
        pos_int_index: &pos_int_index,
        arg_count_idx,
        int_dirty_idx: &int_dirty_idx,
        bytes_vars: &bytes_vars,
        bytes_index: &bytes_index,
        pos_bytes_index: &pos_bytes_index,
        bytes_dirty_idx: &bytes_dirty_idx,
        dirty_slots: &dirty_slots,
        arith_word_assoc_exists: &plan.arith_word_assoc_exists,
        arith_word_always_one: &plan.arith_word_always_one,
        array_base,
        has_loops: plan.has_loops,
        has_fallible: plan.has_fallible_arith,
        scratch_unsafe,
        return_bb,
        expected_epoch,
        deopt_fallback,
        deopt_loop,
        loop_stack: Vec::new(),
        span,
        lit_dedup,
        trim_pat_indices: Vec::new(),
        match_pat_raws: Vec::new(),
    };

    let return_state = ctx.add_state_params(return_bb);
    let entry_state = FuncLiveState {
        ints: entry_ints,
        bytes: entry_bytes,
        dirty: vec![zero_const; dirty_slots.len()],
        status: init_status,
    };

    if let Some(after_body) = ctx.lower_stmt(&plan.body, entry_state) {
        ctx.b.jump(return_bb, after_body.to_args());
    }

    // Return block: commit only non-local mutated variables + dirty flags + exact status.
    ctx.b.switch_to_block(return_bb);
    for (idx, var) in ctx.int_vars.iter().enumerate() {
        if var.is_global() && var.uses.written {
            ctx.b
                .store_local_int(var.slot, return_state.ints[idx], span);
        }
    }
    for (idx, var) in ctx.bytes_vars.iter().enumerate() {
        if var.is_global() && var.written {
            ctx.b
                .store_local_bytes(var.slot, return_state.bytes[idx], span);
        }
    }
    for (di, &slot) in ctx.dirty_slots.iter().enumerate() {
        ctx.b.store_local_int(slot, return_state.dirty[di], span);
    }
    ctx.b
        .store_local_int(status_slot, return_state.status, span);
    ctx.b.store_local_int(body_ran_slot, one_const, span);
    let ok_status = ctx.b.int_to_status(one_const, span);
    ctx.b.ret(ok_status);

    let trim_pat_indices = ctx.trim_pat_indices;
    let match_pat_raws = ctx.match_pat_raws;

    let mir = b.build_verified().ok()?;
    let layout = FuncSlotLayout {
        int_vars,
        bytes_vars,
        array_vars: plan.array_vars.clone(),
        assoc_vars: plan.assoc_vars.clone(),
        epoch_slot,
        status_slot,
        body_ran_slot,
        total_local_slots,
        max_pos_arg: plan.max_pos_arg,
        has_bytes_len: plan.has_bytes_len,
        has_array_index_get: plan.has_array_index_get,
        has_assoc_get: plan.has_assoc_get,
        has_assoc_set: plan.has_assoc_set,
        has_local_decl: plan.has_local_decl,
        checked_builtins: plan.checked_builtins.clone(),
        unquoted_args: plan.unquoted_args,
        trim_pat_indices,
        match_pat_raws,
    };
    Some((mir, layout))
}

impl FuncLowerCtx<'_> {
    pub(super) fn add_state_params(&mut self, bb: MirBlockId) -> FuncLiveState {
        let ints = (0..self.int_vars.len())
            .map(|_| self.b.add_block_param(bb, MirTy::Int64))
            .collect();
        let bytes = (0..self.bytes_vars.len())
            .map(|_| self.b.add_block_param(bb, MirTy::Bytes))
            .collect();
        let dirty = (0..self.dirty_slots.len())
            .map(|_| self.b.add_block_param(bb, MirTy::Int64))
            .collect();
        let status = self.b.add_block_param(bb, MirTy::Int64);
        FuncLiveState {
            ints,
            bytes,
            dirty,
            status,
        }
    }

    pub(super) fn mark_int_dirty(&mut self, idx: usize, dirty: &mut [MirVal]) {
        if let Some(di) = self.int_dirty_idx[idx] {
            dirty[di] = self.b.const_int(1, self.span);
        }
    }

    pub(super) fn mark_bytes_dirty(&mut self, idx: usize, dirty: &mut [MirVal]) {
        if let Some(di) = self.bytes_dirty_idx[idx] {
            dirty[di] = self.b.const_int(1, self.span);
        }
    }

    pub(super) fn intern_literal(&mut self, bytes: &SmallBytes) -> u32 {
        if let Some(&idx) = self.lit_dedup.get(bytes) {
            return idx;
        }
        let idx = self.b.add_literal(bytes.clone());
        self.lit_dedup.insert(bytes.clone(), idx);
        idx
    }

    pub(super) fn register_trim_pattern(&mut self, pat: &CompiledPattern) -> u32 {
        let idx = self.b.add_pattern(pat.clone());
        self.trim_pat_indices.push(idx as usize);
        idx
    }

    pub(super) fn register_match_pattern(
        &mut self,
        pat: &CompiledPattern,
        raw: &SmallBytes,
    ) -> u32 {
        let idx = self.b.add_pattern(pat.clone());
        self.match_pat_raws.push((idx as usize, raw.clone()));
        idx
    }

    pub(super) fn bool_to_status_i64(&mut self, cond: MirVal) -> MirVal {
        let t_bb = self.b.create_block();
        let f_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let res = self.b.add_block_param(merge_bb, MirTy::Int64);
        self.b.branch(cond, t_bb, vec![], f_bb, vec![]);
        self.b.switch_to_block(t_bb);
        let zero = self.b.const_int(0, self.span);
        self.b.jump(merge_bb, vec![zero]);
        self.b.switch_to_block(f_bb);
        let one = self.b.const_int(1, self.span);
        self.b.jump(merge_bb, vec![one]);
        self.b.switch_to_block(merge_bb);
        res
    }

    pub(super) fn bool_to_i64(&mut self, cond: MirVal) -> MirVal {
        let t_bb = self.b.create_block();
        let f_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let res = self.b.add_block_param(merge_bb, MirTy::Int64);
        self.b.branch(cond, t_bb, vec![], f_bb, vec![]);
        self.b.switch_to_block(t_bb);
        let one = self.b.const_int(1, self.span);
        self.b.jump(merge_bb, vec![one]);
        self.b.switch_to_block(f_bb);
        let zero = self.b.const_int(0, self.span);
        self.b.jump(merge_bb, vec![zero]);
        self.b.switch_to_block(merge_bb);
        res
    }

    pub(super) fn lower_stmt(
        &mut self,
        stmt: &FuncStmt,
        mut live: FuncLiveState,
    ) -> Option<FuncLiveState> {
        match stmt {
            FuncStmt::Empty => Some(live),
            FuncStmt::Seq(items) => {
                for item in items {
                    live = self.lower_stmt(item, live)?;
                }
                Some(live)
            }
            FuncStmt::Arith(aid) => {
                let val = self.lower_arith_val(*aid, &mut live)?;
                let zero = self.b.const_int(0, self.span);
                let truthy = self.b.icmp(CmpOp::Ne, val, zero, self.span);
                live.status = self.bool_to_status_i64(truthy);
                Some(live)
            }
            FuncStmt::Cond(cond) => {
                let (flag, mut after) = self.lower_cond(cond, live)?;
                after.status = self.bool_to_status_i64(flag);
                Some(after)
            }
            FuncStmt::IntAssign { dst, expr } => {
                let (val, mut after) = self.lower_int_expr(expr, live)?;
                after.ints[*dst] = val;
                self.mark_int_dirty(*dst, &mut after.dirty);
                after.status = self.b.const_int(0, self.span);
                Some(after)
            }
            FuncStmt::BytesAssign { dst, expr } => {
                let needs_copy = self.bytes_expr_needs_copy(expr);
                let (raw_val, mut after) = self.lower_bytes_expr(expr, live)?;
                let final_val = if needs_copy {
                    self.b
                        .bytes_copy(raw_val, self.bytes_vars[*dst].slot, self.span)
                } else {
                    raw_val
                };
                after.bytes[*dst] = final_val;
                self.mark_bytes_dirty(*dst, &mut after.dirty);
                after.status = self.b.const_int(0, self.span);
                Some(after)
            }
            FuncStmt::AssocSet {
                assoc_slot,
                var_sym,
                key,
                val,
            } => {
                let (k, live1) = self.lower_bytes_expr(key, live)?;
                let (v, mut live2) = self.lower_bytes_expr(val, live1)?;
                self.b.assoc_set(*var_sym, k, v, *assoc_slot, self.span);
                live2.status = self.b.const_int(0, self.span);
                Some(live2)
            }
            FuncStmt::If {
                branches,
                else_body,
            } => self.lower_if(branches, else_body.as_deref(), live),
            FuncStmt::Case { scrutinee, arms } => self.lower_case(scrutinee, arms, live),
            FuncStmt::Loop { kind, body } => self.lower_loop(kind, body, live),
            FuncStmt::And { first, second } => self.lower_short_circuit(first, second, true, live),
            FuncStmt::Or { first, second } => self.lower_short_circuit(first, second, false, live),
            FuncStmt::Not(inner) => {
                let mut after = self.lower_stmt(inner, live)?;
                let zero = self.b.const_int(0, self.span);
                let was_ok = self.b.icmp(CmpOp::Eq, after.status, zero, self.span);
                after.status = self.bool_to_i64(was_ok);
                Some(after)
            }
            FuncStmt::SetStatus(code) => {
                live.status = self.b.const_int(*code, self.span);
                Some(live)
            }
            FuncStmt::Return(opt_expr) => {
                let (ret_status, after) = match opt_expr {
                    None => (live.status, live),
                    Some(expr) => self.lower_int_expr(expr, live)?,
                };
                self.b
                    .jump(self.return_bb, after.to_args_with_status(ret_status));
                None
            }
            FuncStmt::Break => {
                let after_bb = self.loop_stack.last()?.after_bb;
                let zero = self.b.const_int(0, self.span);
                self.b.jump(after_bb, live.to_args_with_status(zero));
                None
            }
            FuncStmt::Continue => {
                let latch_bb = self.loop_stack.last()?.latch_bb;
                let zero = self.b.const_int(0, self.span);
                self.b.jump(latch_bb, live.to_args_with_status(zero));
                None
            }
            FuncStmt::DeoptFallback => {
                let one = self.b.const_int(1, self.span);
                let bad_epoch = self.b.iadd(self.expected_epoch, one, self.span);
                self.b
                    .guard_epoch(bad_epoch, self.deopt_fallback, self.span);
                self.b.jump(self.return_bb, live.to_args());
                None
            }
        }
    }

    fn bytes_expr_needs_copy(&self, expr: &FuncBytesExpr) -> bool {
        if !self.has_loops && !self.scratch_unsafe {
            return false;
        }
        match expr {
            FuncBytesExpr::Literal(_) => false,
            FuncBytesExpr::Var(idx) => self.bytes_vars[*idx].written,
            FuncBytesExpr::Trim { .. } => self.has_fallible,
            FuncBytesExpr::ArrayGet { .. }
            | FuncBytesExpr::AssocGet { .. }
            | FuncBytesExpr::IntToStr(_) => true,
        }
    }

    fn lower_if(
        &mut self,
        branches: &[(FuncCond, FuncStmt)],
        else_body: Option<&FuncStmt>,
        mut cur: FuncLiveState,
    ) -> Option<FuncLiveState> {
        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb);
        let mut any_fallthrough = false;

        for (cond, body) in branches {
            let (flag, after_cond) = self.lower_cond(cond, cur)?;
            let then_bb = self.b.create_block();
            let next_bb = self.b.create_block();
            self.b.branch(flag, then_bb, vec![], next_bb, vec![]);

            self.b.switch_to_block(then_bb);
            let mut then_live = after_cond.clone();
            then_live.status = self.b.const_int(0, self.span);
            if let Some(after_then) = self.lower_stmt(body, then_live) {
                self.b.jump(merge_bb, after_then.to_args());
                any_fallthrough = true;
            }

            self.b.switch_to_block(next_bb);
            cur = after_cond;
            cur.status = self.b.const_int(1, self.span);
        }

        if let Some(eb) = else_body {
            if let Some(after_else) = self.lower_stmt(eb, cur) {
                self.b.jump(merge_bb, after_else.to_args());
                any_fallthrough = true;
            }
        } else {
            let zero = self.b.const_int(0, self.span);
            self.b.jump(merge_bb, cur.to_args_with_status(zero));
            any_fallthrough = true;
        }

        if any_fallthrough {
            self.b.switch_to_block(merge_bb);
            Some(merge_state)
        } else {
            self.b.switch_to_block(merge_bb);
            self.b.jump(self.return_bb, merge_state.to_args());
            None
        }
    }

    fn lower_short_circuit(
        &mut self,
        first: &FuncStmt,
        second: &FuncStmt,
        run_second_on_ok: bool,
        live: FuncLiveState,
    ) -> Option<FuncLiveState> {
        let after_first = self.lower_stmt(first, live)?;
        let rhs_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb);

        let zero = self.b.const_int(0, self.span);
        let is_ok = self.b.icmp(CmpOp::Eq, after_first.status, zero, self.span);
        if run_second_on_ok {
            self.b
                .branch(is_ok, rhs_bb, vec![], merge_bb, after_first.to_args());
        } else {
            self.b
                .branch(is_ok, merge_bb, after_first.to_args(), rhs_bb, vec![]);
        }

        self.b.switch_to_block(rhs_bb);
        if let Some(after_second) = self.lower_stmt(second, after_first) {
            self.b.jump(merge_bb, after_second.to_args());
        }

        self.b.switch_to_block(merge_bb);
        Some(merge_state)
    }
}

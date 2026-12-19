//! Structured statement, condition, and expression SSA MIR lowering for Forge OSR loops.

use osh_core::{ArrayBase, SmallBytes, Span, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, HirUnit, ParamOp, WordPart,
};
use osh_mir::{
    CmpOp, CompiledPattern, DeoptPointId, LocalSlot, MirBlockId, MirBuilder, MirTy, MirVal,
};
use rustc_hash::FxHashMap;

use crate::osr::plan::{OsrBytesExpr, OsrBytesVar, OsrCond, OsrIntExpr, OsrIntVar, OsrStmt};

/// SSA values live across control-flow merges inside a lowered OSR loop body.
#[derive(Clone)]
pub(super) struct LiveState {
    pub(super) ints: Vec<MirVal>,
    pub(super) bytes: Vec<MirVal>,
    pub(super) dirty: Vec<MirVal>,
    pub(super) status: MirVal,
    pub(super) iter: Option<MirVal>,
    pub(super) rem: Option<MirVal>,
}

impl LiveState {
    pub(super) fn to_args(&self, include_rem: bool) -> Vec<MirVal> {
        let cap = self.ints.len()
            + self.bytes.len()
            + self.dirty.len()
            + 1
            + usize::from(self.iter.is_some())
            + usize::from(include_rem && self.rem.is_some());
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.ints);
        out.extend_from_slice(&self.bytes);
        out.extend_from_slice(&self.dirty);
        out.push(self.status);
        if let Some(it) = self.iter {
            out.push(it);
        }
        if include_rem && let Some(r) = self.rem {
            out.push(r);
        }
        out
    }

    pub(super) fn to_args_with_status(&self, status: MirVal, include_rem: bool) -> Vec<MirVal> {
        let mut clone = self.clone();
        clone.status = status;
        clone.to_args(include_rem)
    }
}

pub(super) struct MirLowerCtx<'a> {
    pub(super) b: &'a mut MirBuilder,
    pub(super) unit: &'a HirUnit,
    pub(super) int_vars: &'a [OsrIntVar],
    pub(super) int_index: &'a FxHashMap<Symbol, usize>,
    pub(super) int_dirty_idx: &'a [Option<usize>],
    pub(super) bytes_vars: &'a [OsrBytesVar],
    pub(super) bytes_index: &'a FxHashMap<Symbol, usize>,
    pub(super) bytes_dirty_idx: &'a [Option<usize>],
    pub(super) dirty_slots: &'a [LocalSlot],
    pub(super) array_base: ArrayBase,
    pub(super) has_fallible: bool,
    /// Unquoted inlined-call arguments undergo field splitting or globbing.
    pub(super) args_split: bool,
    pub(super) has_iter: bool,
    pub(super) has_inner_rem: bool,
    pub(super) latch_bb: MirBlockId,
    pub(super) exit_bb: MirBlockId,
    pub(super) expected_epoch: MirVal,
    pub(super) deopt_header: DeoptPointId,
    pub(super) span: Span,
    pub(super) lit_dedup: FxHashMap<SmallBytes, u32>,
    pub(super) trim_pat_indices: Vec<usize>,
    pub(super) match_pat_raws: Vec<(usize, SmallBytes)>,
}

impl MirLowerCtx<'_> {
    pub(super) fn add_state_params(&mut self, bb: MirBlockId, include_rem: bool) -> LiveState {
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
        let iter = self
            .has_iter
            .then(|| self.b.add_block_param(bb, MirTy::Int64));
        let rem =
            (include_rem && self.has_inner_rem).then(|| self.b.add_block_param(bb, MirTy::Int64));
        LiveState {
            ints,
            bytes,
            dirty,
            status,
            iter,
            rem,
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

    fn register_trim_pattern(&mut self, pat: &CompiledPattern) -> u32 {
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

    /// Lowers a structured `OsrStmt`. Returns `Some(live)` if control can fall through,
    /// or `None` if all paths terminated with `break` or `continue`.
    pub(super) fn lower_stmt(&mut self, stmt: &OsrStmt, mut live: LiveState) -> Option<LiveState> {
        match stmt {
            OsrStmt::Empty => Some(live),
            OsrStmt::Seq(items) => {
                for item in items {
                    live = self.lower_stmt(item, live)?;
                }
                Some(live)
            }
            OsrStmt::Arith(arith_id) => {
                let val =
                    self.lower_arith_val(*arith_id, &mut live.ints, &live.bytes, &mut live.dirty)?;
                let zero = self.b.const_int(0, self.span);
                let truthy = self.b.icmp(CmpOp::Ne, val, zero, self.span);
                live.status = self.bool_to_status_i64(truthy);
                Some(live)
            }
            OsrStmt::Cond(cond) => {
                let (flag, mut after) = self.lower_cond(cond, live)?;
                after.status = self.bool_to_status_i64(flag);
                Some(after)
            }
            OsrStmt::IntAssign { dst, expr } => {
                let (val, mut after) = self.lower_int_expr(expr, live)?;
                after.ints[*dst] = val;
                self.mark_int_dirty(*dst, &mut after.dirty);
                after.status = self.b.const_int(0, self.span);
                Some(after)
            }
            OsrStmt::BytesAssign { dst, expr } => {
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
            OsrStmt::AssocSet {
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
            OsrStmt::If {
                branches,
                else_body,
            } => self.lower_if(branches, else_body.as_deref(), live),
            OsrStmt::And { first, second } => self.lower_short_circuit(first, second, true, live),
            OsrStmt::Or { first, second } => self.lower_short_circuit(first, second, false, live),
            OsrStmt::Not(inner) => {
                let mut after = self.lower_stmt(inner, live)?;
                let zero = self.b.const_int(0, self.span);
                let was_ok = self.b.icmp(CmpOp::Eq, after.status, zero, self.span);
                after.status = self.bool_to_i64(was_ok);
                Some(after)
            }
            OsrStmt::Break => {
                let zero = self.b.const_int(0, self.span);
                let args = live.to_args_with_status(zero, false);
                self.b.jump(self.exit_bb, args);
                None
            }
            OsrStmt::Continue => {
                let zero = self.b.const_int(0, self.span);
                let args = live.to_args_with_status(zero, true);
                self.b.jump(self.latch_bb, args);
                None
            }
            OsrStmt::InlineCall(call) => {
                crate::osr::inline_call::lower_inline_call(self, call, live)
            }
        }
    }

    fn bytes_expr_needs_copy(&self, expr: &OsrBytesExpr) -> bool {
        match expr {
            OsrBytesExpr::Literal(_) => false,
            OsrBytesExpr::Var(idx) => self.bytes_vars[*idx].written,
            OsrBytesExpr::Trim { .. } => self.has_fallible,
            OsrBytesExpr::ArrayGet { .. }
            | OsrBytesExpr::AssocGet { .. }
            | OsrBytesExpr::IntToStr(_)
            | OsrBytesExpr::Concat(_) => true,
        }
    }

    fn lower_if(
        &mut self,
        branches: &[(OsrCond, OsrStmt)],
        else_body: Option<&OsrStmt>,
        mut cur: LiveState,
    ) -> Option<LiveState> {
        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb, true);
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
                self.b.jump(merge_bb, after_then.to_args(true));
                any_fallthrough = true;
            }

            self.b.switch_to_block(next_bb);
            cur = after_cond;
            cur.status = self.b.const_int(1, self.span);
        }

        if let Some(eb) = else_body {
            if let Some(after_else) = self.lower_stmt(eb, cur) {
                self.b.jump(merge_bb, after_else.to_args(true));
                any_fallthrough = true;
            }
        } else {
            let zero = self.b.const_int(0, self.span);
            self.b.jump(merge_bb, cur.to_args_with_status(zero, true));
            any_fallthrough = true;
        }

        if any_fallthrough {
            self.b.switch_to_block(merge_bb);
            Some(merge_state)
        } else {
            // Keep unreachable merge block well-terminated for `verify_mir`.
            self.b.switch_to_block(merge_bb);
            self.b.jump(self.exit_bb, merge_state.to_args(false));
            None
        }
    }

    fn lower_short_circuit(
        &mut self,
        first: &OsrStmt,
        second: &OsrStmt,
        run_second_on_true: bool,
        live: LiveState,
    ) -> Option<LiveState> {
        let after_first = self.lower_stmt(first, live)?;
        let rhs_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb, true);

        let zero = self.b.const_int(0, self.span);
        let is_ok = self.b.icmp(CmpOp::Eq, after_first.status, zero, self.span);
        if run_second_on_true {
            self.b
                .branch(is_ok, rhs_bb, vec![], merge_bb, after_first.to_args(true));
        } else {
            self.b
                .branch(is_ok, merge_bb, after_first.to_args(true), rhs_bb, vec![]);
        }

        self.b.switch_to_block(rhs_bb);
        if let Some(after_second) = self.lower_stmt(second, after_first) {
            self.b.jump(merge_bb, after_second.to_args(true));
        }

        self.b.switch_to_block(merge_bb);
        Some(merge_state)
    }

    pub(super) fn lower_cond(
        &mut self,
        cond: &OsrCond,
        mut live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        match cond {
            OsrCond::Arith(aid) => {
                let flag =
                    self.lower_arith_cond(*aid, &mut live.ints, &live.bytes, &mut live.dirty)?;
                Some((flag, live))
            }
            OsrCond::Not(inner) => {
                let (flag, after) = self.lower_cond(inner, live)?;
                let inv = self.b.bool_not(flag, self.span);
                Some((inv, after))
            }
            OsrCond::And(lhs, rhs) => self.lower_cond_short_circuit(lhs, rhs, true, live),
            OsrCond::Or(lhs, rhs) => self.lower_cond_short_circuit(lhs, rhs, false, live),
            OsrCond::IntCmp { op, lhs, rhs } => {
                let (l, live1) = self.lower_int_expr(lhs, live)?;
                let (r, live2) = self.lower_int_expr(rhs, live1)?;
                let flag = self.b.icmp(*op, l, r, self.span);
                Some((flag, live2))
            }
            OsrCond::BytesNonEmpty(expr) => {
                let (val, after) = self.lower_bytes_expr(expr, live)?;
                let len = self.b.bytes_len(val, self.span);
                let zero = self.b.const_int(0, self.span);
                let flag = self.b.icmp(CmpOp::Ne, len, zero, self.span);
                Some((flag, after))
            }
            OsrCond::BytesEmpty(expr) => {
                let (val, after) = self.lower_bytes_expr(expr, live)?;
                let len = self.b.bytes_len(val, self.span);
                let zero = self.b.const_int(0, self.span);
                let flag = self.b.icmp(CmpOp::Eq, len, zero, self.span);
                Some((flag, after))
            }
            OsrCond::BytesEq { lhs, rhs, negated } => {
                let (l, live1) = self.lower_bytes_expr(lhs, live)?;
                let (r, live2) = self.lower_bytes_expr(rhs, live1)?;
                let mut flag = self.b.bytes_eq(l, r, self.span);
                if *negated {
                    flag = self.b.bool_not(flag, self.span);
                }
                Some((flag, live2))
            }
            OsrCond::PatternMatch {
                src,
                pattern,
                raw_pattern,
                negated,
            } => {
                let (s, after) = self.lower_bytes_expr(src, live)?;
                let pidx = self.register_match_pattern(pattern, raw_pattern);
                let mut flag = self.b.pattern_match(s, pidx, self.span);
                if *negated {
                    flag = self.b.bool_not(flag, self.span);
                }
                Some((flag, after))
            }
        }
    }

    fn lower_cond_short_circuit(
        &mut self,
        lhs: &OsrCond,
        rhs: &OsrCond,
        is_and: bool,
        live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        let (lflag, live1) = self.lower_cond(lhs, live)?;
        let rhs_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb, true);
        let res_flag = self.b.add_block_param(merge_bb, MirTy::Bool);

        let mut short_args = live1.to_args(true);
        short_args.push(lflag);
        if is_and {
            self.b.branch(lflag, rhs_bb, vec![], merge_bb, short_args);
        } else {
            self.b.branch(lflag, merge_bb, short_args, rhs_bb, vec![]);
        }

        self.b.switch_to_block(rhs_bb);
        let (rflag, live2) = self.lower_cond(rhs, live1)?;
        let mut rhs_args = live2.to_args(true);
        rhs_args.push(rflag);
        self.b.jump(merge_bb, rhs_args);

        self.b.switch_to_block(merge_bb);
        Some((res_flag, merge_state))
    }

    pub(super) fn lower_int_expr(
        &mut self,
        expr: &OsrIntExpr,
        mut live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        match expr {
            OsrIntExpr::Const(n) => Some((self.b.const_int(*n, self.span), live)),
            OsrIntExpr::Var(idx) => Some((live.ints[*idx], live)),
            OsrIntExpr::Arith(aid) => {
                let v = self.lower_arith_val(*aid, &mut live.ints, &live.bytes, &mut live.dirty)?;
                Some((v, live))
            }
            OsrIntExpr::BytesLen(inner) => {
                let (bval, after) = self.lower_bytes_expr(inner, live)?;
                let len = self.b.bytes_len(bval, self.span);
                Some((len, after))
            }
        }
    }

    pub(super) fn lower_bytes_expr(
        &mut self,
        expr: &OsrBytesExpr,
        live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        match expr {
            OsrBytesExpr::Literal(bytes) => {
                let lit_idx = self.intern_literal(bytes);
                let v = self.b.const_bytes(lit_idx, self.span);
                Some((v, live))
            }
            OsrBytesExpr::Var(idx) => Some((live.bytes[*idx], live)),
            OsrBytesExpr::Trim {
                src,
                side,
                longest,
                pattern,
            } => {
                let pidx = self.register_trim_pattern(pattern);
                let trimmed = self
                    .b
                    .trim_fast(live.bytes[*src], pidx, *side, *longest, self.span);
                Some((trimmed, live))
            }
            OsrBytesExpr::ArrayGet { arr_slot, index } => {
                let (idx_val, after) = self.lower_int_expr(index, live)?;
                let one_based = matches!(self.array_base, ArrayBase::OneBased);
                let elem = self.b.array_get(*arr_slot, idx_val, one_based, self.span);
                Some((elem, after))
            }
            OsrBytesExpr::AssocGet {
                assoc_slot,
                var_sym,
                key,
            } => {
                let (k, after) = self.lower_bytes_expr(key, live)?;
                let val = self.b.assoc_get(*var_sym, k, *assoc_slot, self.span);
                Some((val, after))
            }
            OsrBytesExpr::IntToStr(inner) => {
                let (n, after) = self.lower_int_expr(inner, live)?;
                Some((self.b.int_to_bytes(n, self.span), after))
            }
            OsrBytesExpr::Concat(parts) => {
                let (first, rest) = parts.split_first()?;
                let (mut acc, mut cur) = self.lower_bytes_expr(first, live)?;
                for part in rest {
                    let (v, next) = self.lower_bytes_expr(part, cur)?;
                    acc = self.b.bytes_concat(acc, v, self.span);
                    cur = next;
                }
                Some((acc, cur))
            }
        }
    }

    pub(super) fn lower_arith_cond(
        &mut self,
        id: ArithId,
        cur_ints: &mut [MirVal],
        cur_bytes: &[MirVal],
        cur_dirty: &mut [MirVal],
    ) -> Option<MirVal> {
        if let ArithExpr::Binary { op, lhs, rhs } = self.unit.arith(id)?.0
            && let Some(cmp) = binop_to_cmp(op)
        {
            let l = self.lower_arith_val(lhs, cur_ints, cur_bytes, cur_dirty)?;
            let r = self.lower_arith_val(rhs, cur_ints, cur_bytes, cur_dirty)?;
            return Some(self.b.icmp(cmp, l, r, self.span));
        }
        let v = self.lower_arith_val(id, cur_ints, cur_bytes, cur_dirty)?;
        let zero = self.b.const_int(0, self.span);
        Some(self.b.icmp(CmpOp::Ne, v, zero, self.span))
    }

    pub(super) fn lower_arith_val(
        &mut self,
        id: ArithId,
        cur_ints: &mut [MirVal],
        cur_bytes: &[MirVal],
        cur_dirty: &mut [MirVal],
    ) -> Option<MirVal> {
        match self.unit.arith(id)?.0 {
            ArithExpr::Int(n) => Some(self.b.const_int(n, self.span)),
            ArithExpr::Var(sym) => Some(cur_ints[*self.int_index.get(&sym)?]),
            ArithExpr::Word(wid) => {
                let word = &self.unit.word(wid)?.0;
                if word.parts.len() != 1 {
                    return None;
                }
                let part = match &word.parts[0] {
                    WordPart::DoubleQuoted(inner) if inner.len() == 1 => &inner[0],
                    other => other,
                };
                match part {
                    WordPart::Literal { bytes, .. } => {
                        let n = std::str::from_utf8(bytes.as_bytes())
                            .ok()?
                            .trim()
                            .parse::<i64>()
                            .ok()?;
                        Some(self.b.const_int(n, self.span))
                    }
                    WordPart::Param(p) => {
                        let osh_hir::ParamTarget::Named(sym) = p.target else {
                            return None;
                        };
                        if matches!(p.op, ParamOp::Length) {
                            let b = cur_bytes[*self.bytes_index.get(&sym)?];
                            Some(self.b.bytes_len(b, self.span))
                        } else {
                            Some(cur_ints[*self.int_index.get(&sym)?])
                        }
                    }
                    _ => None,
                }
            }
            ArithExpr::Unary { op, expr } => {
                let v = self.lower_arith_val(expr, cur_ints, cur_bytes, cur_dirty)?;
                match op {
                    ArithUnaryOp::Plus => Some(v),
                    ArithUnaryOp::Neg => {
                        let z = self.b.const_int(0, self.span);
                        Some(self.b.isub(z, v, self.span))
                    }
                    ArithUnaryOp::BitNot => {
                        let neg1 = self.b.const_int(-1, self.span);
                        Some(self.b.isub(neg1, v, self.span))
                    }
                    ArithUnaryOp::LogNot => {
                        let z = self.b.const_int(0, self.span);
                        let cmp = self.b.icmp(CmpOp::Eq, v, z, self.span);
                        Some(self.bool_to_i64(cmp))
                    }
                }
            }
            ArithExpr::Binary {
                op: op @ (ArithBinOp::LogAnd | ArithBinOp::LogOr),
                lhs,
                rhs,
            } => {
                let is_and = matches!(op, ArithBinOp::LogAnd);
                let l = self.lower_arith_val(lhs, cur_ints, cur_bytes, cur_dirty)?;
                let zero = self.b.const_int(0, self.span);
                let l_true = self.b.icmp(CmpOp::Ne, l, zero, self.span);
                let rhs_bb = self.b.create_block();
                let merge_bb = self.b.create_block();
                let merge_ints: Vec<MirVal> = (0..cur_ints.len())
                    .map(|_| self.b.add_block_param(merge_bb, MirTy::Int64))
                    .collect();
                let merge_dirty: Vec<MirVal> = (0..cur_dirty.len())
                    .map(|_| self.b.add_block_param(merge_bb, MirTy::Int64))
                    .collect();
                let res_param = self.b.add_block_param(merge_bb, MirTy::Int64);

                let short_val = self.b.const_int(i64::from(!is_and), self.span);
                let mut short_args = Vec::with_capacity(cur_ints.len() + cur_dirty.len() + 1);
                short_args.extend_from_slice(cur_ints);
                short_args.extend_from_slice(cur_dirty);
                short_args.push(short_val);
                if is_and {
                    self.b.branch(l_true, rhs_bb, vec![], merge_bb, short_args);
                } else {
                    self.b.branch(l_true, merge_bb, short_args, rhs_bb, vec![]);
                }

                self.b.switch_to_block(rhs_bb);
                let mut rhs_ints = cur_ints.to_vec();
                let mut rhs_dirty = cur_dirty.to_vec();
                let r = self.lower_arith_val(rhs, &mut rhs_ints, cur_bytes, &mut rhs_dirty)?;
                let rz = self.b.const_int(0, self.span);
                let r_true = self.b.icmp(CmpOp::Ne, r, rz, self.span);
                let r_i64 = self.bool_to_i64(r_true);
                rhs_ints.extend_from_slice(&rhs_dirty);
                rhs_ints.push(r_i64);
                self.b.jump(merge_bb, rhs_ints);

                self.b.switch_to_block(merge_bb);
                cur_ints.copy_from_slice(&merge_ints);
                cur_dirty.copy_from_slice(&merge_dirty);
                Some(res_param)
            }
            ArithExpr::Binary { op, lhs, rhs } => {
                let l = self.lower_arith_val(lhs, cur_ints, cur_bytes, cur_dirty)?;
                let r = self.lower_arith_val(rhs, cur_ints, cur_bytes, cur_dirty)?;
                match op {
                    ArithBinOp::Add => Some(self.b.iadd(l, r, self.span)),
                    ArithBinOp::Sub => Some(self.b.isub(l, r, self.span)),
                    ArithBinOp::Mul => Some(self.b.imul(l, r, self.span)),
                    ArithBinOp::Div => Some(self.b.idiv(l, r, self.span)),
                    ArithBinOp::Rem => {
                        let q = self.b.idiv(l, r, self.span);
                        let prod = self.b.imul(q, r, self.span);
                        Some(self.b.isub(l, prod, self.span))
                    }
                    other => {
                        let cmp = binop_to_cmp(other)?;
                        let c = self.b.icmp(cmp, l, r, self.span);
                        Some(self.bool_to_i64(c))
                    }
                }
            }
            ArithExpr::Assign {
                op,
                target,
                index: None,
                value,
            } => {
                let rhs = self.lower_arith_val(value, cur_ints, cur_bytes, cur_dirty)?;
                let idx = *self.int_index.get(&target)?;
                let lhs = cur_ints[idx];
                let res = match op {
                    ArithAssignOp::Assign => rhs,
                    ArithAssignOp::AddAssign => self.b.iadd(lhs, rhs, self.span),
                    ArithAssignOp::SubAssign => self.b.isub(lhs, rhs, self.span),
                    ArithAssignOp::MulAssign => self.b.imul(lhs, rhs, self.span),
                    ArithAssignOp::DivAssign => self.b.idiv(lhs, rhs, self.span),
                    ArithAssignOp::RemAssign => {
                        let q = self.b.idiv(lhs, rhs, self.span);
                        let prod = self.b.imul(q, rhs, self.span);
                        self.b.isub(lhs, prod, self.span)
                    }
                    _ => return None,
                };
                cur_ints[idx] = res;
                self.mark_int_dirty(idx, cur_dirty);
                Some(res)
            }
            ArithExpr::PreInc { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let one = self.b.const_int(1, self.span);
                let next = self.b.iadd(cur_ints[idx], one, self.span);
                cur_ints[idx] = next;
                self.mark_int_dirty(idx, cur_dirty);
                Some(next)
            }
            ArithExpr::PreDec { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let one = self.b.const_int(1, self.span);
                let next = self.b.isub(cur_ints[idx], one, self.span);
                cur_ints[idx] = next;
                self.mark_int_dirty(idx, cur_dirty);
                Some(next)
            }
            ArithExpr::PostInc { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let old = cur_ints[idx];
                let one = self.b.const_int(1, self.span);
                cur_ints[idx] = self.b.iadd(old, one, self.span);
                self.mark_int_dirty(idx, cur_dirty);
                Some(old)
            }
            ArithExpr::PostDec { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let old = cur_ints[idx];
                let one = self.b.const_int(1, self.span);
                cur_ints[idx] = self.b.isub(old, one, self.span);
                self.mark_int_dirty(idx, cur_dirty);
                Some(old)
            }
            ArithExpr::Comma { lhs, rhs } => {
                let _ = self.lower_arith_val(lhs, cur_ints, cur_bytes, cur_dirty)?;
                self.lower_arith_val(rhs, cur_ints, cur_bytes, cur_dirty)
            }
            _ => None,
        }
    }

    pub(super) fn bool_to_i64(&mut self, cond: MirVal) -> MirVal {
        self.bool_to_int_pair(cond, 1, 0)
    }

    pub(super) fn bool_to_status_i64(&mut self, cond: MirVal) -> MirVal {
        self.bool_to_int_pair(cond, 0, 1)
    }

    fn bool_to_int_pair(&mut self, cond: MirVal, on_true: i64, on_false: i64) -> MirVal {
        let t_bb = self.b.create_block();
        let f_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let res = self.b.add_block_param(merge_bb, MirTy::Int64);
        self.b.branch(cond, t_bb, vec![], f_bb, vec![]);
        self.b.switch_to_block(t_bb);
        let tv = self.b.const_int(on_true, self.span);
        self.b.jump(merge_bb, vec![tv]);
        self.b.switch_to_block(f_bb);
        let fv = self.b.const_int(on_false, self.span);
        self.b.jump(merge_bb, vec![fv]);
        self.b.switch_to_block(merge_bb);
        res
    }
}

const fn binop_to_cmp(op: ArithBinOp) -> Option<CmpOp> {
    match op {
        ArithBinOp::Eq => Some(CmpOp::Eq),
        ArithBinOp::Ne => Some(CmpOp::Ne),
        ArithBinOp::Lt => Some(CmpOp::Lt),
        ArithBinOp::Le => Some(CmpOp::Le),
        ArithBinOp::Gt => Some(CmpOp::Gt),
        ArithBinOp::Ge => Some(CmpOp::Ge),
        _ => None,
    }
}

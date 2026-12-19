//! Expression, condition, and arithmetic SSA MIR lowering for Whole-Function Tier-2 Forge JIT.

use osh_core::ArrayBase;
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, ParamOp, ParamTarget,
    SpecialParam, WordId, WordPart,
};
use osh_mir::{CmpOp, MirTy, MirVal};

use crate::osr::func_lower::{FuncLiveState, FuncLowerCtx};
use crate::osr::func_plan::{FuncBytesExpr, FuncCond, FuncIntExpr, FuncStmt};

impl FuncLowerCtx<'_> {
    pub(super) fn lower_cond(
        &mut self,
        cond: &FuncCond,
        mut live: FuncLiveState,
    ) -> Option<(MirVal, FuncLiveState)> {
        match cond {
            FuncCond::Const(val) => {
                let z = self.b.const_int(0, self.span);
                let flag = self
                    .b
                    .icmp(if *val { CmpOp::Eq } else { CmpOp::Ne }, z, z, self.span);
                Some((flag, live))
            }
            FuncCond::Arith(aid) => {
                let flag = self.lower_arith_cond(*aid, &mut live)?;
                Some((flag, live))
            }
            FuncCond::Not(inner) => {
                let (flag, after) = self.lower_cond(inner, live)?;
                let inv = self.b.bool_not(flag, self.span);
                Some((inv, after))
            }
            FuncCond::And(lhs, rhs) => self.lower_cond_short_circuit(lhs, rhs, true, live),
            FuncCond::Or(lhs, rhs) => self.lower_cond_short_circuit(lhs, rhs, false, live),
            FuncCond::IntCmp { op, lhs, rhs } => {
                let (l, live1) = self.lower_int_expr(lhs, live)?;
                let (r, live2) = self.lower_int_expr(rhs, live1)?;
                let flag = self.b.icmp(*op, l, r, self.span);
                Some((flag, live2))
            }
            FuncCond::BytesNonEmpty(expr) => {
                let (val, after) = self.lower_bytes_expr(expr, live)?;
                let len = self.b.bytes_len(val, self.span);
                let zero = self.b.const_int(0, self.span);
                let flag = self.b.icmp(CmpOp::Ne, len, zero, self.span);
                Some((flag, after))
            }
            FuncCond::BytesEmpty(expr) => {
                let (val, after) = self.lower_bytes_expr(expr, live)?;
                let len = self.b.bytes_len(val, self.span);
                let zero = self.b.const_int(0, self.span);
                let flag = self.b.icmp(CmpOp::Eq, len, zero, self.span);
                Some((flag, after))
            }
            FuncCond::BytesEq { lhs, rhs, negated } => {
                let (l, live1) = self.lower_bytes_expr(lhs, live)?;
                let (r, live2) = self.lower_bytes_expr(rhs, live1)?;
                let mut flag = self.b.bytes_eq(l, r, self.span);
                if *negated {
                    flag = self.b.bool_not(flag, self.span);
                }
                Some((flag, live2))
            }
            FuncCond::PatternMatch {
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
        lhs: &FuncCond,
        rhs: &FuncCond,
        is_and: bool,
        live: FuncLiveState,
    ) -> Option<(MirVal, FuncLiveState)> {
        let (lflag, live1) = self.lower_cond(lhs, live)?;
        let rhs_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb);
        let res_flag = self.b.add_block_param(merge_bb, MirTy::Bool);

        let mut short_args = live1.to_args();
        short_args.push(lflag);
        if is_and {
            self.b.branch(lflag, rhs_bb, vec![], merge_bb, short_args);
        } else {
            self.b.branch(lflag, merge_bb, short_args, rhs_bb, vec![]);
        }

        self.b.switch_to_block(rhs_bb);
        let (rflag, live2) = self.lower_cond(rhs, live1)?;
        let mut rhs_args = live2.to_args();
        rhs_args.push(rflag);
        self.b.jump(merge_bb, rhs_args);

        self.b.switch_to_block(merge_bb);
        Some((res_flag, merge_state))
    }

    pub(super) fn lower_int_expr(
        &mut self,
        expr: &FuncIntExpr,
        mut live: FuncLiveState,
    ) -> Option<(MirVal, FuncLiveState)> {
        match expr {
            FuncIntExpr::Const(n) => Some((self.b.const_int(*n, self.span), live)),
            FuncIntExpr::Var(idx) => Some((live.ints[*idx], live)),
            FuncIntExpr::Arith(aid) => {
                let v = self.lower_arith_val(*aid, &mut live)?;
                Some((v, live))
            }
            FuncIntExpr::BytesLen(inner) => {
                let (bval, after) = self.lower_bytes_expr(inner, live)?;
                let len = self.b.bytes_len(bval, self.span);
                Some((len, after))
            }
            FuncIntExpr::AssocExists {
                assoc_slot,
                var_sym,
                key,
            } => {
                let (k, after) = self.lower_bytes_expr(key, live)?;
                let flag = self.b.assoc_exists(*var_sym, k, *assoc_slot, self.span);
                Some((self.bool_to_i64(flag), after))
            }
            FuncIntExpr::Status => Some((live.status, live)),
        }
    }

    pub(super) fn lower_bytes_expr(
        &mut self,
        expr: &FuncBytesExpr,
        live: FuncLiveState,
    ) -> Option<(MirVal, FuncLiveState)> {
        match expr {
            FuncBytesExpr::Literal(bytes) => {
                let lit_idx = self.intern_literal(bytes);
                Some((self.b.const_bytes(lit_idx, self.span), live))
            }
            FuncBytesExpr::Var(idx) => Some((live.bytes[*idx], live)),
            FuncBytesExpr::Trim {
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
            FuncBytesExpr::ArrayGet { arr_slot, index } => {
                let (idx_val, after) = self.lower_int_expr(index, live)?;
                let one_based = matches!(self.array_base, ArrayBase::OneBased);
                let elem = self.b.array_get(*arr_slot, idx_val, one_based, self.span);
                Some((elem, after))
            }
            FuncBytesExpr::AssocGet {
                assoc_slot,
                var_sym,
                key,
            } => {
                let (k, after) = self.lower_bytes_expr(key, live)?;
                let val = self.b.assoc_get(*var_sym, k, *assoc_slot, self.span);
                Some((val, after))
            }
            FuncBytesExpr::IntToStr(inner) => {
                let (n, after) = self.lower_int_expr(inner, live)?;
                Some((self.b.int_to_bytes(n, self.span), after))
            }
        }
    }

    pub(super) fn lower_arith_cond(
        &mut self,
        id: ArithId,
        live: &mut FuncLiveState,
    ) -> Option<MirVal> {
        if let ArithExpr::Binary { op, lhs, rhs } = self.unit.native_arith(id)?.0
            && let Some(cmp) = binop_to_cmp(op)
        {
            let l = self.lower_arith_val(lhs, live)?;
            let r = self.lower_arith_val(rhs, live)?;
            return Some(self.b.icmp(cmp, l, r, self.span));
        }
        if let ArithExpr::Word(wid) = self.unit.native_arith(id)?.0
            && let Some((assoc_slot, sym, key)) = self.arith_word_assoc_exists.get(&wid)
        {
            let (k, next) = self.lower_bytes_expr(key, live.clone())?;
            *live = next;
            return Some(self.b.assoc_exists(*sym, k, *assoc_slot, self.span));
        }
        let v = self.lower_arith_val(id, live)?;
        let zero = self.b.const_int(0, self.span);
        Some(self.b.icmp(CmpOp::Ne, v, zero, self.span))
    }

    pub(super) fn lower_arith_val(
        &mut self,
        id: ArithId,
        live: &mut FuncLiveState,
    ) -> Option<MirVal> {
        match self.unit.native_arith(id)?.0 {
            ArithExpr::Int(n) => Some(self.b.const_int(n, self.span)),
            ArithExpr::Var(sym) => Some(live.ints[*self.int_index.get(&sym)?]),
            ArithExpr::Word(wid) => self.lower_arith_word(wid, live),
            ArithExpr::Unary { op, expr } => {
                let v = self.lower_arith_val(expr, live)?;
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
                let l = self.lower_arith_val(lhs, live)?;
                let zero = self.b.const_int(0, self.span);
                let l_true = self.b.icmp(CmpOp::Ne, l, zero, self.span);
                let rhs_bb = self.b.create_block();
                let merge_bb = self.b.create_block();
                let merge_state = self.add_state_params(merge_bb);
                let res_param = self.b.add_block_param(merge_bb, MirTy::Int64);

                let short_val = self.b.const_int(i64::from(!is_and), self.span);
                let mut short_args = live.to_args();
                short_args.push(short_val);
                if is_and {
                    self.b.branch(l_true, rhs_bb, vec![], merge_bb, short_args);
                } else {
                    self.b.branch(l_true, merge_bb, short_args, rhs_bb, vec![]);
                }

                self.b.switch_to_block(rhs_bb);
                let mut rhs_live = live.clone();
                let r = self.lower_arith_val(rhs, &mut rhs_live)?;
                let rz = self.b.const_int(0, self.span);
                let r_true = self.b.icmp(CmpOp::Ne, r, rz, self.span);
                let r_i64 = self.bool_to_i64(r_true);
                let mut rhs_args = rhs_live.to_args();
                rhs_args.push(r_i64);
                self.b.jump(merge_bb, rhs_args);

                self.b.switch_to_block(merge_bb);
                *live = merge_state;
                Some(res_param)
            }
            ArithExpr::Binary { op, lhs, rhs } => {
                let l = self.lower_arith_val(lhs, live)?;
                let r = self.lower_arith_val(rhs, live)?;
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
                let idx = *self.int_index.get(&target)?;
                let before = live.ints[idx];
                let rhs = self.lower_arith_val(value, live)?;
                let lhs = if self.unit.reads_assign_target_first() {
                    before
                } else {
                    live.ints[idx]
                };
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
                live.ints[idx] = res;
                self.mark_int_dirty(idx, &mut live.dirty);
                Some(res)
            }
            ArithExpr::PreInc { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let one = self.b.const_int(1, self.span);
                let next = self.b.iadd(live.ints[idx], one, self.span);
                live.ints[idx] = next;
                self.mark_int_dirty(idx, &mut live.dirty);
                Some(next)
            }
            ArithExpr::PreDec { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let one = self.b.const_int(1, self.span);
                let next = self.b.isub(live.ints[idx], one, self.span);
                live.ints[idx] = next;
                self.mark_int_dirty(idx, &mut live.dirty);
                Some(next)
            }
            ArithExpr::PostInc { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let old = live.ints[idx];
                let one = self.b.const_int(1, self.span);
                live.ints[idx] = self.b.iadd(old, one, self.span);
                self.mark_int_dirty(idx, &mut live.dirty);
                Some(old)
            }
            ArithExpr::PostDec { var, index: None } => {
                let idx = *self.int_index.get(&var)?;
                let old = live.ints[idx];
                let one = self.b.const_int(1, self.span);
                live.ints[idx] = self.b.isub(old, one, self.span);
                self.mark_int_dirty(idx, &mut live.dirty);
                Some(old)
            }
            ArithExpr::Comma { lhs, rhs } => {
                let _ = self.lower_arith_val(lhs, live)?;
                self.lower_arith_val(rhs, live)
            }
            _ => None,
        }
    }

    fn lower_arith_word(&mut self, wid: WordId, live: &mut FuncLiveState) -> Option<MirVal> {
        if let Some((assoc_slot, sym, key)) = self.arith_word_assoc_exists.get(&wid) {
            let (k, next) = self.lower_bytes_expr(key, live.clone())?;
            *live = next;
            let flag = self.b.assoc_exists(*sym, k, *assoc_slot, self.span);
            return Some(self.bool_to_i64(flag));
        }
        if self.arith_word_always_one.contains(&wid) {
            return Some(self.b.const_int(1, self.span));
        }
        let word = &self.unit.word(wid)?.0;
        let part = match word.parts.as_slice() {
            [WordPart::DoubleQuoted(inner)] if inner.len() == 1 => &inner[0],
            [single] => single,
            _ => return None,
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
                if p.exists_test {
                    if let ParamTarget::Positional(n) = p.target {
                        let argc = live.ints[self.arg_count_idx?];
                        let need = self.b.const_int(i64::from(n), self.span);
                        let ok = self.b.icmp(CmpOp::Ge, argc, need, self.span);
                        return Some(self.bool_to_i64(ok));
                    }
                    return None;
                }
                match (&p.target, &p.op) {
                    (ParamTarget::Named(sym), ParamOp::Length) => {
                        let b = live.bytes[*self.bytes_index.get(sym)?];
                        Some(self.b.bytes_len(b, self.span))
                    }
                    (ParamTarget::Named(sym), ParamOp::None) => {
                        Some(live.ints[*self.int_index.get(sym)?])
                    }
                    (ParamTarget::Positional(n), ParamOp::Length) => {
                        let b = live.bytes[*self.pos_bytes_index.get(n)?];
                        Some(self.b.bytes_len(b, self.span))
                    }
                    (ParamTarget::Positional(n), ParamOp::None) => {
                        Some(live.ints[*self.pos_int_index.get(n)?])
                    }
                    (ParamTarget::Special(SpecialParam::ArgCount), ParamOp::None) => {
                        Some(live.ints[self.arg_count_idx?])
                    }
                    (ParamTarget::Special(SpecialParam::Status), ParamOp::None) => {
                        Some(live.status)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

pub(super) fn count_scratch_uses(stmt: &FuncStmt) -> usize {
    fn count_bytes(e: &FuncBytesExpr) -> usize {
        match e {
            FuncBytesExpr::ArrayGet { .. } | FuncBytesExpr::IntToStr(_) => 1,
            FuncBytesExpr::AssocGet { key, .. } => 1 + count_bytes(key),
            FuncBytesExpr::Literal(_) | FuncBytesExpr::Var(_) | FuncBytesExpr::Trim { .. } => 0,
        }
    }
    fn count_cond(c: &FuncCond) -> usize {
        match c {
            FuncCond::BytesNonEmpty(b)
            | FuncCond::BytesEmpty(b)
            | FuncCond::PatternMatch { src: b, .. } => count_bytes(b),
            FuncCond::BytesEq { lhs, rhs, .. } => count_bytes(lhs) + count_bytes(rhs),
            FuncCond::Not(i) => count_cond(i),
            FuncCond::And(a, b) | FuncCond::Or(a, b) => count_cond(a) + count_cond(b),
            _ => 0,
        }
    }
    match stmt {
        FuncStmt::Seq(items) => items.iter().map(count_scratch_uses).sum(),
        FuncStmt::BytesAssign { expr, .. } => count_bytes(expr),
        FuncStmt::AssocSet { key, val, .. } => count_bytes(key) + count_bytes(val),
        FuncStmt::Cond(c) => count_cond(c),
        FuncStmt::If {
            branches,
            else_body,
        } => {
            branches
                .iter()
                .map(|(c, b)| count_cond(c) + count_scratch_uses(b))
                .sum::<usize>()
                + else_body.as_deref().map_or(0, count_scratch_uses)
        }
        FuncStmt::Case { scrutinee, arms } => {
            count_bytes(scrutinee)
                + arms
                    .iter()
                    .map(|a| count_scratch_uses(&a.body))
                    .sum::<usize>()
        }
        FuncStmt::Loop { body, .. } => 32 + count_scratch_uses(body),
        FuncStmt::And { first, second } | FuncStmt::Or { first, second } => {
            count_scratch_uses(first) + count_scratch_uses(second)
        }
        FuncStmt::Not(inner) => count_scratch_uses(inner),
        _ => 0,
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

//! Integer, byte-string, and arithmetic expression SSA MIR lowering for Forge OSR loops.

use osh_core::{ArrayBase, DialectId};
use osh_hir::{ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, ParamOp, WordPart};
use osh_mir::{CmpOp, MirTy, MirVal};

use crate::osr::analyze_helpers::unwrap_single_part;
use crate::osr::inline_args::lower_arg_guard;
use crate::osr::lower_stmt::{LiveState, MirLowerCtx};
use crate::osr::plan::{OsrBytesExpr, OsrIntExpr};

impl MirLowerCtx<'_> {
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
            OsrIntExpr::Element {
                word,
                empty_is_zero,
            } => {
                let WordPart::Param(p) = unwrap_single_part(&self.unit.word(*word)?.0.parts)?
                else {
                    return None;
                };
                let v = self.lower_element_expansion(
                    p,
                    *empty_is_zero,
                    &mut live.ints,
                    &live.bytes,
                    &mut live.dirty,
                )?;
                Some((v, live))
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
            OsrBytesExpr::OneField(inner) => {
                let (v, after) = self.lower_bytes_expr(inner, live)?;
                lower_arg_guard(self, v, self.args_split);
                Some((v, after))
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
        if let ArithExpr::Binary { op, lhs, rhs } = self.unit.native_arith(id)?.0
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
        match self.unit.native_arith(id)?.0 {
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
                    WordPart::Param(p) if p.subscript.is_some() => {
                        {
                            // An empty element leaves a hole in Bash expressions, so only dialects
                            // that evaluate the expansion as a value read it as `0`.
                            let empty_is_zero = self.unit.dialect != DialectId::Bash;
                            self.lower_element_expansion(
                                p,
                                empty_is_zero,
                                cur_ints,
                                cur_bytes,
                                cur_dirty,
                            )
                        }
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
                let idx = *self.int_index.get(&target)?;
                let before = cur_ints[idx];
                let rhs = self.lower_arith_val(value, cur_ints, cur_bytes, cur_dirty)?;
                let lhs = if self.unit.reads_assign_target_first() {
                    before
                } else {
                    cur_ints[idx]
                };
                let res = self.apply_assign_op(op, lhs, rhs)?;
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
            _ => self.lower_arith_element(id, cur_ints, cur_bytes, cur_dirty),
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

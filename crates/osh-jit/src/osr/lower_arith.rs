//! Arithmetic lowering.

use crate::mir::{CmpOp, MirTy, MirVal};
use osh_core::{DialectId, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, ParamExpand, ParamOp, ParamTarget,
    SpecialParam, WordId, WordPart,
};

use crate::osr::analyze_helpers::{parse_decimal_i64, unwrap_single_part};
use crate::osr::lower_ctx::{LiveState, LowerCtx};

impl LowerCtx<'_> {
    /// Lowers `id` as a condition, without turning a comparison into `0` or `1` first.
    pub(super) fn lower_arith_cond(&mut self, id: ArithId, live: &mut LiveState) -> Option<MirVal> {
        let expr = &self.unit.native_arith(id)?.0;
        if let &ArithExpr::Binary { op, lhs, rhs } = expr
            && let Some(cmp) = binop_to_cmp(op)
        {
            let l = self.lower_arith_val(lhs, live)?;
            let r = self.lower_arith_val(rhs, live)?;
            return Some(self.b.icmp(cmp, l, r, self.span));
        }
        if let &ArithExpr::Word(wid) = expr
            && self.exists.elements.contains_key(&wid)
        {
            return self.lower_element_exists(wid, live);
        }
        let val = self.lower_arith_val(id, live)?;
        Some(self.is_nonzero(val))
    }

    pub(super) fn is_nonzero(&mut self, val: MirVal) -> MirVal {
        let zero = self.b.const_int(0, self.span);
        self.b.icmp(CmpOp::Ne, val, zero, self.span)
    }

    pub(super) fn lower_arith_val(&mut self, id: ArithId, live: &mut LiveState) -> Option<MirVal> {
        match self.unit.native_arith(id)?.0 {
            ArithExpr::Int(n) => Some(self.b.const_int(n, self.span)),
            ArithExpr::Var(sym) => Some(live.ints[*self.vars.index.ints.get(&sym)?]),
            ArithExpr::Word(wid) => self.lower_arith_word(wid, live),
            ArithExpr::Unary { op, expr } => {
                let v = self.lower_arith_val(expr, live)?;
                Some(match op {
                    ArithUnaryOp::Plus => v,
                    ArithUnaryOp::Neg => {
                        let zero = self.b.const_int(0, self.span);
                        self.b.isub(zero, v, self.span)
                    }
                    ArithUnaryOp::BitNot => {
                        let neg1 = self.b.const_int(-1, self.span);
                        self.b.isub(neg1, v, self.span)
                    }
                    ArithUnaryOp::LogNot => {
                        let zero = self.b.const_int(0, self.span);
                        let is_zero = self.b.icmp(CmpOp::Eq, v, zero, self.span);
                        self.bool_to_int(is_zero)
                    }
                })
            }
            ArithExpr::Binary {
                op: op @ (ArithBinOp::LogAnd | ArithBinOp::LogOr),
                lhs,
                rhs,
            } => self.lower_arith_short_circuit(lhs, rhs, op == ArithBinOp::LogAnd, live),
            ArithExpr::Binary { op, lhs, rhs } => {
                let l = self.lower_arith_val(lhs, live)?;
                let r = self.lower_arith_val(rhs, live)?;
                if let Some(cmp) = binop_to_cmp(op) {
                    let flag = self.b.icmp(cmp, l, r, self.span);
                    return Some(self.bool_to_int(flag));
                }
                self.lower_binop(op, l, r)
            }
            ArithExpr::Assign {
                op,
                target,
                index: None,
                value,
            } => {
                let idx = *self.vars.index.ints.get(&target)?;
                let before = live.ints[idx];
                let rhs = self.lower_arith_val(value, live)?;
                let lhs = if self.unit.reads_assign_target_first() {
                    before
                } else {
                    live.ints[idx]
                };
                let res = self.lower_assign_op(op, lhs, rhs)?;
                self.set_int(idx, res, live);
                Some(res)
            }
            ArithExpr::PreInc { var, index: None } => {
                self.lower_step(var, ArithBinOp::Add, true, live)
            }
            ArithExpr::PreDec { var, index: None } => {
                self.lower_step(var, ArithBinOp::Sub, true, live)
            }
            ArithExpr::PostInc { var, index: None } => {
                self.lower_step(var, ArithBinOp::Add, false, live)
            }
            ArithExpr::PostDec { var, index: None } => {
                self.lower_step(var, ArithBinOp::Sub, false, live)
            }
            ArithExpr::Comma { lhs, rhs } => {
                let _ = self.lower_arith_val(lhs, live)?;
                self.lower_arith_val(rhs, live)
            }
            _ => self.lower_arith_element(id, live),
        }
    }

    /// Lowers `++x`, `x++`, `--x`, and `x--`.
    fn lower_step(
        &mut self,
        var: Symbol,
        op: ArithBinOp,
        returns_new: bool,
        live: &mut LiveState,
    ) -> Option<MirVal> {
        let idx = *self.vars.index.ints.get(&var)?;
        let old = live.ints[idx];
        let one = self.b.const_int(1, self.span);
        let new = self.lower_binop(op, old, one)?;
        self.set_int(idx, new, live);
        Some(if returns_new { new } else { old })
    }

    fn lower_binop(&mut self, op: ArithBinOp, l: MirVal, r: MirVal) -> Option<MirVal> {
        Some(match op {
            ArithBinOp::Add => self.b.iadd(l, r, self.span),
            ArithBinOp::Sub => self.b.isub(l, r, self.span),
            ArithBinOp::Mul => self.b.imul(l, r, self.span),
            ArithBinOp::Div => self.b.idiv(l, r, self.span),
            ArithBinOp::Rem => {
                let quotient = self.b.idiv(l, r, self.span);
                let product = self.b.imul(quotient, r, self.span);
                self.b.isub(l, product, self.span)
            }
            ArithBinOp::BitAnd => self.b.ibit_and(l, r, self.span),
            ArithBinOp::BitOr => self.b.ibit_or(l, r, self.span),
            ArithBinOp::BitXor => self.b.ibit_xor(l, r, self.span),
            ArithBinOp::Shl => self.b.ishl(l, r, self.span),
            ArithBinOp::Shr => self.b.ishr(l, r, self.span),
            _ => return None,
        })
    }

    /// Computes the value that `lhs op= rhs` stores.
    pub(super) fn lower_assign_op(
        &mut self,
        op: ArithAssignOp,
        lhs: MirVal,
        rhs: MirVal,
    ) -> Option<MirVal> {
        let op = match op {
            ArithAssignOp::Assign => return Some(rhs),
            ArithAssignOp::AddAssign => ArithBinOp::Add,
            ArithAssignOp::SubAssign => ArithBinOp::Sub,
            ArithAssignOp::MulAssign => ArithBinOp::Mul,
            ArithAssignOp::DivAssign => ArithBinOp::Div,
            ArithAssignOp::RemAssign => ArithBinOp::Rem,
            ArithAssignOp::BitAndAssign => ArithBinOp::BitAnd,
            ArithAssignOp::BitOrAssign => ArithBinOp::BitOr,
            ArithAssignOp::BitXorAssign => ArithBinOp::BitXor,
            ArithAssignOp::ShlAssign => ArithBinOp::Shl,
            ArithAssignOp::ShrAssign => ArithBinOp::Shr,
            _ => return None,
        };
        self.lower_binop(op, lhs, rhs)
    }

    /// Lowers `&&` and `||`. Arithmetic changes only integers and their flags, so the merge block
    /// takes no other state.
    fn lower_arith_short_circuit(
        &mut self,
        lhs: ArithId,
        rhs: ArithId,
        is_and: bool,
        live: &mut LiveState,
    ) -> Option<MirVal> {
        let l = self.lower_arith_val(lhs, live)?;
        let l_true = self.is_nonzero(l);
        let rhs_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let mut params = |n: usize| -> Vec<MirVal> {
            (0..n)
                .map(|_| self.b.add_block_param(merge_bb, MirTy::Int64))
                .collect()
        };
        let merge_ints = params(live.ints.len());
        let merge_dirty = params(live.dirty.len());
        let result = self.b.add_block_param(merge_bb, MirTy::Int64);
        let args = |live: &LiveState, val: MirVal| {
            let mut args = Vec::with_capacity(live.ints.len() + live.dirty.len() + 1);
            args.extend_from_slice(&live.ints);
            args.extend_from_slice(&live.dirty);
            args.push(val);
            args
        };

        let short_val = self.b.const_int(i64::from(!is_and), self.span);
        let short_args = args(live, short_val);
        if is_and {
            self.b.branch(l_true, rhs_bb, vec![], merge_bb, short_args);
        } else {
            self.b.branch(l_true, merge_bb, short_args, rhs_bb, vec![]);
        }

        self.b.switch_to_block(rhs_bb);
        let r = self.lower_arith_val(rhs, live)?;
        let r_true = self.is_nonzero(r);
        let r_val = self.bool_to_int(r_true);
        self.b.jump(merge_bb, args(live, r_val));

        self.b.switch_to_block(merge_bb);
        live.ints = merge_ints;
        live.dirty = merge_dirty;
        Some(result)
    }

    /// Lowers `${+m[key]}` found by the analysis.
    fn lower_element_exists(&mut self, wid: WordId, live: &mut LiveState) -> Option<MirVal> {
        let (slot, sym, key) = self.exists.elements.get(&wid)?;
        let (key, next) = self.lower_bytes_expr(key, live.clone())?;
        *live = next;
        let slot = self.assoc_slot(*slot);
        Some(self.b.assoc_exists(*sym, key, slot, self.span))
    }

    fn lower_arith_word(&mut self, wid: WordId, live: &mut LiveState) -> Option<MirVal> {
        if self.exists.elements.contains_key(&wid) {
            let flag = self.lower_element_exists(wid, live)?;
            return Some(self.bool_to_int(flag));
        }
        if self.exists.always.contains(&wid) {
            return Some(self.b.const_int(1, self.span));
        }
        match unwrap_single_part(&self.unit.word(wid)?.0.parts)? {
            WordPart::Literal { bytes, .. } => {
                let n = parse_decimal_i64(bytes.as_bytes())?;
                Some(self.b.const_int(n, self.span))
            }
            WordPart::Param(p) if p.subscript.is_some() => {
                // An empty element leaves a hole in Bash expressions, so only dialects that
                // evaluate the expansion as a value read it as `0`.
                let empty_is_zero = self.unit.dialect != DialectId::Bash;
                self.lower_element_expansion(p, empty_is_zero, live)
            }
            WordPart::Param(p) => self.lower_arith_param(p, live),
            WordPart::Arith(inner) => self.lower_arith_val(*inner, live),
            _ => None,
        }
    }

    fn lower_arith_param(&mut self, p: &ParamExpand, live: &LiveState) -> Option<MirVal> {
        let index = &self.vars.index;
        if p.exists_test {
            let ParamTarget::Positional(n) = p.target else {
                return None;
            };
            let argc = live.ints[index.arg_count?];
            let need = self.b.const_int(i64::from(n), self.span);
            let is_set = self.b.icmp(CmpOp::Ge, argc, need, self.span);
            return Some(self.bool_to_int(is_set));
        }
        let bytes = match (&p.target, &p.op) {
            (ParamTarget::Named(sym), ParamOp::None) => {
                return Some(live.ints[*index.ints.get(sym)?]);
            }
            (ParamTarget::Positional(n), ParamOp::None) => {
                return Some(live.ints[*index.pos_ints.get(n)?]);
            }
            (ParamTarget::Special(SpecialParam::ArgCount), ParamOp::None) => {
                return Some(live.ints[index.arg_count?]);
            }
            (ParamTarget::Special(SpecialParam::Status), ParamOp::None) => {
                return Some(live.status);
            }
            (ParamTarget::Named(sym), ParamOp::Length) => *index.bytes.get(sym)?,
            (ParamTarget::Positional(n), ParamOp::Length) => *index.pos_bytes.get(n)?,
            _ => return None,
        };
        Some(self.b.bytes_len(live.bytes[bytes], self.span))
    }
}

const fn binop_to_cmp(op: ArithBinOp) -> Option<CmpOp> {
    Some(match op {
        ArithBinOp::Eq => CmpOp::Eq,
        ArithBinOp::Ne => CmpOp::Ne,
        ArithBinOp::Lt => CmpOp::Lt,
        ArithBinOp::Le => CmpOp::Le,
        ArithBinOp::Gt => CmpOp::Gt,
        ArithBinOp::Ge => CmpOp::Ge,
        _ => return None,
    })
}

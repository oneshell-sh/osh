//! Integer, byte-string, and condition lowering.

use crate::mir::{CmpOp, MirTy, MirVal};
use osh_hir::WordPart;

use crate::osr::analyze_helpers::unwrap_single_part;
use crate::osr::inline_args::lower_arg_guard;
use crate::osr::lower_ctx::{LiveState, LowerCtx};
use crate::osr::plan::{BytesExpr, Cond, IntExpr};

impl LowerCtx<'_> {
    pub(super) fn lower_cond(
        &mut self,
        cond: &Cond,
        mut live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        match cond {
            Cond::Const(val) => {
                let flag = self.const_bool(*val);
                Some((flag, live))
            }
            Cond::Arith(aid) => {
                let flag = self.lower_arith_cond(*aid, &mut live)?;
                Some((flag, live))
            }
            Cond::Not(inner) => {
                let (flag, after) = self.lower_cond(inner, live)?;
                let inv = self.b.bool_not(flag, self.span);
                Some((inv, after))
            }
            Cond::And(lhs, rhs) => self.lower_cond_short_circuit(lhs, rhs, true, live),
            Cond::Or(lhs, rhs) => self.lower_cond_short_circuit(lhs, rhs, false, live),
            Cond::IntCmp { op, lhs, rhs } => {
                let (l, live1) = self.lower_int_expr(lhs, live)?;
                let (r, live2) = self.lower_int_expr(rhs, live1)?;
                let flag = self.b.icmp(*op, l, r, self.span);
                Some((flag, live2))
            }
            Cond::BytesNonEmpty(expr) => {
                let (val, after) = self.lower_bytes_expr(expr, live)?;
                let len = self.b.bytes_len(val, self.span);
                let zero = self.b.const_int(0, self.span);
                let flag = self.b.icmp(CmpOp::Ne, len, zero, self.span);
                Some((flag, after))
            }
            Cond::BytesEmpty(expr) => {
                let (val, after) = self.lower_bytes_expr(expr, live)?;
                let len = self.b.bytes_len(val, self.span);
                let zero = self.b.const_int(0, self.span);
                let flag = self.b.icmp(CmpOp::Eq, len, zero, self.span);
                Some((flag, after))
            }
            Cond::BytesEq { lhs, rhs, negated } => {
                let (l, live1) = self.lower_bytes_expr(lhs, live)?;
                let (r, live2) = self.lower_bytes_expr(rhs, live1)?;
                let mut flag = self.b.bytes_eq(l, r, self.span);
                if *negated {
                    flag = self.b.bool_not(flag, self.span);
                }
                Some((flag, live2))
            }
            Cond::PatternMatch {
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
        lhs: &Cond,
        rhs: &Cond,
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
        expr: &IntExpr,
        mut live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        match expr {
            IntExpr::Const(n) => Some((self.b.const_int(*n, self.span), live)),
            IntExpr::Var(idx) => Some((live.ints[*idx], live)),
            IntExpr::Arith(aid) => {
                let v = self.lower_arith_val(*aid, &mut live)?;
                Some((v, live))
            }
            IntExpr::BytesLen(inner) => {
                let (bval, after) = self.lower_bytes_expr(inner, live)?;
                let len = self.b.bytes_len(bval, self.span);
                Some((len, after))
            }
            IntExpr::AssocExists {
                assoc_slot,
                var_sym,
                key,
            } => {
                let (k, after) = self.lower_bytes_expr(key, live)?;
                let flag =
                    self.b
                        .assoc_exists(*var_sym, k, self.assoc_slot(*assoc_slot), self.span);
                Some((self.bool_to_int(flag), after))
            }
            IntExpr::Element {
                word,
                empty_is_zero,
            } => {
                let WordPart::Param(p) = unwrap_single_part(&self.unit.word(*word)?.0.parts)?
                else {
                    return None;
                };
                let v = self.lower_element_expansion(p, *empty_is_zero, &mut live)?;
                Some((v, live))
            }
            IntExpr::Status => Some((live.status, live)),
        }
    }

    pub(super) fn lower_bytes_expr(
        &mut self,
        expr: &BytesExpr,
        live: LiveState,
    ) -> Option<(MirVal, LiveState)> {
        match expr {
            BytesExpr::Literal(bytes) => {
                let v = self.literal(bytes);
                Some((v, live))
            }
            BytesExpr::Var(idx) => Some((live.bytes[*idx], live)),
            BytesExpr::Trim {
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
            BytesExpr::ArrayGet { arr_slot, index } => {
                let (idx_val, after) = self.lower_int_expr(index, live)?;
                let one_based = self.arrays_one_based();
                let slot = self.array_slot(*arr_slot);
                let elem = self.b.array_get(slot, idx_val, one_based, self.span);
                Some((elem, after))
            }
            BytesExpr::AssocGet {
                assoc_slot,
                var_sym,
                key,
            } => {
                let (k, after) = self.lower_bytes_expr(key, live)?;
                let slot = self.assoc_slot(*assoc_slot);
                let val = self.b.assoc_get(*var_sym, k, slot, self.span);
                Some((val, after))
            }
            BytesExpr::IntToStr(inner) => {
                let (n, after) = self.lower_int_expr(inner, live)?;
                Some((self.b.int_to_bytes(n, self.span), after))
            }
            BytesExpr::OneField(inner) => {
                let (v, after) = self.lower_bytes_expr(inner, live)?;
                lower_arg_guard(self, v);
                Some((v, after))
            }
            BytesExpr::Concat(parts) => {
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
}

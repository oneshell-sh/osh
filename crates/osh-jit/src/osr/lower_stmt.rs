//! Statement lowering.

use crate::mir::CmpOp;
use osh_core::DialectId;

use crate::osr::inline_call::lower_inline_call;
use crate::osr::lower_ctx::{LiveState, LowerCtx};
use crate::osr::plan::{BytesExpr, Cond, NativeStmt};

impl LowerCtx<'_> {
    /// Lowers a statement. Returns `None` if control never reaches its end.
    pub(super) fn lower_stmt(
        &mut self,
        stmt: &NativeStmt,
        mut live: LiveState,
    ) -> Option<LiveState> {
        match stmt {
            NativeStmt::Empty => Some(live),
            NativeStmt::Seq(items) => {
                for item in items {
                    live = self.lower_stmt(item, live)?;
                }
                Some(live)
            }
            NativeStmt::Arith(arith_id) => {
                let val = self.lower_arith_val(*arith_id, &mut live)?;
                let truthy = self.is_nonzero(val);
                live.status = self.bool_to_status(truthy);
                Some(live)
            }
            NativeStmt::Cond(cond) => {
                let (flag, mut after) = self.lower_cond(cond, live)?;
                after.status = self.bool_to_status(flag);
                Some(after)
            }
            NativeStmt::IntAssign { dst, expr } => {
                let (val, mut after) = self.lower_int_expr(expr, live)?;
                self.set_int(*dst, val, &mut after);
                after.status = self.b.const_int(0, self.span);
                Some(after)
            }
            NativeStmt::BytesAssign { dst, expr } => {
                let needs_copy = self.needs_copy(expr);
                let (raw_val, mut after) = self.lower_bytes_expr(expr, live)?;
                let final_val = if needs_copy {
                    self.b
                        .bytes_copy(raw_val, self.vars.bytes[*dst].slot, self.span)
                } else {
                    raw_val
                };
                self.set_bytes(*dst, final_val, &mut after);
                after.status = self.b.const_int(0, self.span);
                Some(after)
            }
            NativeStmt::AssocSet {
                assoc_slot,
                var_sym,
                key,
                val,
            } => {
                let (k, live1) = self.lower_bytes_expr(key, live)?;
                let (v, mut live2) = self.lower_bytes_expr(val, live1)?;
                let slot = self.assoc_slot(*assoc_slot);
                self.b.assoc_set(*var_sym, k, v, slot, self.span);
                live2.status = self.b.const_int(0, self.span);
                Some(live2)
            }
            NativeStmt::ArraySet {
                arr_slot,
                index,
                val,
            } => self.lower_array_set(*arr_slot, index, val, live),
            NativeStmt::If {
                branches,
                else_body,
            } => self.lower_if(branches, else_body.as_deref(), live),
            NativeStmt::And { first, second } => {
                self.lower_short_circuit(first, second, true, live)
            }
            NativeStmt::Or { first, second } => {
                self.lower_short_circuit(first, second, false, live)
            }
            NativeStmt::Not(inner) => {
                let mut after = self.lower_stmt(inner, live)?;
                let zero = self.b.const_int(0, self.span);
                let was_ok = self.b.icmp(CmpOp::Eq, after.status, zero, self.span);
                after.status = self.bool_to_int(was_ok);
                Some(after)
            }
            NativeStmt::Case { scrutinee, arms } => self.lower_case(scrutinee, arms, live),
            NativeStmt::Loop { kind, body } => self.lower_loop(kind, body, live),
            NativeStmt::SetStatus(code) => {
                live.status = self.b.const_int(*code, self.span);
                Some(live)
            }
            NativeStmt::Return(opt_expr) => {
                let (mut ret_status, after) = match opt_expr {
                    None => (live.status, live),
                    Some(expr) => self.lower_int_expr(expr, live)?,
                };
                if opt_expr.is_some() && self.unit.dialect != DialectId::Zsh {
                    let mask = self.b.const_int(0xff, self.span);
                    ret_status = self.b.ibit_and(ret_status, mask, self.span);
                }
                self.b
                    .jump(self.end_bb, after.to_args_with_status(ret_status, false));
                None
            }
            NativeStmt::Break => {
                let after_bb = self.loop_stack.last()?.after_bb;
                let zero = self.b.const_int(0, self.span);
                self.b.jump(after_bb, live.to_args_with_status(zero, false));
                None
            }
            NativeStmt::Continue => {
                let latch_bb = self.loop_stack.last()?.latch_bb;
                let zero = self.b.const_int(0, self.span);
                self.b.jump(latch_bb, live.to_args_with_status(zero, true));
                None
            }
            NativeStmt::DeoptFallback => {
                let one = self.b.const_int(1, self.span);
                let bad_epoch = self.b.iadd(self.expected_epoch, one, self.span);
                self.b
                    .guard_epoch(bad_epoch, self.deopt_fallback, self.span);
                self.b.jump(self.end_bb, live.to_args(false));
                None
            }
            NativeStmt::InlineCall(call) => lower_inline_call(self, call, live),
        }
    }

    /// Returns `true` when a variable may outlive the storage of the value assigned to it.
    fn needs_copy(&self, expr: &BytesExpr) -> bool {
        self.copies_scratch
            && match expr {
                BytesExpr::Literal(_) => false,
                BytesExpr::Var(idx) => self.vars.bytes[*idx].written,
                BytesExpr::Trim { .. } => self.has_fallible,
                BytesExpr::ArrayGet { .. }
                | BytesExpr::AssocGet { .. }
                | BytesExpr::IntToStr(_)
                | BytesExpr::Concat(_) => true,
                BytesExpr::OneField(inner) => self.needs_copy(inner),
            }
    }

    fn lower_if(
        &mut self,
        branches: &[(Cond, NativeStmt)],
        else_body: Option<&NativeStmt>,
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
            self.b.jump(self.end_bb, merge_state.to_args(false));
            None
        }
    }

    fn lower_short_circuit(
        &mut self,
        first: &NativeStmt,
        second: &NativeStmt,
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
}

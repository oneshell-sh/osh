//! Control-flow (`case` and `while`/`until`/`for ((;;))` loop) MIR lowering for Whole-Function JIT.

use osh_hir::CaseTerminator;
use osh_mir::{CmpOp, MirBlockId, MirTy, MirVal};

use crate::osr::func_lower::{FuncLiveState, FuncLowerCtx, LoopTargets};
use crate::osr::func_plan::{FuncBytesExpr, FuncCaseArm, FuncCasePattern, FuncLoopKind, FuncStmt};

impl FuncLowerCtx<'_> {
    pub(super) fn lower_case(
        &mut self,
        scrutinee: &FuncBytesExpr,
        arms: &[FuncCaseArm],
        live: FuncLiveState,
    ) -> Option<FuncLiveState> {
        let (scrut_val, cur) = self.lower_bytes_expr(scrutinee, live)?;
        if arms.is_empty() {
            let mut out = cur;
            out.status = self.b.const_int(0, self.span);
            return Some(out);
        }

        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb);
        let mut any_fallthrough = false;
        let mut reaches_no_match = true;

        let n = arms.len();
        let test_bbs: Vec<MirBlockId> = (0..n).map(|_| self.b.create_block()).collect();
        let body_bbs: Vec<MirBlockId> = (0..n).map(|_| self.b.create_block()).collect();
        let test_states: Vec<FuncLiveState> = test_bbs
            .iter()
            .map(|&bb| self.add_state_params(bb))
            .collect();
        let test_matched: Vec<MirVal> = test_bbs
            .iter()
            .map(|&bb| self.b.add_block_param(bb, MirTy::Bool))
            .collect();
        let body_states: Vec<FuncLiveState> = body_bbs
            .iter()
            .map(|&bb| self.add_state_params(bb))
            .collect();

        let no_match_bb = self.b.create_block();
        let no_match_state = self.add_state_params(no_match_bb);
        let no_match_flag = self.b.add_block_param(no_match_bb, MirTy::Bool);

        let false_v = {
            let z = self.b.const_int(0, self.span);
            self.b.icmp(CmpOp::Ne, z, z, self.span)
        };
        let mut init_args = cur.to_args();
        init_args.push(false_v);
        self.b.jump(test_bbs[0], init_args);

        for i in 0..n {
            self.b.switch_to_block(test_bbs[i]);
            let tstate = test_states[i].clone();
            let prev_matched = test_matched[i];
            let next_test_bb = if i + 1 < n {
                test_bbs[i + 1]
            } else {
                no_match_bb
            };

            let mut matched_always = false;
            for (pi, pat) in arms[i].patterns.iter().enumerate() {
                let is_last = pi + 1 == arms[i].patterns.len();
                match pat {
                    FuncCasePattern::Wildcard => {
                        self.b.jump(body_bbs[i], tstate.to_args());
                        matched_always = true;
                        if matches!(arms[i].terminator, CaseTerminator::Break) {
                            reaches_no_match = false;
                        }
                        break;
                    }
                    FuncCasePattern::Literal(lit) => {
                        let lidx = self.intern_literal(lit);
                        let lit_v = self.b.const_bytes(lidx, self.span);
                        let eq = self.b.bytes_eq(scrut_val, lit_v, self.span);
                        if is_last {
                            let mut next_args = tstate.to_args();
                            next_args.push(prev_matched);
                            self.b.branch(
                                eq,
                                body_bbs[i],
                                tstate.to_args(),
                                next_test_bb,
                                next_args,
                            );
                        } else {
                            let next_pat = self.b.create_block();
                            self.b
                                .branch(eq, body_bbs[i], tstate.to_args(), next_pat, vec![]);
                            self.b.switch_to_block(next_pat);
                        }
                    }
                    FuncCasePattern::Glob { pattern, raw } => {
                        let pidx = self.register_match_pattern(pattern, raw);
                        let m = self.b.pattern_match(scrut_val, pidx, self.span);
                        if is_last {
                            let mut next_args = tstate.to_args();
                            next_args.push(prev_matched);
                            self.b.branch(
                                m,
                                body_bbs[i],
                                tstate.to_args(),
                                next_test_bb,
                                next_args,
                            );
                        } else {
                            let next_pat = self.b.create_block();
                            self.b
                                .branch(m, body_bbs[i], tstate.to_args(), next_pat, vec![]);
                            self.b.switch_to_block(next_pat);
                        }
                    }
                }
            }
            if !matched_always && arms[i].patterns.is_empty() {
                let mut next_args = tstate.to_args();
                next_args.push(prev_matched);
                self.b.jump(next_test_bb, next_args);
            }

            self.b.switch_to_block(body_bbs[i]);
            let mut bstate = body_states[i].clone();
            if matches!(arms[i].body, FuncStmt::Empty) {
                bstate.status = self.b.const_int(0, self.span);
            }
            if let Some(after_arm) = self.lower_stmt(&arms[i].body, bstate) {
                match arms[i].terminator {
                    CaseTerminator::Break => {
                        self.b.jump(merge_bb, after_arm.to_args());
                        any_fallthrough = true;
                    }
                    CaseTerminator::Fallthrough => {
                        if i + 1 < n {
                            self.b.jump(body_bbs[i + 1], after_arm.to_args());
                        } else {
                            self.b.jump(merge_bb, after_arm.to_args());
                            any_fallthrough = true;
                        }
                    }
                    CaseTerminator::ContinueTest => {
                        let true_v = {
                            let z = self.b.const_int(0, self.span);
                            self.b.icmp(CmpOp::Eq, z, z, self.span)
                        };
                        let mut next_args = after_arm.to_args();
                        next_args.push(true_v);
                        self.b.jump(next_test_bb, next_args);
                        if i + 1 == n {
                            reaches_no_match = true;
                        }
                    }
                }
            }
        }

        self.b.switch_to_block(no_match_bb);
        let zero = self.b.const_int(0, self.span);
        self.b.branch(
            no_match_flag,
            merge_bb,
            no_match_state.to_args(),
            merge_bb,
            no_match_state.to_args_with_status(zero),
        );
        if reaches_no_match {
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

    pub(super) fn lower_loop(
        &mut self,
        kind: &FuncLoopKind,
        body: &FuncStmt,
        mut live: FuncLiveState,
    ) -> Option<FuncLiveState> {
        if let FuncLoopKind::CFor { init: Some(id), .. } = kind {
            let _ = self.lower_arith_val(*id, &mut live)?;
        }
        let header_bb = self.b.create_loop_header();
        let body_bb = self.b.create_block();
        let latch_bb = self.b.create_block();
        let after_bb = self.b.create_block();

        let hdr_state = self.add_state_params(header_bb);
        let hdr_ran = self.b.add_block_param(header_bb, MirTy::Bool);
        let latch_state = self.add_state_params(latch_bb);
        let after_state = self.add_state_params(after_bb);

        let false_v = {
            let z = self.b.const_int(0, self.span);
            self.b.icmp(CmpOp::Ne, z, z, self.span)
        };
        let mut init_args = live.to_args();
        init_args.push(false_v);
        self.b.jump(header_bb, init_args);

        self.b.switch_to_block(header_bb);
        self.b.safepoint(self.deopt_loop, self.span);
        let cond_exit_bb = self.b.create_block();
        let cond_exit_state = self.add_state_params(cond_exit_bb);

        let after_cond = match kind {
            FuncLoopKind::While(cond) => {
                let (flag, mut after) = self.lower_cond(cond, hdr_state)?;
                self.b
                    .branch(flag, body_bb, vec![], cond_exit_bb, after.to_args());
                after.status = self.b.const_int(0, self.span);
                after
            }
            FuncLoopKind::Until(cond) => {
                let (flag, mut after) = self.lower_cond(cond, hdr_state)?;
                let keep = self.b.bool_not(flag, self.span);
                self.b
                    .branch(keep, body_bb, vec![], cond_exit_bb, after.to_args());
                after.status = self.b.const_int(1, self.span);
                after
            }
            FuncLoopKind::CFor { cond, .. } => {
                let mut after = hdr_state;
                if let Some(cid) = cond {
                    let flag = self.lower_arith_cond(*cid, &mut after)?;
                    self.b
                        .branch(flag, body_bb, vec![], cond_exit_bb, after.to_args());
                } else {
                    self.b.jump(body_bb, vec![]);
                }
                after
            }
        };

        self.b.switch_to_block(cond_exit_bb);
        let zero = self.b.const_int(0, self.span);
        self.b.branch(
            hdr_ran,
            after_bb,
            cond_exit_state.to_args(),
            after_bb,
            cond_exit_state.to_args_with_status(zero),
        );

        self.b.switch_to_block(body_bb);
        self.loop_stack.push(LoopTargets { latch_bb, after_bb });
        let body_fallthrough = self.lower_stmt(body, after_cond);
        self.loop_stack.pop();
        if let Some(after_body) = body_fallthrough {
            self.b.jump(latch_bb, after_body.to_args());
        }

        self.b.switch_to_block(latch_bb);
        let mut post_latch = latch_state;
        if let FuncLoopKind::CFor {
            step: Some(sid), ..
        } = kind
        {
            let _ = self.lower_arith_val(*sid, &mut post_latch)?;
        }
        let true_v = {
            let z = self.b.const_int(0, self.span);
            self.b.icmp(CmpOp::Eq, z, z, self.span)
        };
        let mut back_args = post_latch.to_args();
        back_args.push(true_v);
        self.b.jump(header_bb, back_args);

        self.b.switch_to_block(after_bb);
        Some(after_state)
    }
}

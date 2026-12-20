//! Lowering of `case` and of loops inside functions.

use crate::mir::{MirBlockId, MirTy, MirVal, SwitchTable};
use osh_core::SmallBytes;
use osh_hir::CaseTerminator;
use rustc_hash::FxHashSet;

use crate::osr::lower_ctx::{LiveState, LoopTargets, LowerCtx};
use crate::osr::plan::{BytesExpr, CaseArm, CasePattern, InnerLoopKind, NativeStmt};

const SWITCH_BYTES_MIN_PATTERNS: usize = 3;

fn is_switchable_literal_arm(arm: &CaseArm) -> bool {
    matches!(arm.terminator, CaseTerminator::Break)
        && !arm.patterns.is_empty()
        && arm
            .patterns
            .iter()
            .all(|p| matches!(p, CasePattern::Literal(_)))
}

impl LowerCtx<'_> {
    pub(super) fn lower_case(
        &mut self,
        scrutinee: &BytesExpr,
        arms: &[CaseArm],
        live: LiveState,
    ) -> Option<LiveState> {
        let (scrut_val, cur) = self.lower_bytes_expr(scrutinee, live)?;
        if arms.is_empty() {
            let mut out = cur;
            out.status = self.b.const_int(0, self.span);
            return Some(out);
        }

        let merge_bb = self.b.create_block();
        let merge_state = self.add_state_params(merge_bb, true);
        let mut any_fallthrough = false;
        let mut reaches_no_match = true;

        let n = arms.len();
        let mut groups: Vec<(usize, usize, bool)> = Vec::new();
        let mut idx = 0;
        while idx < n {
            let mut end = idx;
            let mut pat_count = 0usize;
            while end < n && is_switchable_literal_arm(&arms[end]) {
                pat_count += arms[end].patterns.len();
                end += 1;
            }
            if pat_count >= SWITCH_BYTES_MIN_PATTERNS {
                groups.push((idx, end, true));
                idx = end;
            } else {
                groups.push((idx, idx + 1, false));
                idx += 1;
            }
        }

        let group_test_bbs: Vec<MirBlockId> =
            (0..groups.len()).map(|_| self.b.create_block()).collect();
        let group_test_states: Vec<LiveState> = group_test_bbs
            .iter()
            .map(|&bb| self.add_state_params(bb, true))
            .collect();
        let group_test_matched: Vec<MirVal> = group_test_bbs
            .iter()
            .map(|&bb| self.b.add_block_param(bb, MirTy::Bool))
            .collect();
        let body_bbs: Vec<MirBlockId> = (0..n).map(|_| self.b.create_block()).collect();
        let body_states: Vec<LiveState> = body_bbs
            .iter()
            .map(|&bb| self.add_state_params(bb, true))
            .collect();

        let no_match_bb = self.b.create_block();
        let no_match_state = self.add_state_params(no_match_bb, true);
        let no_match_flag = self.b.add_block_param(no_match_bb, MirTy::Bool);

        let false_v = self.const_bool(false);
        let mut init_args = cur.to_args(true);
        init_args.push(false_v);
        self.b.jump(group_test_bbs[0], init_args);

        for (gi, &(start, end, is_switch)) in groups.iter().enumerate() {
            let next_test_bb = if gi + 1 < groups.len() {
                group_test_bbs[gi + 1]
            } else {
                no_match_bb
            };
            let tstate = group_test_states[gi].clone();
            let prev_matched = group_test_matched[gi];

            if is_switch {
                self.b.switch_to_block(group_test_bbs[gi]);
                let miss_bb = self.b.create_block();
                let mut seen: FxHashSet<&[u8]> = FxHashSet::default();
                let mut table = SwitchTable::default();
                let mut tramps: Vec<(MirBlockId, MirBlockId)> = Vec::new();
                for j in start..end {
                    let mut arm_lits: Vec<SmallBytes> = Vec::new();
                    for pat in &arms[j].patterns {
                        if let CasePattern::Literal(lit) = pat
                            && seen.insert(lit.as_bytes())
                        {
                            arm_lits.push(lit.clone());
                        }
                    }
                    if arm_lits.is_empty() {
                        continue;
                    }
                    let tramp_bb = self.b.create_block();
                    tramps.push((tramp_bb, body_bbs[j]));
                    for lit in arm_lits {
                        table.arms.push((lit, tramp_bb));
                    }
                }
                let tbl_id = self.b.add_switch_table(table);
                self.b.switch_bytes(scrut_val, tbl_id, miss_bb);

                for (tramp_bb, target_body_bb) in tramps {
                    self.b.switch_to_block(tramp_bb);
                    self.b.jump(target_body_bb, tstate.to_args(true));
                }
                self.b.switch_to_block(miss_bb);
                let mut next_args = tstate.to_args(true);
                next_args.push(prev_matched);
                self.b.jump(next_test_bb, next_args);
            } else {
                let i = start;
                self.b.switch_to_block(group_test_bbs[gi]);
                let mut matched_always = false;
                for (pi, pat) in arms[i].patterns.iter().enumerate() {
                    let is_last = pi + 1 == arms[i].patterns.len();
                    let is_match = match pat {
                        CasePattern::Wildcard => {
                            self.b.jump(body_bbs[i], tstate.to_args(true));
                            matched_always = true;
                            if matches!(arms[i].terminator, CaseTerminator::Break) {
                                reaches_no_match = false;
                            }
                            break;
                        }
                        CasePattern::Literal(lit) => {
                            let lit = self.literal(lit);
                            self.b.bytes_eq(scrut_val, lit, self.span)
                        }
                        CasePattern::Glob { pattern, raw } => {
                            let pidx = self.register_match_pattern(pattern, raw);
                            self.b.pattern_match(scrut_val, pidx, self.span)
                        }
                    };
                    let body_args = tstate.to_args(true);
                    if is_last {
                        let mut next_args = tstate.to_args(true);
                        next_args.push(prev_matched);
                        self.b
                            .branch(is_match, body_bbs[i], body_args, next_test_bb, next_args);
                    } else {
                        let next_pat = self.b.create_block();
                        self.b
                            .branch(is_match, body_bbs[i], body_args, next_pat, vec![]);
                        self.b.switch_to_block(next_pat);
                    }
                }
                if !matched_always && arms[i].patterns.is_empty() {
                    let mut next_args = tstate.to_args(true);
                    next_args.push(prev_matched);
                    self.b.jump(next_test_bb, next_args);
                }
            }

            for i in start..end {
                self.b.switch_to_block(body_bbs[i]);
                let mut bstate = body_states[i].clone();
                if matches!(arms[i].body, NativeStmt::Empty) {
                    bstate.status = self.b.const_int(0, self.span);
                }
                if let Some(after_arm) = self.lower_stmt(&arms[i].body, bstate) {
                    match arms[i].terminator {
                        CaseTerminator::Break => {
                            self.b.jump(merge_bb, after_arm.to_args(true));
                            any_fallthrough = true;
                        }
                        CaseTerminator::Fallthrough => {
                            if i + 1 < n {
                                self.b.jump(body_bbs[i + 1], after_arm.to_args(true));
                            } else {
                                self.b.jump(merge_bb, after_arm.to_args(true));
                                any_fallthrough = true;
                            }
                        }
                        CaseTerminator::ContinueTest => {
                            let true_v = self.const_bool(true);
                            let mut next_args = after_arm.to_args(true);
                            next_args.push(true_v);
                            self.b.jump(next_test_bb, next_args);
                            if i + 1 == n {
                                reaches_no_match = true;
                            }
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
            no_match_state.to_args(true),
            merge_bb,
            no_match_state.to_args_with_status(zero, true),
        );
        if reaches_no_match {
            any_fallthrough = true;
        }

        if any_fallthrough {
            self.b.switch_to_block(merge_bb);
            Some(merge_state)
        } else {
            self.b.switch_to_block(merge_bb);
            self.b.jump(self.end_bb, merge_state.to_args(false));
            None
        }
    }

    pub(super) fn lower_loop(
        &mut self,
        kind: &InnerLoopKind,
        body: &NativeStmt,
        mut live: LiveState,
    ) -> Option<LiveState> {
        if let InnerLoopKind::CFor { init: Some(id), .. } = kind {
            let _ = self.lower_arith_val(*id, &mut live)?;
        }
        let header_bb = self.b.create_loop_header();
        let body_bb = self.b.create_block();
        let latch_bb = self.b.create_block();
        let after_bb = self.b.create_block();

        let hdr_state = self.add_state_params(header_bb, true);
        let hdr_ran = self.b.add_block_param(header_bb, MirTy::Bool);
        let latch_state = self.add_state_params(latch_bb, true);
        let after_state = self.add_state_params(after_bb, true);

        let false_v = self.const_bool(false);
        let mut init_args = live.to_args(true);
        init_args.push(false_v);
        self.b.jump(header_bb, init_args);

        self.b.switch_to_block(header_bb);
        self.b.safepoint(self.deopt_loop, self.span);
        let cond_exit_bb = self.b.create_block();
        let cond_exit_state = self.add_state_params(cond_exit_bb, true);

        let after_cond = match kind {
            InnerLoopKind::While(cond) => {
                let (flag, mut after) = self.lower_cond(cond, hdr_state)?;
                self.b
                    .branch(flag, body_bb, vec![], cond_exit_bb, after.to_args(true));
                after.status = self.b.const_int(0, self.span);
                after
            }
            InnerLoopKind::Until(cond) => {
                let (flag, mut after) = self.lower_cond(cond, hdr_state)?;
                let keep = self.b.bool_not(flag, self.span);
                self.b
                    .branch(keep, body_bb, vec![], cond_exit_bb, after.to_args(true));
                after.status = self.b.const_int(1, self.span);
                after
            }
            InnerLoopKind::CFor { cond, .. } => {
                let mut after = hdr_state;
                if let Some(cid) = cond {
                    let flag = self.lower_arith_cond(*cid, &mut after)?;
                    self.b
                        .branch(flag, body_bb, vec![], cond_exit_bb, after.to_args(true));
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
            cond_exit_state.to_args(true),
            after_bb,
            cond_exit_state.to_args_with_status(zero, true),
        );

        self.b.switch_to_block(body_bb);
        self.loop_stack.push(LoopTargets { latch_bb, after_bb });
        let body_fallthrough = self.lower_stmt(body, after_cond);
        self.loop_stack.pop();
        if let Some(after_body) = body_fallthrough {
            self.b.jump(latch_bb, after_body.to_args(true));
        }

        self.b.switch_to_block(latch_bb);
        let mut post_latch = latch_state;
        if let InnerLoopKind::CFor {
            step: Some(sid), ..
        } = kind
        {
            let _ = self.lower_arith_val(*sid, &mut post_latch)?;
        }
        let true_v = self.const_bool(true);
        let mut back_args = post_latch.to_args(true);
        back_args.push(true_v);
        self.b.jump(header_bb, back_args);

        self.b.switch_to_block(after_bb);
        Some(after_state)
    }
}

//! Lowers a loop that native code enters at a back edge.
//!
//! The outer header is the only place where native code can be left without a trace, so it commits
//! all variables. Loops that cannot fail in between run in strips of many iterations per commit.

use osh_core::{ArrayBase, DialectId, Symbol};
use osh_hir::HirUnit;
use osh_mir::{CmpOp, DeoptPoint, LocalSlot, MirBuilder, MirFunction, MirTy};
use smallvec::SmallVec;

use crate::osr::counted::{CountedBound, detect_counted_loop};
use crate::osr::layout::{ControlSlots, SlotLayout, VarTable, add_slot};
use crate::osr::lower_ctx::{LiveState, LoopTargets, LowerCtx, PatternTable};
use crate::osr::plan::{LoopKind, LoopPlan};

/// Slot layout of a loop, with the position of its iterator.
#[derive(Clone, Debug)]
pub(super) struct LoopLayout {
    pub(super) slots: SlotLayout,
    pub(super) iter_slot: Option<LocalSlot>,
    pub(super) iter_len_slot: Option<LocalSlot>,
    pub(super) inlined_funcs: Vec<(Symbol, u64)>,
}

/// Lowers a [`LoopPlan`] into verified SSA MIR plus its slot layout.
pub(super) fn build_loop_mir(
    unit: &HirUnit,
    plan: &LoopPlan,
    dialect: DialectId,
    array_base: ArrayBase,
) -> Option<(MirFunction, LoopLayout)> {
    let span = plan.span;
    let mut b = MirBuilder::new(None, dialect);

    let footprint = &plan.footprint;
    let vars = VarTable::allocate(&mut b, footprint);

    let is_repeat = matches!(plan.kind, LoopKind::Repeat);
    let for_in_var = match plan.kind {
        LoopKind::ForIn { var, .. } => Some(var),
        _ => None,
    };
    let has_iter = is_repeat || for_in_var.is_some();

    let iter_slot = has_iter.then(|| add_slot(&mut b, Symbol(0), MirTy::Int64));
    let iter_len_slot = for_in_var
        .is_some()
        .then(|| add_slot(&mut b, Symbol(0), MirTy::Int64));
    let control = ControlSlots::allocate(&mut b);

    let has_fallible = footprint.has_fallible_arith || plan.has_arg_guard || plan.has_loops;
    let counted = (!has_fallible)
        .then(|| detect_counted_loop(unit, plan, &vars.index.ints))
        .flatten();
    let has_inner_rem = !has_fallible && counted.is_none();

    let entry = b.create_block();
    let header = b.create_loop_header();
    let inner_header = has_inner_rem.then(|| b.create_loop_header());
    let body_bb = if counted.is_some() {
        b.create_loop_header()
    } else {
        b.create_block()
    };
    let latch_bb = b.create_block();
    let exit_bb = b.create_block();
    let break_exit_bb = b.create_block();
    let mark_ran_bb = (counted.is_some() || has_inner_rem).then(|| b.create_block());
    let ih_exit_bb = has_inner_rem.then(|| b.create_block());

    let deopt_header = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: SmallVec::new(),
    });

    // Entry: guard scope_epoch once before constructing `LowerCtx` so `expected_epoch`
    // is available to any inlined function `DeoptFallback`.
    b.switch_to_block(entry);
    let expected_epoch = b.load_local_int(control.epoch, span);
    b.guard_epoch(expected_epoch, deopt_header, span);

    let mut ctx = LowerCtx {
        b: &mut b,
        unit,
        vars: &vars,
        exists: &plan.exists,
        array_vars: &footprint.array_vars,
        array_slots: None,
        assoc_slots: None,
        array_base,
        has_fallible,
        copies_scratch: true,
        args_split: footprint.unquoted_args == Some(true),
        has_iter,
        has_rem: has_inner_rem,
        end_bb: break_exit_bb,
        loop_stack: vec![LoopTargets {
            latch_bb,
            after_bb: break_exit_bb,
        }],
        expected_epoch,
        deopt_fallback: deopt_header,
        deopt_loop: deopt_header,
        span,
        patterns: PatternTable::default(),
    };

    let header_state = ctx.add_state_params(header, false);
    let inner_state = inner_header.map(|ih| ctx.add_state_params(ih, true));
    let counted_body_state = counted.map(|_| ctx.add_state_params(body_bb, false));
    let latch_state = ctx.add_state_params(latch_bb, true);
    let exit_state = ctx.add_state_params(exit_bb, false);
    let break_exit_state = ctx.add_state_params(break_exit_bb, false);
    let mark_ran_state = mark_ran_bb.map(|bb| ctx.add_state_params(bb, false));
    let ih_exit_state = ih_exit_bb.map(|bb| ctx.add_state_params(bb, true));

    // Entry: load initial slots and jump to outer header.
    ctx.b.switch_to_block(entry);
    let init_status = ctx.b.load_local_int(control.status, span);
    let init_iter = iter_slot.map(|s| ctx.b.load_local_int(s, span));
    let iter_len_val = iter_len_slot.map(|s| ctx.b.load_local_int(s, span));
    let chunk_size = if vars.bytes.is_empty() && !footprint.has_assoc_set {
        if counted.is_some() { 4096 } else { 1024 }
    } else if !footprint.has_assoc_set && counted.is_some() {
        1024
    } else {
        256
    };
    let chunk_const =
        (has_inner_rem || counted.is_some()).then(|| ctx.b.const_int(chunk_size, span));
    let one_const = ctx.b.const_int(1, span);
    let zero_const = ctx.b.const_int(0, span);

    let mut entry_ints = Vec::with_capacity(vars.ints.len());
    for var in &vars.ints {
        entry_ints.push(ctx.b.load_local_int(var.slot, span));
    }
    let mut entry_bytes = Vec::with_capacity(vars.bytes.len());
    for var in &vars.bytes {
        entry_bytes.push(ctx.b.load_local_bytes(var.slot, span));
    }
    let entry_state = LiveState {
        ints: entry_ints,
        bytes: entry_bytes,
        dirty: vec![zero_const; vars.dirty_slots.len()],
        status: init_status,
        iter: init_iter,
        rem: None,
    };
    ctx.b.jump(header, entry_state.to_args(false));

    // Outer header / single-counter strip-mined inner loop / generic inner countdown header.
    let mut counted_chunk_end = None;
    let body_state = if let (Some(cl), Some(bstate)) = (counted, counted_body_state) {
        ctx.b.switch_to_block(header);
        ctx.store_outputs(&header_state, iter_slot, control.status);
        ctx.b.safepoint(deopt_header, span);

        let cur_iv = header_state.ints[cl.iv];
        let eff_bound = match cl.bound {
            CountedBound::Const(b) => ctx.b.const_int(b, span),
            CountedBound::Var(idx) => header_state.ints[idx],
        };
        let has_more = ctx.b.icmp(CmpOp::Lt, cur_iv, eff_bound, span);
        let compute_bb = ctx.b.create_block();
        let add_chunk_bb = ctx.b.create_block();
        let preheader_bb = ctx.b.create_block();
        let chunk_end = ctx.b.add_block_param(preheader_bb, MirTy::Int64);
        ctx.b.branch(
            has_more,
            compute_bb,
            vec![],
            exit_bb,
            header_state.to_args(false),
        );

        ctx.b.switch_to_block(compute_bb);
        let chunk_span = chunk_const.expect("chunk const");
        match cl.bound {
            CountedBound::Const(b) => {
                if let Some(thresh) = b.checked_sub(chunk_size) {
                    let thresh_v = ctx.b.const_int(thresh, span);
                    let use_chunk = ctx.b.icmp(CmpOp::Lt, cur_iv, thresh_v, span);
                    ctx.b.branch(
                        use_chunk,
                        add_chunk_bb,
                        vec![],
                        preheader_bb,
                        vec![eff_bound],
                    );
                } else {
                    ctx.b.jump(preheader_bb, vec![eff_bound]);
                }
            }
            CountedBound::Var(_) => {
                let check_thresh_bb = ctx.b.create_block();
                let min_safe = ctx.b.const_int(i64::MIN + chunk_size, span);
                let can_sub = ctx.b.icmp(CmpOp::Ge, eff_bound, min_safe, span);
                ctx.b.branch(
                    can_sub,
                    check_thresh_bb,
                    vec![],
                    preheader_bb,
                    vec![eff_bound],
                );
                ctx.b.switch_to_block(check_thresh_bb);
                let thresh_v = ctx.b.isub(eff_bound, chunk_span, span);
                let use_chunk = ctx.b.icmp(CmpOp::Lt, cur_iv, thresh_v, span);
                ctx.b.branch(
                    use_chunk,
                    add_chunk_bb,
                    vec![],
                    preheader_bb,
                    vec![eff_bound],
                );
            }
        }
        ctx.b.switch_to_block(add_chunk_bb);
        let stepped = ctx.b.iadd(cur_iv, chunk_span, span);
        ctx.b.jump(preheader_bb, vec![stepped]);

        ctx.b.switch_to_block(preheader_bb);
        if matches!(plan.kind, LoopKind::While(_)) {
            let mut body_entry = header_state.clone();
            body_entry.status = zero_const;
            ctx.b.jump(body_bb, body_entry.to_args(false));
        } else {
            ctx.b.jump(body_bb, header_state.to_args(false));
        }

        counted_chunk_end = Some((cl.iv, chunk_end));
        bstate
    } else {
        let active_state = if let (Some(ih), Some(istate)) = (inner_header, inner_state) {
            ctx.b.switch_to_block(header);
            ctx.store_outputs(&header_state, iter_slot, control.status);
            ctx.b.safepoint(deopt_header, span);

            let mut ih_args = header_state.to_args(false);
            ih_args.push(chunk_const.expect("chunk const"));
            ctx.b.jump(ih, ih_args);

            ctx.b.switch_to_block(ih);
            istate
        } else {
            ctx.b.switch_to_block(header);
            ctx.b.safepoint(deopt_header, span);
            header_state
        };

        // Loop header condition / iterator step.
        let hdr_exit = ih_exit_bb.unwrap_or(exit_bb);
        let hdr_exit_rem = ih_exit_bb.is_some();
        match &plan.kind {
            LoopKind::While(cond) => {
                let (flag, mut after_cond) = ctx.lower_cond(cond, active_state)?;
                ctx.b.branch(
                    flag,
                    body_bb,
                    vec![],
                    hdr_exit,
                    after_cond.to_args(hdr_exit_rem),
                );
                after_cond.status = zero_const;
                after_cond
            }
            LoopKind::Until(cond) => {
                let (flag, mut after_cond) = ctx.lower_cond(cond, active_state)?;
                let keep_going = ctx.b.bool_not(flag, span);
                ctx.b.branch(
                    keep_going,
                    body_bb,
                    vec![],
                    hdr_exit,
                    after_cond.to_args(hdr_exit_rem),
                );
                after_cond.status = one_const;
                after_cond
            }
            LoopKind::CFor { cond, .. } => {
                let mut after_cond = active_state;
                if let Some(cid) = cond {
                    let flag = ctx.lower_arith_cond(*cid, &mut after_cond)?;
                    ctx.b.branch(
                        flag,
                        body_bb,
                        vec![],
                        hdr_exit,
                        after_cond.to_args(hdr_exit_rem),
                    );
                } else {
                    ctx.b.jump(body_bb, vec![]);
                }
                after_cond
            }
            LoopKind::Repeat => {
                let cur_rem = active_state.iter.expect("repeat iter");
                let has_more = ctx.b.icmp(CmpOp::Gt, cur_rem, zero_const, span);
                let exit_args = active_state.to_args(hdr_exit_rem);
                let step_bb = ctx.b.create_block();
                ctx.b.branch(has_more, step_bb, vec![], hdr_exit, exit_args);
                ctx.b.switch_to_block(step_bb);
                let mut next_state = active_state;
                next_state.iter = Some(ctx.b.isub(cur_rem, one_const, span));
                ctx.b.jump(body_bb, vec![]);
                next_state
            }
            LoopKind::ForIn { var, iter_arr_slot } => {
                let cur_idx = active_state.iter.expect("for-in iter");
                let total_len = iter_len_val.expect("for-in len");
                let has_more = ctx.b.icmp(CmpOp::Lt, cur_idx, total_len, span);
                let exit_args = active_state.to_args(hdr_exit_rem);
                let step_bb = ctx.b.create_block();
                ctx.b.branch(has_more, step_bb, vec![], hdr_exit, exit_args);
                ctx.b.switch_to_block(step_bb);
                let raw_elem = ctx.b.array_get(*iter_arr_slot, cur_idx, false, span);
                let elem = ctx.b.bytes_copy(raw_elem, vars.bytes[*var].slot, span);
                let mut next_state = active_state;
                ctx.set_bytes(*var, elem, &mut next_state);
                next_state.iter = Some(ctx.b.iadd(cur_idx, one_const, span));
                ctx.b.jump(body_bb, vec![]);
                next_state
            }
        }
    };

    // Body.
    ctx.b.switch_to_block(body_bb);
    if let Some(after_body) = ctx.lower_stmt(&plan.body, body_state) {
        ctx.b.jump(latch_bb, after_body.to_args(true));
    }

    // Latch: execute CFor step (if any), then chunked inner/outer backedge or transactional commit.
    ctx.b.switch_to_block(latch_bb);
    let mut post_latch = latch_state;
    if let LoopKind::CFor {
        step: Some(step_id),
        ..
    } = plan.kind
    {
        let _ = ctx.lower_arith_val(step_id, &mut post_latch)?;
    }

    if let Some((iv, chunk_end)) = counted_chunk_end {
        let stay_inner = ctx.b.icmp(CmpOp::Lt, post_latch.ints[iv], chunk_end, span);
        let exit_args = post_latch.to_args(false);
        let body_args = if matches!(plan.kind, LoopKind::While(_)) {
            let mut body_post = post_latch.clone();
            body_post.status = zero_const;
            body_post.to_args(false)
        } else {
            exit_args.clone()
        };
        ctx.b.branch(
            stay_inner,
            body_bb,
            body_args,
            mark_ran_bb.expect("mark_ran_bb"),
            exit_args,
        );
    } else if let Some(ih) = inner_header {
        let next_rem = ctx
            .b
            .isub(post_latch.rem.expect("latch rem"), one_const, span);
        let stay_inner = ctx.b.icmp(CmpOp::Gt, next_rem, zero_const, span);
        let outer_args = post_latch.to_args(false);
        let mut inner_args = Vec::with_capacity(outer_args.len() + 1);
        inner_args.extend_from_slice(&outer_args);
        inner_args.push(next_rem);
        ctx.b.branch(
            stay_inner,
            ih,
            inner_args,
            mark_ran_bb.expect("mark_ran_bb"),
            outer_args,
        );
    } else {
        ctx.b.store_local_int(control.body_ran, one_const, span);
        ctx.store_outputs(&post_latch, iter_slot, control.status);
        if footprint.array_vars.iter().any(|a| a.written) {
            ctx.b.array_commit(span);
        }
        ctx.b.jump(header, post_latch.to_args(false));
    }

    if let (Some(mr_bb), Some(mr_state)) = (mark_ran_bb, mark_ran_state) {
        ctx.b.switch_to_block(mr_bb);
        ctx.b.store_local_int(control.body_ran, one_const, span);
        ctx.b.jump(header, mr_state.to_args(false));
    }
    if let (Some(ie_bb), Some(ie_state)) = (ih_exit_bb, ih_exit_state) {
        ctx.b.switch_to_block(ie_bb);
        let ran = ctx.b.icmp(
            CmpOp::Ne,
            ie_state.rem.expect("ih_exit rem"),
            chunk_const.expect("chunk const"),
            span,
        );
        let args = ie_state.to_args(false);
        ctx.b
            .branch(ran, break_exit_bb, args.clone(), exit_bb, args);
    }
    ctx.b.switch_to_block(break_exit_bb);
    ctx.b.store_local_int(control.body_ran, one_const, span);
    ctx.b.jump(exit_bb, break_exit_state.to_args(false));

    // Exit: commit final state (exact shell status stored in `control.status`) and return cleanly.
    ctx.b.switch_to_block(exit_bb);
    ctx.store_outputs(&exit_state, iter_slot, control.status);
    let ok_status = ctx.b.int_to_status(one_const, span);
    ctx.b.ret(ok_status);

    let patterns = ctx.patterns;
    let mir = b.build_verified().ok()?;
    let mut slots = SlotLayout::new(footprint, vars, control, patterns);
    slots.total_local_slots += usize::from(has_iter) + usize::from(iter_len_slot.is_some());
    slots.max_inline_depth = plan.max_inline_depth;
    let layout = LoopLayout {
        slots,
        iter_slot,
        iter_len_slot,
        inlined_funcs: plan.inlined_funcs.clone(),
    };
    Some((mir, layout))
}

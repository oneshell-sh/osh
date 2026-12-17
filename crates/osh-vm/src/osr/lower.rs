//! Top-level SSA MIR loop builder for analyzed Tier-2 Forge OSR loops.

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, HirUnit};
use osh_mir::{CmpOp, DeoptPoint, LocalSlot, LocalSlotMeta, MirBuilder, MirFunction, MirTy};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::osr::lower_stmt::{LiveState, MirLowerCtx};
use crate::osr::plan::{
    OsrArrayVar, OsrAssocVar, OsrBytesExpr, OsrBytesVar, OsrCond, OsrIntExpr, OsrIntVar,
    OsrLoopKind, OsrLoopPlan, OsrStmt,
};

/// Complete slot layout binding MIR `LocalSlot`s to shell variables, iterators, and patterns.
#[derive(Clone, Debug)]
pub(super) struct OsrSlotLayout {
    pub(super) int_vars: Vec<OsrIntVar>,
    pub(super) bytes_vars: Vec<OsrBytesVar>,
    pub(super) array_vars: Vec<OsrArrayVar>,
    pub(super) assoc_vars: Vec<OsrAssocVar>,
    pub(super) iter_slot: Option<LocalSlot>,
    pub(super) iter_len_slot: Option<LocalSlot>,
    pub(super) for_in_var: Option<usize>,
    pub(super) is_repeat: bool,
    pub(super) epoch_slot: LocalSlot,
    pub(super) status_slot: LocalSlot,
    pub(super) total_local_slots: usize,
    pub(super) has_bytes_len: bool,
    pub(super) has_array_index_get: bool,
    pub(super) has_assoc_get: bool,
    pub(super) has_assoc_set: bool,
    pub(super) uses_flow_builtins: bool,
    pub(super) trim_pat_indices: Vec<usize>,
    pub(super) match_pat_raws: Vec<(usize, SmallBytes)>,
}

/// Lowers an [`OsrLoopPlan`] into a verified SSA [`MirFunction`] plus its slot layout.
pub(super) fn build_osr_mir(
    unit: &HirUnit,
    plan: &OsrLoopPlan,
    dialect: DialectId,
    array_base: ArrayBase,
) -> Option<(MirFunction, OsrSlotLayout)> {
    let span = plan.span;
    let mut b = MirBuilder::new(None, dialect);

    let add_slot = |b: &mut MirBuilder, name: Symbol, ty: MirTy| {
        b.add_local(LocalSlotMeta {
            name,
            speculated_ty: ty,
            escapes_to_dynamic: false,
        })
    };

    let mut int_vars = plan.int_vars.clone();
    let mut int_index = FxHashMap::default();
    for (idx, var) in int_vars.iter_mut().enumerate() {
        var.slot = add_slot(&mut b, var.sym, MirTy::Int64);
        int_index.insert(var.sym, idx);
    }

    let mut bytes_vars = plan.bytes_vars.clone();
    let mut bytes_index = FxHashMap::default();
    for (idx, var) in bytes_vars.iter_mut().enumerate() {
        var.slot = add_slot(&mut b, var.sym, MirTy::Bytes);
        bytes_index.insert(var.sym, idx);
    }

    let mut dirty_slots = Vec::new();
    let mut int_dirty_idx = vec![None; int_vars.len()];
    for (idx, var) in int_vars.iter_mut().enumerate() {
        if var.written && var.conditionally_written {
            let slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
            var.dirty_slot = Some(slot);
            int_dirty_idx[idx] = Some(dirty_slots.len());
            dirty_slots.push(slot);
        }
    }
    let mut bytes_dirty_idx = vec![None; bytes_vars.len()];
    for (idx, var) in bytes_vars.iter_mut().enumerate() {
        if var.written && var.conditionally_written {
            let slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
            var.dirty_slot = Some(slot);
            bytes_dirty_idx[idx] = Some(dirty_slots.len());
            dirty_slots.push(slot);
        }
    }

    let is_repeat = matches!(plan.kind, OsrLoopKind::Repeat);
    let for_in_var = match plan.kind {
        OsrLoopKind::ForIn { var, .. } => Some(var),
        _ => None,
    };
    let has_iter = is_repeat || for_in_var.is_some();

    let iter_slot = has_iter.then(|| add_slot(&mut b, Symbol(0), MirTy::Int64));
    let iter_len_slot = for_in_var
        .is_some()
        .then(|| add_slot(&mut b, Symbol(0), MirTy::Int64));
    let epoch_slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
    let status_slot = add_slot(&mut b, Symbol(0), MirTy::Int64);
    let total_local_slots = int_vars.len()
        + bytes_vars.len()
        + dirty_slots.len()
        + usize::from(iter_slot.is_some())
        + usize::from(iter_len_slot.is_some())
        + 2;

    let has_fallible = plan.has_fallible_arith;
    let counted = (!has_fallible)
        .then(|| detect_counted_loop(unit, plan, &int_index))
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

    let deopt_header = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: SmallVec::new(),
    });

    let mut ctx = MirLowerCtx {
        b: &mut b,
        unit,
        int_vars: &int_vars,
        int_index: &int_index,
        int_dirty_idx: &int_dirty_idx,
        bytes_vars: &bytes_vars,
        bytes_index: &bytes_index,
        bytes_dirty_idx: &bytes_dirty_idx,
        dirty_slots: &dirty_slots,
        array_base,
        has_fallible,
        has_iter,
        has_inner_rem,
        latch_bb,
        exit_bb,
        span,
        lit_dedup: FxHashMap::default(),
        trim_pat_indices: Vec::new(),
        match_pat_raws: Vec::new(),
    };

    let header_state = ctx.add_state_params(header, false);
    let inner_state = inner_header.map(|ih| ctx.add_state_params(ih, true));
    let counted_body_state = counted.map(|_| ctx.add_state_params(body_bb, false));
    let latch_state = ctx.add_state_params(latch_bb, true);
    let exit_state = ctx.add_state_params(exit_bb, false);

    // Entry: guard scope_epoch once, load initial slots, jump to outer header.
    ctx.b.switch_to_block(entry);
    let expected_epoch = ctx.b.load_local_int(epoch_slot, span);
    ctx.b.guard_epoch(expected_epoch, deopt_header, span);
    let init_truth = ctx.b.load_local_int(status_slot, span);
    let init_iter = iter_slot.map(|s| ctx.b.load_local_int(s, span));
    let iter_len_val = iter_len_slot.map(|s| ctx.b.load_local_int(s, span));
    let chunk_size = if bytes_vars.is_empty() && !plan.has_assoc_set {
        if counted.is_some() { 4096 } else { 1024 }
    } else if !plan.has_assoc_set && counted.is_some() {
        1024
    } else {
        256
    };
    let chunk_const =
        (has_inner_rem || counted.is_some()).then(|| ctx.b.const_int(chunk_size, span));
    let one_const = ctx.b.const_int(1, span);
    let zero_const = ctx.b.const_int(0, span);

    let mut entry_ints = Vec::with_capacity(int_vars.len());
    for var in &int_vars {
        entry_ints.push(ctx.b.load_local_int(var.slot, span));
    }
    let mut entry_bytes = Vec::with_capacity(bytes_vars.len());
    for var in &bytes_vars {
        entry_bytes.push(ctx.b.load_local_bytes(var.slot, span));
    }
    let entry_state = LiveState {
        ints: entry_ints,
        bytes: entry_bytes,
        dirty: vec![zero_const; dirty_slots.len()],
        truth: init_truth,
        iter: init_iter,
        rem: None,
    };
    ctx.b.jump(header, entry_state.to_args(false));

    // Outer header / single-counter strip-mined inner loop / generic inner countdown header.
    let mut counted_chunk_end = None;
    let body_state = if let (Some(cl), Some(bstate)) = (counted, counted_body_state) {
        ctx.b.switch_to_block(header);
        emit_slot_stores(&mut ctx, &header_state, iter_slot, status_slot);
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
        ctx.b.jump(body_bb, header_state.to_args(false));

        counted_chunk_end = Some((cl.iv, chunk_end));
        bstate
    } else {
        let active_state = if let (Some(ih), Some(istate)) = (inner_header, inner_state) {
            ctx.b.switch_to_block(header);
            emit_slot_stores(&mut ctx, &header_state, iter_slot, status_slot);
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
        match &plan.kind {
            OsrLoopKind::While(cond) => {
                let (flag, after_cond) = ctx.lower_cond(cond, active_state)?;
                ctx.b
                    .branch(flag, body_bb, vec![], exit_bb, after_cond.to_args(false));
                after_cond
            }
            OsrLoopKind::Until(cond) => {
                let (flag, after_cond) = ctx.lower_cond(cond, active_state)?;
                let keep_going = ctx.b.bool_not(flag, span);
                ctx.b.branch(
                    keep_going,
                    body_bb,
                    vec![],
                    exit_bb,
                    after_cond.to_args(false),
                );
                after_cond
            }
            OsrLoopKind::CFor { cond, .. } => {
                let mut after_cond = active_state;
                if let Some(cid) = cond {
                    let flag = ctx.lower_arith_cond(
                        *cid,
                        &mut after_cond.ints,
                        &after_cond.bytes,
                        &mut after_cond.dirty,
                    )?;
                    ctx.b
                        .branch(flag, body_bb, vec![], exit_bb, after_cond.to_args(false));
                } else {
                    ctx.b.jump(body_bb, vec![]);
                }
                after_cond
            }
            OsrLoopKind::Repeat => {
                let cur_rem = active_state.iter.expect("repeat iter");
                let has_more = ctx.b.icmp(CmpOp::Gt, cur_rem, zero_const, span);
                let exit_args = active_state.to_args(false);
                let step_bb = ctx.b.create_block();
                ctx.b.branch(has_more, step_bb, vec![], exit_bb, exit_args);
                ctx.b.switch_to_block(step_bb);
                let mut next_state = active_state;
                next_state.iter = Some(ctx.b.isub(cur_rem, one_const, span));
                ctx.b.jump(body_bb, vec![]);
                next_state
            }
            OsrLoopKind::ForIn { var, iter_arr_slot } => {
                let cur_idx = active_state.iter.expect("for-in iter");
                let total_len = iter_len_val.expect("for-in len");
                let has_more = ctx.b.icmp(CmpOp::Lt, cur_idx, total_len, span);
                let exit_args = active_state.to_args(false);
                let step_bb = ctx.b.create_block();
                ctx.b.branch(has_more, step_bb, vec![], exit_bb, exit_args);
                ctx.b.switch_to_block(step_bb);
                let raw_elem = ctx.b.array_get(*iter_arr_slot, cur_idx, false, span);
                let elem = ctx.b.bytes_copy(raw_elem, bytes_vars[*var].slot, span);
                let mut next_state = active_state;
                next_state.bytes[*var] = elem;
                ctx.mark_bytes_dirty(*var, &mut next_state.dirty);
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
    if let OsrLoopKind::CFor {
        step: Some(step_id),
        ..
    } = plan.kind
    {
        let _ = ctx.lower_arith_val(
            step_id,
            &mut post_latch.ints,
            &post_latch.bytes,
            &mut post_latch.dirty,
        )?;
    }

    if let Some((iv, chunk_end)) = counted_chunk_end {
        let stay_inner = ctx.b.icmp(CmpOp::Lt, post_latch.ints[iv], chunk_end, span);
        let args = post_latch.to_args(false);
        ctx.b
            .branch(stay_inner, body_bb, args.clone(), header, args);
    } else if let Some(ih) = inner_header {
        let next_rem = ctx
            .b
            .isub(post_latch.rem.expect("latch rem"), one_const, span);
        let stay_inner = ctx.b.icmp(CmpOp::Gt, next_rem, zero_const, span);
        let outer_args = post_latch.to_args(false);
        let mut inner_args = Vec::with_capacity(outer_args.len() + 1);
        inner_args.extend_from_slice(&outer_args);
        inner_args.push(next_rem);
        ctx.b.branch(stay_inner, ih, inner_args, header, outer_args);
    } else {
        emit_slot_stores(&mut ctx, &post_latch, iter_slot, status_slot);
        ctx.b.jump(header, post_latch.to_args(false));
    }

    // Exit: commit final state and return exact Zsh exit status.
    ctx.b.switch_to_block(exit_bb);
    emit_slot_stores(&mut ctx, &exit_state, iter_slot, status_slot);
    let status = ctx.b.int_to_status(exit_state.truth, span);
    ctx.b.ret(status);

    let trim_pat_indices = ctx.trim_pat_indices;
    let match_pat_raws = ctx.match_pat_raws;

    let mir = b.build_verified().ok()?;
    let layout = OsrSlotLayout {
        int_vars,
        bytes_vars,
        array_vars: plan.array_vars.clone(),
        assoc_vars: plan.assoc_vars.clone(),
        iter_slot,
        iter_len_slot,
        for_in_var,
        is_repeat,
        epoch_slot,
        status_slot,
        total_local_slots,
        has_bytes_len: plan.has_bytes_len,
        has_array_index_get: plan.has_array_index_get,
        has_assoc_get: plan.has_assoc_get,
        has_assoc_set: plan.has_assoc_set,
        uses_flow_builtins: plan.uses_flow_builtins,
        trim_pat_indices,
        match_pat_raws,
    };
    Some((mir, layout))
}

fn emit_slot_stores(
    ctx: &mut MirLowerCtx<'_>,
    state: &LiveState,
    iter_slot: Option<LocalSlot>,
    status_slot: LocalSlot,
) {
    for (idx, var) in ctx.int_vars.iter().enumerate() {
        if var.written {
            ctx.b.store_local_int(var.slot, state.ints[idx], ctx.span);
        }
    }
    for (idx, var) in ctx.bytes_vars.iter().enumerate() {
        if var.written {
            ctx.b
                .store_local_bytes(var.slot, state.bytes[idx], ctx.span);
        }
    }
    for (idx, &slot) in ctx.dirty_slots.iter().enumerate() {
        ctx.b.store_local_int(slot, state.dirty[idx], ctx.span);
    }
    if let (Some(slot), Some(val)) = (iter_slot, state.iter) {
        ctx.b.store_local_int(slot, val, ctx.span);
    }
    ctx.b.store_local_int(status_slot, state.truth, ctx.span);
}

#[derive(Copy, Clone)]
enum CountedBound {
    Const(i64),
    Var(usize),
}

#[derive(Copy, Clone)]
struct CountedLoop {
    iv: usize,
    bound: CountedBound,
}

fn detect_counted_loop(
    unit: &HirUnit,
    plan: &OsrLoopPlan,
    int_index: &FxHashMap<Symbol, usize>,
) -> Option<CountedLoop> {
    match &plan.kind {
        OsrLoopKind::While(OsrCond::Arith(cond_id)) => {
            let (iv, iv_sym, bound) = match_arith_upper_bound(unit, *cond_id, plan, int_index)?;
            if stmt_has_continue(&plan.body)
                || !body_has_sole_unit_inc(unit, &plan.body, iv, iv_sym)
            {
                return None;
            }
            Some(CountedLoop { iv, bound })
        }
        OsrLoopKind::While(OsrCond::IntCmp {
            op: op @ (CmpOp::Lt | CmpOp::Le),
            lhs: OsrIntExpr::Var(iv),
            rhs,
        }) => {
            let iv_sym = plan.int_vars[*iv].sym;
            let bound = match rhs {
                OsrIntExpr::Const(b) => CountedBound::Const(if *op == CmpOp::Le {
                    b.checked_add(1)?
                } else {
                    *b
                }),
                OsrIntExpr::Var(b_idx)
                    if *op == CmpOp::Lt && *b_idx != *iv && !plan.int_vars[*b_idx].written =>
                {
                    CountedBound::Var(*b_idx)
                }
                _ => return None,
            };
            if stmt_has_continue(&plan.body)
                || !body_has_sole_unit_inc(unit, &plan.body, *iv, iv_sym)
            {
                return None;
            }
            Some(CountedLoop { iv: *iv, bound })
        }
        OsrLoopKind::CFor {
            cond: Some(cond_id),
            step: Some(step_id),
        } => {
            let (iv, iv_sym, bound) = match_arith_upper_bound(unit, *cond_id, plan, int_index)?;
            if !is_unit_inc_of(unit, *step_id, iv_sym)
                || stmt_writes_int_var(unit, &plan.body, iv, iv_sym)
            {
                return None;
            }
            Some(CountedLoop { iv, bound })
        }
        _ => None,
    }
}

fn match_arith_upper_bound(
    unit: &HirUnit,
    cond_id: ArithId,
    plan: &OsrLoopPlan,
    int_index: &FxHashMap<Symbol, usize>,
) -> Option<(usize, Symbol, CountedBound)> {
    let ArithExpr::Binary { op, lhs, rhs } = unit.arith(cond_id)?.0 else {
        return None;
    };
    if !matches!(op, ArithBinOp::Lt | ArithBinOp::Le) {
        return None;
    }
    let ArithExpr::Var(iv_sym) = unit.arith(lhs)?.0 else {
        return None;
    };
    let iv = *int_index.get(&iv_sym)?;
    let bound = match unit.arith(rhs)?.0 {
        ArithExpr::Int(b) => CountedBound::Const(if op == ArithBinOp::Le {
            b.checked_add(1)?
        } else {
            b
        }),
        ArithExpr::Var(b_sym) if op == ArithBinOp::Lt => {
            let b_idx = *int_index.get(&b_sym)?;
            if b_idx == iv || plan.int_vars[b_idx].written {
                return None;
            }
            CountedBound::Var(b_idx)
        }
        _ => return None,
    };
    Some((iv, iv_sym, bound))
}

fn is_unit_inc_of(unit: &HirUnit, id: ArithId, sym: Symbol) -> bool {
    let is_sym =
        |a: ArithId| matches!(unit.arith(a).map(|(e, _)| e), Some(ArithExpr::Var(v)) if *v == sym);
    let is_one = |a: ArithId| matches!(unit.arith(a).map(|(e, _)| e), Some(ArithExpr::Int(1)));
    match unit.arith(id).map(|(e, _)| e) {
        Some(ArithExpr::PreInc { var, index: None } | ArithExpr::PostInc { var, index: None }) => {
            *var == sym
        }
        Some(ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target,
            index: None,
            value,
        }) if *target == sym => is_one(*value),
        Some(ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target,
            index: None,
            value,
        }) if *target == sym => matches!(
            unit.arith(*value).map(|(e, _)| e),
            Some(ArithExpr::Binary { op: ArithBinOp::Add, lhs, rhs })
                if (is_sym(*lhs) && is_one(*rhs)) || (is_sym(*rhs) && is_one(*lhs))
        ),
        _ => false,
    }
}

fn body_has_sole_unit_inc(unit: &HirUnit, body: &OsrStmt, iv: usize, iv_sym: Symbol) -> bool {
    let items: &[OsrStmt] = match body {
        OsrStmt::Seq(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    let mut found_inc = false;
    for stmt in items {
        match stmt {
            OsrStmt::Arith(aid) if is_unit_inc_of(unit, *aid, iv_sym) => {
                if found_inc {
                    return false;
                }
                found_inc = true;
            }
            other => {
                if stmt_writes_int_var(unit, other, iv, iv_sym) {
                    return false;
                }
            }
        }
    }
    found_inc
}

fn stmt_has_continue(stmt: &OsrStmt) -> bool {
    match stmt {
        OsrStmt::Continue => true,
        OsrStmt::Seq(items) => items.iter().any(stmt_has_continue),
        OsrStmt::If {
            branches,
            else_body,
        } => {
            branches.iter().any(|(_, b)| stmt_has_continue(b))
                || else_body.as_deref().is_some_and(stmt_has_continue)
        }
        OsrStmt::And { first, second } | OsrStmt::Or { first, second } => {
            stmt_has_continue(first) || stmt_has_continue(second)
        }
        OsrStmt::Not(inner) => stmt_has_continue(inner),
        _ => false,
    }
}

fn stmt_writes_int_var(unit: &HirUnit, stmt: &OsrStmt, iv: usize, iv_sym: Symbol) -> bool {
    match stmt {
        OsrStmt::Empty | OsrStmt::Break | OsrStmt::Continue => false,
        OsrStmt::Seq(items) => items
            .iter()
            .any(|s| stmt_writes_int_var(unit, s, iv, iv_sym)),
        OsrStmt::Arith(aid) => arith_writes_sym(unit, *aid, iv_sym),
        OsrStmt::Cond(c) => cond_writes_sym(unit, c, iv_sym),
        OsrStmt::IntAssign { dst, expr } => *dst == iv || int_expr_writes_sym(unit, expr, iv_sym),
        OsrStmt::BytesAssign { expr, .. } => bytes_expr_writes_sym(unit, expr, iv_sym),
        OsrStmt::AssocSet { key, val, .. } => {
            bytes_expr_writes_sym(unit, key, iv_sym) || bytes_expr_writes_sym(unit, val, iv_sym)
        }
        OsrStmt::If {
            branches,
            else_body,
        } => {
            branches.iter().any(|(c, b)| {
                cond_writes_sym(unit, c, iv_sym) || stmt_writes_int_var(unit, b, iv, iv_sym)
            }) || else_body
                .as_deref()
                .is_some_and(|e| stmt_writes_int_var(unit, e, iv, iv_sym))
        }
        OsrStmt::And { first, second } | OsrStmt::Or { first, second } => {
            stmt_writes_int_var(unit, first, iv, iv_sym)
                || stmt_writes_int_var(unit, second, iv, iv_sym)
        }
        OsrStmt::Not(inner) => stmt_writes_int_var(unit, inner, iv, iv_sym),
    }
}

fn cond_writes_sym(unit: &HirUnit, cond: &OsrCond, sym: Symbol) -> bool {
    match cond {
        OsrCond::Arith(aid) => arith_writes_sym(unit, *aid, sym),
        OsrCond::Not(c) => cond_writes_sym(unit, c, sym),
        OsrCond::And(a, b) | OsrCond::Or(a, b) => {
            cond_writes_sym(unit, a, sym) || cond_writes_sym(unit, b, sym)
        }
        OsrCond::IntCmp { lhs, rhs, .. } => {
            int_expr_writes_sym(unit, lhs, sym) || int_expr_writes_sym(unit, rhs, sym)
        }
        OsrCond::BytesNonEmpty(e)
        | OsrCond::BytesEmpty(e)
        | OsrCond::PatternMatch { src: e, .. } => bytes_expr_writes_sym(unit, e, sym),
        OsrCond::BytesEq { lhs, rhs, .. } => {
            bytes_expr_writes_sym(unit, lhs, sym) || bytes_expr_writes_sym(unit, rhs, sym)
        }
    }
}

fn int_expr_writes_sym(unit: &HirUnit, expr: &OsrIntExpr, sym: Symbol) -> bool {
    match expr {
        OsrIntExpr::Const(_) | OsrIntExpr::Var(_) => false,
        OsrIntExpr::Arith(aid) => arith_writes_sym(unit, *aid, sym),
        OsrIntExpr::BytesLen(b) => bytes_expr_writes_sym(unit, b, sym),
    }
}

fn bytes_expr_writes_sym(unit: &HirUnit, expr: &OsrBytesExpr, sym: Symbol) -> bool {
    match expr {
        OsrBytesExpr::Literal(_) | OsrBytesExpr::Var(_) | OsrBytesExpr::Trim { .. } => false,
        OsrBytesExpr::ArrayGet { index, .. } => int_expr_writes_sym(unit, index, sym),
        OsrBytesExpr::AssocGet { key, .. } => bytes_expr_writes_sym(unit, key, sym),
    }
}

fn arith_writes_sym(unit: &HirUnit, id: ArithId, sym: Symbol) -> bool {
    match unit.arith(id).map(|(e, _)| e) {
        Some(ArithExpr::Assign {
            target,
            index,
            value,
            ..
        }) => {
            *target == sym
                || index.is_some_and(|i| arith_writes_sym(unit, i, sym))
                || arith_writes_sym(unit, *value, sym)
        }
        Some(
            ArithExpr::PreInc { var, index }
            | ArithExpr::PreDec { var, index }
            | ArithExpr::PostInc { var, index }
            | ArithExpr::PostDec { var, index },
        ) => *var == sym || index.is_some_and(|i| arith_writes_sym(unit, i, sym)),
        Some(ArithExpr::Unary { expr, .. } | ArithExpr::Format { expr, .. }) => {
            arith_writes_sym(unit, *expr, sym)
        }
        Some(ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs }) => {
            arith_writes_sym(unit, *lhs, sym) || arith_writes_sym(unit, *rhs, sym)
        }
        Some(ArithExpr::Ternary {
            cond,
            then_expr,
            else_expr,
        }) => {
            arith_writes_sym(unit, *cond, sym)
                || arith_writes_sym(unit, *then_expr, sym)
                || arith_writes_sym(unit, *else_expr, sym)
        }
        _ => false,
    }
}

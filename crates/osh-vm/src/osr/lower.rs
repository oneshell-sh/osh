//! Top-level SSA MIR loop builder for analyzed Tier-2 Forge OSR loops.

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::HirUnit;
use osh_mir::{CmpOp, DeoptPoint, LocalSlot, LocalSlotMeta, MirBuilder, MirFunction, MirTy};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::osr::lower_stmt::{LiveState, MirLowerCtx};
use crate::osr::plan::{
    OsrArrayVar, OsrAssocVar, OsrBytesVar, OsrIntVar, OsrLoopKind, OsrLoopPlan,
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

    let mut int_vars = plan.int_vars.clone();
    let mut int_index = FxHashMap::default();
    for (idx, var) in int_vars.iter_mut().enumerate() {
        var.slot = b.add_local(LocalSlotMeta {
            name: var.sym,
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        int_index.insert(var.sym, idx);
    }

    let mut bytes_vars = plan.bytes_vars.clone();
    let mut bytes_index = FxHashMap::default();
    for (idx, var) in bytes_vars.iter_mut().enumerate() {
        var.slot = b.add_local(LocalSlotMeta {
            name: var.sym,
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        bytes_index.insert(var.sym, idx);
    }

    let mut dirty_slots = Vec::new();
    let mut int_dirty_idx = vec![None; int_vars.len()];
    for (idx, var) in int_vars.iter_mut().enumerate() {
        if var.written && var.conditionally_written {
            let slot = b.add_local(LocalSlotMeta {
                name: Symbol(0),
                speculated_ty: MirTy::Int64,
                escapes_to_dynamic: false,
            });
            var.dirty_slot = Some(slot);
            int_dirty_idx[idx] = Some(dirty_slots.len());
            dirty_slots.push(slot);
        }
    }
    let mut bytes_dirty_idx = vec![None; bytes_vars.len()];
    for (idx, var) in bytes_vars.iter_mut().enumerate() {
        if var.written && var.conditionally_written {
            let slot = b.add_local(LocalSlotMeta {
                name: Symbol(0),
                speculated_ty: MirTy::Int64,
                escapes_to_dynamic: false,
            });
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

    let iter_slot = has_iter.then(|| {
        b.add_local(LocalSlotMeta {
            name: Symbol(0),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        })
    });
    let iter_len_slot = for_in_var.is_some().then(|| {
        b.add_local(LocalSlotMeta {
            name: Symbol(0),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        })
    });
    let epoch_slot = b.add_local(LocalSlotMeta {
        name: Symbol(0),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let status_slot = b.add_local(LocalSlotMeta {
        name: Symbol(0),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let total_local_slots = int_vars.len()
        + bytes_vars.len()
        + dirty_slots.len()
        + usize::from(iter_slot.is_some())
        + usize::from(iter_len_slot.is_some())
        + 2;

    let has_fallible = plan.has_fallible_arith;
    let has_inner_rem = !has_fallible;

    let entry = b.create_block();
    let header = b.create_loop_header();
    let inner_header = has_inner_rem.then(|| b.create_loop_header());
    let body_bb = b.create_block();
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
        1024
    } else {
        256
    };
    let chunk_const = has_inner_rem.then(|| ctx.b.const_int(chunk_size, span));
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

    // Outer header / inner hot header.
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
    let body_state = match &plan.kind {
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

    if let Some(ih) = inner_header {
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

//! SSA MIR lowering for analyzed Tier-2 Forge OSR loops.

use osh_core::{DialectId, Span, Symbol};
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, HirUnit};
use osh_mir::{
    CmpOp, DeoptPoint, LocalSlot, LocalSlotMeta, MirBuilder, MirFunction, MirTy, MirVal,
};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::osr::analyze::{OsrBytesVar, OsrIntVar, OsrLoopPlan, OsrStmt};

/// Complete slot layout binding MIR `LocalSlot`s to shell variable symbols.
#[derive(Clone, Debug)]
pub(super) struct OsrSlotLayout {
    pub(super) int_vars: Vec<OsrIntVar>,
    pub(super) bytes_vars: Vec<OsrBytesVar>,
    pub(super) epoch_slot: LocalSlot,
    pub(super) status_slot: LocalSlot,
    pub(super) total_local_slots: usize,
    pub(super) total_bytes_slots: usize,
}

/// Lowers an [`OsrLoopPlan`] into a verified SSA [`MirFunction`] plus its slot layout.
pub(super) fn build_osr_mir(
    unit: &HirUnit,
    plan: &OsrLoopPlan,
    dialect: DialectId,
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
    for var in &mut bytes_vars {
        var.slot = b.add_local(LocalSlotMeta {
            name: var.sym,
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
    }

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
    let total_local_slots = int_vars.len() + bytes_vars.len() + 2;

    let mut pattern_indices: Vec<Option<u32>> = Vec::with_capacity(plan.stmts.len());
    let mut pattern_count = 0usize;
    for stmt in &plan.stmts {
        if let OsrStmt::TrimAssign { pattern, .. } = stmt {
            let pidx = b.add_pattern(pattern.clone());
            pattern_indices.push(Some(pidx));
            pattern_count += 1;
        } else {
            pattern_indices.push(None);
        }
    }

    let has_fallible = plan_has_fallible_arith(unit, plan);
    let entry = b.create_block();
    let header = b.create_loop_header();
    let inner_header = (!has_fallible).then(|| b.create_loop_header());
    let body_bb = b.create_block();
    let exit_bb = b.create_block();

    let header_ints: Vec<MirVal> = (0..int_vars.len())
        .map(|_| b.add_block_param(header, MirTy::Int64))
        .collect();
    let header_bytes: Vec<MirVal> = (0..bytes_vars.len())
        .map(|_| b.add_block_param(header, MirTy::Bytes))
        .collect();
    let header_truth = b.add_block_param(header, MirTy::Int64);

    let (inner_ints, inner_bytes, inner_truth, inner_rem) = if let Some(ih) = inner_header {
        let ii: Vec<MirVal> = (0..int_vars.len())
            .map(|_| b.add_block_param(ih, MirTy::Int64))
            .collect();
        let ib: Vec<MirVal> = (0..bytes_vars.len())
            .map(|_| b.add_block_param(ih, MirTy::Bytes))
            .collect();
        let it = b.add_block_param(ih, MirTy::Int64);
        let ir = b.add_block_param(ih, MirTy::Int64);
        (ii, ib, it, Some(ir))
    } else {
        (Vec::new(), Vec::new(), header_truth, None)
    };

    let exit_ints: Vec<MirVal> = (0..int_vars.len())
        .map(|_| b.add_block_param(exit_bb, MirTy::Int64))
        .collect();
    let exit_bytes: Vec<MirVal> = (0..bytes_vars.len())
        .map(|_| b.add_block_param(exit_bb, MirTy::Bytes))
        .collect();
    let exit_truth = b.add_block_param(exit_bb, MirTy::Int64);

    let deopt_header = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: SmallVec::new(),
    });

    // Entry: guard scope_epoch once at OSR entry, load initial slots, jump to loop header.
    b.switch_to_block(entry);
    let expected_epoch = b.load_local_int(epoch_slot, span);
    b.guard_epoch(expected_epoch, deopt_header, span);
    let init_truth = b.load_local_int(status_slot, span);
    let chunk_size = if bytes_vars.is_empty() { 1024 } else { 256 };
    let chunk_const = (!has_fallible).then(|| b.const_int(chunk_size, span));
    let one_const = (!has_fallible).then(|| b.const_int(1, span));
    let zero_const = (!has_fallible).then(|| b.const_int(0, span));
    let mut entry_args = Vec::with_capacity(int_vars.len() + bytes_vars.len() + 1);
    for var in &int_vars {
        entry_args.push(b.load_local_int(var.slot, span));
    }
    for var in &bytes_vars {
        entry_args.push(b.load_local_bytes(var.slot, span));
    }
    entry_args.push(init_truth);
    b.jump(header, entry_args);

    let (mut cur_ints, mut cur_bytes, active_truth) = if let Some(ih) = inner_header {
        // Outer header: flush live state once per chunk before polling pending signals.
        b.switch_to_block(header);
        for (idx, var) in int_vars.iter().enumerate() {
            if var.written {
                b.store_local_int(var.slot, header_ints[idx], span);
            }
        }
        for (idx, var) in bytes_vars.iter().enumerate() {
            if var.written {
                b.store_local_bytes(var.slot, header_bytes[idx], span);
            }
        }
        b.store_local_int(status_slot, header_truth, span);
        b.safepoint(deopt_header, span);

        let mut ih_args = Vec::with_capacity(int_vars.len() + bytes_vars.len() + 2);
        ih_args.extend_from_slice(&header_ints);
        ih_args.extend_from_slice(&header_bytes);
        ih_args.push(header_truth);
        ih_args.push(chunk_const.expect("chunk const"));
        b.jump(ih, ih_args);

        // Inner hot header: pure-register condition check, zero memory stores or signal polls.
        b.switch_to_block(ih);
        (inner_ints, inner_bytes, inner_truth)
    } else {
        // Fallible loop (contains div/rem): poll safepoint & commit every iteration.
        b.switch_to_block(header);
        b.safepoint(deopt_header, span);
        (header_ints, header_bytes, header_truth)
    };

    let cond_bool = lower_arith_cond(
        &mut b,
        unit,
        plan.cond_expr,
        &int_index,
        &mut cur_ints,
        span,
    )?;

    let mut exit_args = Vec::with_capacity(cur_ints.len() + cur_bytes.len() + 1);
    exit_args.extend_from_slice(&cur_ints);
    exit_args.extend_from_slice(&cur_bytes);
    exit_args.push(active_truth);
    b.branch(cond_bool, body_bb, vec![], exit_bb, exit_args);

    // Body: evaluate statements strictly in registers.
    b.switch_to_block(body_bb);
    let mut cur_truth = active_truth;
    for (stmt, pat_idx) in plan.stmts.iter().zip(pattern_indices.iter()) {
        match stmt {
            OsrStmt::Arith(arith_id) => {
                cur_truth =
                    lower_arith_val(&mut b, unit, *arith_id, &int_index, &mut cur_ints, span)?;
            }
            OsrStmt::ArithAssign { dst, expr } => {
                let val = lower_arith_val(&mut b, unit, *expr, &int_index, &mut cur_ints, span)?;
                cur_ints[*dst] = val;
                cur_truth = b.const_int(1, span);
            }
            OsrStmt::TrimAssign {
                dst,
                src,
                side,
                longest,
                ..
            } => {
                let trimmed = b.trim_fast(
                    cur_bytes[*src],
                    pat_idx.expect("trim pattern registered"),
                    *side,
                    *longest,
                    span,
                );
                cur_bytes[*dst] = trimmed;
                cur_truth = b.const_int(1, span);
            }
        }
    }

    if let Some(step) = plan.step_expr {
        let _ = lower_arith_val(&mut b, unit, step, &int_index, &mut cur_ints, span)?;
    }

    if let Some(ih) = inner_header {
        let next_rem = b.isub(
            inner_rem.expect("inner_rem"),
            one_const.expect("one_const"),
            span,
        );
        let stay_inner = b.icmp(CmpOp::Gt, next_rem, zero_const.expect("zero_const"), span);
        let mut outer_args = Vec::with_capacity(cur_ints.len() + cur_bytes.len() + 1);
        outer_args.extend_from_slice(&cur_ints);
        outer_args.extend_from_slice(&cur_bytes);
        outer_args.push(cur_truth);
        let mut inner_args = Vec::with_capacity(outer_args.len() + 1);
        inner_args.extend_from_slice(&outer_args);
        inner_args.push(next_rem);
        b.branch(stay_inner, ih, inner_args, header, outer_args);
    } else {
        // End-of-iteration transactional commit to local_slots for fallible loops.
        for (idx, var) in int_vars.iter().enumerate() {
            if var.written {
                b.store_local_int(var.slot, cur_ints[idx], span);
            }
        }
        for (idx, var) in bytes_vars.iter().enumerate() {
            if var.written {
                b.store_local_bytes(var.slot, cur_bytes[idx], span);
            }
        }
        b.store_local_int(status_slot, cur_truth, span);

        let mut back_args = Vec::with_capacity(cur_ints.len() + cur_bytes.len() + 1);
        back_args.extend_from_slice(&cur_ints);
        back_args.extend_from_slice(&cur_bytes);
        back_args.push(cur_truth);
        b.jump(header, back_args);
    }

    // Exit: store final post-condition values and return exact Zsh loop exit status.
    b.switch_to_block(exit_bb);
    for (idx, var) in int_vars.iter().enumerate() {
        if var.written {
            b.store_local_int(var.slot, exit_ints[idx], span);
        }
    }
    for (idx, var) in bytes_vars.iter().enumerate() {
        if var.written {
            b.store_local_bytes(var.slot, exit_bytes[idx], span);
        }
    }
    b.store_local_int(status_slot, exit_truth, span);
    let status = b.int_to_status(exit_truth, span);
    b.ret(status);

    let mir = b.build_verified().ok()?;
    let total_bytes_slots = bytes_vars.len() + pattern_count * 2;
    let layout = OsrSlotLayout {
        int_vars,
        bytes_vars,
        epoch_slot,
        status_slot,
        total_local_slots,
        total_bytes_slots,
    };
    Some((mir, layout))
}

fn lower_arith_cond(
    b: &mut MirBuilder,
    unit: &HirUnit,
    id: ArithId,
    int_index: &FxHashMap<Symbol, usize>,
    cur_ints: &mut [MirVal],
    span: Span,
) -> Option<MirVal> {
    if let ArithExpr::Binary { op, lhs, rhs } = unit.arith(id)?.0
        && let Some(cmp) = binop_to_cmp(op)
    {
        let l = lower_arith_val(b, unit, lhs, int_index, cur_ints, span)?;
        let r = lower_arith_val(b, unit, rhs, int_index, cur_ints, span)?;
        return Some(b.icmp(cmp, l, r, span));
    }
    let v = lower_arith_val(b, unit, id, int_index, cur_ints, span)?;
    let zero = b.const_int(0, span);
    Some(b.icmp(CmpOp::Ne, v, zero, span))
}

fn lower_arith_val(
    b: &mut MirBuilder,
    unit: &HirUnit,
    id: ArithId,
    int_index: &FxHashMap<Symbol, usize>,
    cur_ints: &mut [MirVal],
    span: Span,
) -> Option<MirVal> {
    match unit.arith(id)?.0 {
        ArithExpr::Int(n) => Some(b.const_int(n, span)),
        ArithExpr::Var(sym) => Some(cur_ints[*int_index.get(&sym)?]),
        ArithExpr::Unary { op, expr } => {
            let v = lower_arith_val(b, unit, expr, int_index, cur_ints, span)?;
            match op {
                ArithUnaryOp::Plus => Some(v),
                ArithUnaryOp::Neg => {
                    let z = b.const_int(0, span);
                    Some(b.isub(z, v, span))
                }
                ArithUnaryOp::BitNot => {
                    let neg1 = b.const_int(-1, span);
                    Some(b.isub(neg1, v, span))
                }
                ArithUnaryOp::LogNot => {
                    let z = b.const_int(0, span);
                    let cmp = b.icmp(CmpOp::Eq, v, z, span);
                    Some(bool_to_i64(b, cmp, span))
                }
            }
        }
        ArithExpr::Binary { op, lhs, rhs } => {
            let l = lower_arith_val(b, unit, lhs, int_index, cur_ints, span)?;
            let r = lower_arith_val(b, unit, rhs, int_index, cur_ints, span)?;
            match op {
                ArithBinOp::Add => Some(b.iadd(l, r, span)),
                ArithBinOp::Sub => Some(b.isub(l, r, span)),
                ArithBinOp::Mul => Some(b.imul(l, r, span)),
                ArithBinOp::Div => Some(b.idiv(l, r, span)),
                ArithBinOp::Rem => {
                    let q = b.idiv(l, r, span);
                    let prod = b.imul(q, r, span);
                    Some(b.isub(l, prod, span))
                }
                other => {
                    let cmp = binop_to_cmp(other)?;
                    let c = b.icmp(cmp, l, r, span);
                    Some(bool_to_i64(b, c, span))
                }
            }
        }
        ArithExpr::Assign {
            op,
            target,
            index: None,
            value,
        } => {
            let rhs = lower_arith_val(b, unit, value, int_index, cur_ints, span)?;
            let idx = *int_index.get(&target)?;
            let lhs = cur_ints[idx];
            let res = match op {
                ArithAssignOp::Assign => rhs,
                ArithAssignOp::AddAssign => b.iadd(lhs, rhs, span),
                ArithAssignOp::SubAssign => b.isub(lhs, rhs, span),
                ArithAssignOp::MulAssign => b.imul(lhs, rhs, span),
                ArithAssignOp::DivAssign => b.idiv(lhs, rhs, span),
                ArithAssignOp::RemAssign => {
                    let q = b.idiv(lhs, rhs, span);
                    let prod = b.imul(q, rhs, span);
                    b.isub(lhs, prod, span)
                }
                _ => return None,
            };
            cur_ints[idx] = res;
            Some(res)
        }
        ArithExpr::PreInc { var, index: None } => {
            let idx = *int_index.get(&var)?;
            let one = b.const_int(1, span);
            let next = b.iadd(cur_ints[idx], one, span);
            cur_ints[idx] = next;
            Some(next)
        }
        ArithExpr::PreDec { var, index: None } => {
            let idx = *int_index.get(&var)?;
            let one = b.const_int(1, span);
            let next = b.isub(cur_ints[idx], one, span);
            cur_ints[idx] = next;
            Some(next)
        }
        ArithExpr::PostInc { var, index: None } => {
            let idx = *int_index.get(&var)?;
            let old = cur_ints[idx];
            let one = b.const_int(1, span);
            cur_ints[idx] = b.iadd(old, one, span);
            Some(old)
        }
        ArithExpr::PostDec { var, index: None } => {
            let idx = *int_index.get(&var)?;
            let old = cur_ints[idx];
            let one = b.const_int(1, span);
            cur_ints[idx] = b.isub(old, one, span);
            Some(old)
        }
        ArithExpr::Comma { lhs, rhs } => {
            let _ = lower_arith_val(b, unit, lhs, int_index, cur_ints, span)?;
            lower_arith_val(b, unit, rhs, int_index, cur_ints, span)
        }
        _ => None,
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

fn plan_has_fallible_arith(unit: &HirUnit, plan: &OsrLoopPlan) -> bool {
    if arith_has_div(unit, plan.cond_expr) {
        return true;
    }
    if let Some(step) = plan.step_expr
        && arith_has_div(unit, step)
    {
        return true;
    }
    for stmt in &plan.stmts {
        match stmt {
            OsrStmt::Arith(id) | OsrStmt::ArithAssign { expr: id, .. } => {
                if arith_has_div(unit, *id) {
                    return true;
                }
            }
            OsrStmt::TrimAssign { .. } => {}
        }
    }
    false
}

fn arith_has_div(unit: &HirUnit, id: ArithId) -> bool {
    let Some((expr, _)) = unit.arith(id) else {
        return true;
    };
    match expr {
        ArithExpr::Int(_) | ArithExpr::Var(_) => false,
        ArithExpr::Unary { expr, .. } => arith_has_div(unit, *expr),
        ArithExpr::Binary { op, lhs, rhs } => {
            matches!(op, ArithBinOp::Div | ArithBinOp::Rem)
                || arith_has_div(unit, *lhs)
                || arith_has_div(unit, *rhs)
        }
        ArithExpr::Assign { op, value, .. } => {
            matches!(op, ArithAssignOp::DivAssign | ArithAssignOp::RemAssign)
                || arith_has_div(unit, *value)
        }
        ArithExpr::PreInc { .. }
        | ArithExpr::PreDec { .. }
        | ArithExpr::PostInc { .. }
        | ArithExpr::PostDec { .. } => false,
        ArithExpr::Comma { lhs, rhs } => arith_has_div(unit, *lhs) || arith_has_div(unit, *rhs),
        _ => true,
    }
}

fn bool_to_i64(b: &mut MirBuilder, cond: MirVal, span: Span) -> MirVal {
    let t_bb = b.create_block();
    let f_bb = b.create_block();
    let merge_bb = b.create_block();
    let res = b.add_block_param(merge_bb, MirTy::Int64);
    b.branch(cond, t_bb, vec![], f_bb, vec![]);
    b.switch_to_block(t_bb);
    let one = b.const_int(1, span);
    b.jump(merge_bb, vec![one]);
    b.switch_to_block(f_bb);
    let zero = b.const_int(0, span);
    b.jump(merge_bb, vec![zero]);
    b.switch_to_block(merge_bb);
    res
}

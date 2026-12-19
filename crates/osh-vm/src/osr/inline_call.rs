//! Monomorphic shell-function call-site inlining inside Tier-2 Forge OSR loops.

use std::sync::Arc;

use osh_core::Symbol;
use osh_hir::{ArithBinOp, ArithExpr, ArithId, HirUnit};
use rustc_hash::FxHashMap;

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::extract_pure_literal;
use crate::osr::counted::{bytes_expr_writes_sym, int_expr_writes_sym};
use crate::osr::func_analyze::analyze_jit_function;
use crate::osr::func_lower::{FuncLiveState, FuncLowerCtx};
use crate::osr::func_plan::{
    FuncBytesExpr, FuncBytesOrigin, FuncCond, FuncIntExpr, FuncIntOrigin, FuncLoopKind, FuncPlan,
    FuncStmt,
};
use crate::osr::lower_stmt::{LiveState, MirLowerCtx};
use crate::osr::plan::{OsrBytesExpr, OsrInlineArg, OsrInlineCall, OsrIntExpr, OsrStmt};

/// Attempts to analyze a simple command `f arg1 ...` inside an OSR loop body as a monomorphic
/// inlineable shell function call guarded by `(func_sym, entry.id)`.
pub(super) fn try_analyze_inline_call(
    analyzer: &mut Analyzer<'_>,
    cmd: &osh_hir::SimpleCmd,
) -> Option<OsrStmt> {
    if !cmd.assigns.is_empty() || !cmd.redirs.is_empty() || cmd.args.is_empty() {
        return None;
    }
    let first = extract_pure_literal(&analyzer.unit.word(cmd.args[0])?.0.parts)?;
    let func_sym = analyzer.state.interner.lookup(first.as_bytes())?;
    let entry = analyzer.state.functions.get(func_sym)?.clone();

    if entry.traced
        || entry.trace_local
        || entry.sticky_emulation.is_some()
        || entry.warn_nested_var
        || entry.dialect != analyzer.state.policy.dialect
    {
        return None;
    }

    let callee_hir = entry.try_hir().ok()?;
    let mut callee_plan = analyze_jit_function(callee_hir, entry.root, analyzer.state)?;
    // Keep inlined loop callees leaf-like (no nested loops inside an inlined loop call).
    if callee_plan.has_loops {
        return None;
    }

    let call_args = &cmd.args[1..];
    if analyzer.state.policy.nounset && call_args.len() < callee_plan.max_pos_arg {
        return None;
    }

    let needs_pos_int = |pos: u32| {
        callee_plan
            .int_vars
            .iter()
            .any(|v| v.origin == FuncIntOrigin::Positional(pos))
    };
    let needs_pos_bytes = |pos: u32| {
        callee_plan
            .bytes_vars
            .iter()
            .any(|v| v.origin == FuncBytesOrigin::Positional(pos))
    };

    let mut args = Vec::with_capacity(call_args.len());
    for (i, &wid) in call_args.iter().enumerate() {
        let pos = u32::try_from(i + 1).ok()?;
        let want_int = needs_pos_int(pos);
        let want_bytes = needs_pos_bytes(pos);
        let arg = match (want_int, want_bytes) {
            (true, true) => {
                let int_expr = analyzer.analyze_int_word(wid)?;
                let bytes_expr = analyzer.analyze_bytes_word(wid)?;
                if int_expr_may_have_effect(analyzer.unit, &int_expr)
                    || bytes_expr_may_have_effect(analyzer.unit, &bytes_expr)
                {
                    return None;
                }
                OsrInlineArg::Both {
                    bytes: bytes_expr,
                    int: int_expr,
                }
            }
            (true, false) => OsrInlineArg::Int {
                expr: analyzer.analyze_int_word(wid)?,
                bind: true,
            },
            (false, true) => OsrInlineArg::Bytes {
                expr: analyzer.analyze_bytes_word(wid)?,
                bind: true,
            },
            (false, false) => {
                if let Some(bytes_expr) = analyzer.analyze_bytes_word(wid) {
                    if bytes_expr_may_have_effect(analyzer.unit, &bytes_expr) {
                        OsrInlineArg::Bytes {
                            expr: bytes_expr,
                            bind: false,
                        }
                    } else {
                        OsrInlineArg::PureUnused
                    }
                } else {
                    let int_expr = analyzer.analyze_int_word(wid)?;
                    if int_expr_may_have_effect(analyzer.unit, &int_expr) {
                        OsrInlineArg::Int {
                            expr: int_expr,
                            bind: false,
                        }
                    } else {
                        OsrInlineArg::PureUnused
                    }
                }
            }
        };
        args.push(arg);
    }

    let mut global_int_map = Vec::with_capacity(callee_plan.int_vars.len());
    for var in &callee_plan.int_vars {
        match var.origin {
            FuncIntOrigin::Global(sym) => {
                let outer_idx = analyzer.use_int_var(
                    sym,
                    var.read_before_write,
                    var.written_as_arith,
                    var.written_as_scalar,
                )?;
                global_int_map.push(Some(outer_idx));
            }
            FuncIntOrigin::Local(_) | FuncIntOrigin::ArgCount | FuncIntOrigin::Positional(_) => {
                global_int_map.push(None);
            }
        }
    }

    let mut bytes_map = Vec::with_capacity(callee_plan.bytes_vars.len());
    for var in &callee_plan.bytes_vars {
        match var.origin {
            FuncBytesOrigin::Global(sym) => {
                let outer_idx = analyzer.use_bytes_var(sym, var.read_before_write, var.written)?;
                bytes_map.push(Some(outer_idx));
            }
            FuncBytesOrigin::Local(sym) => {
                let priv_idx = analyzer.alloc_private_bytes_slot(sym);
                bytes_map.push(Some(priv_idx));
            }
            FuncBytesOrigin::Positional(_) => bytes_map.push(None),
        }
    }

    let mut array_slot_map = Vec::with_capacity(callee_plan.array_vars.len());
    for arr in &callee_plan.array_vars {
        array_slot_map.push(analyzer.use_array_var(arr.sym)?);
    }

    let mut assoc_slot_map = Vec::with_capacity(callee_plan.assoc_vars.len());
    for assoc in &callee_plan.assoc_vars {
        assoc_slot_map.push(analyzer.use_assoc_var(assoc.sym, assoc.written)?);
    }

    remap_func_plan_slots(&mut callee_plan, &array_slot_map, &assoc_slot_map);

    analyzer.has_bytes_len |= callee_plan.has_bytes_len;
    analyzer.has_array_index_get |= callee_plan.has_array_index_get;
    analyzer.has_assoc_get |= callee_plan.has_assoc_get;
    analyzer.has_assoc_set |= callee_plan.has_assoc_set;
    analyzer.has_fallible_arith |= callee_plan.has_fallible_arith || callee_plan.has_deopt_fallback;
    analyzer.has_local_decl |= callee_plan.has_local_decl;
    for &bname in &callee_plan.checked_builtins {
        if !analyzer.checked_builtins.contains(&bname) {
            analyzer.checked_builtins.push(bname);
        }
    }
    if !analyzer
        .inlined_funcs
        .iter()
        .any(|&(s, id)| s == func_sym && id == entry.id)
    {
        analyzer.inlined_funcs.push((func_sym, entry.id));
    }

    Some(OsrStmt::InlineCall(Box::new(OsrInlineCall {
        callee_unit: Arc::clone(callee_hir),
        callee_plan,
        args,
        global_int_map,
        bytes_map,
    })))
}

/// Lowers an inlined monomorphic shell function call directly into the enclosing OSR loop's MIR.
pub(super) fn lower_inline_call(
    outer: &mut MirLowerCtx<'_>,
    call: &OsrInlineCall,
    mut live: LiveState,
) -> Option<LiveState> {
    let span = outer.span;
    let plan = &call.callee_plan;

    let mut eval_bytes = Vec::with_capacity(call.args.len());
    let mut eval_ints = Vec::with_capacity(call.args.len());
    for arg in &call.args {
        match arg {
            OsrInlineArg::PureUnused => {
                eval_bytes.push(None);
                eval_ints.push(None);
            }
            OsrInlineArg::Bytes { expr, bind } => {
                let (v, next) = outer.lower_bytes_expr(expr, live)?;
                live = next;
                eval_bytes.push(bind.then_some(v));
                eval_ints.push(None);
            }
            OsrInlineArg::Int { expr, bind } => {
                let (v, next) = outer.lower_int_expr(expr, live)?;
                live = next;
                eval_bytes.push(None);
                eval_ints.push(bind.then_some(v));
            }
            OsrInlineArg::Both { bytes, int } => {
                let (bv, next1) = outer.lower_bytes_expr(bytes, live)?;
                let (iv, next2) = outer.lower_int_expr(int, next1)?;
                live = next2;
                eval_bytes.push(Some(bv));
                eval_ints.push(Some(iv));
            }
        }
    }

    let zero = outer.b.const_int(0, span);
    let empty_lit = outer.intern_literal(&osh_core::SmallBytes::empty());
    let empty_bytes = outer.b.const_bytes(empty_lit, span);

    let mut int_index = FxHashMap::default();
    let mut pos_int_index = FxHashMap::default();
    let mut arg_count_idx = None;
    let mut callee_int_dirty_idx = Vec::with_capacity(plan.int_vars.len());
    let mut init_ints = Vec::with_capacity(plan.int_vars.len());
    for (ci, var) in plan.int_vars.iter().enumerate() {
        match var.origin {
            FuncIntOrigin::Global(sym) => {
                int_index.insert(sym, ci);
                let oi = call.global_int_map[ci]?;
                callee_int_dirty_idx.push(outer.int_dirty_idx[oi]);
                init_ints.push(live.ints[oi]);
            }
            FuncIntOrigin::Local(sym) => {
                int_index.insert(sym, ci);
                callee_int_dirty_idx.push(None);
                init_ints.push(zero);
            }
            FuncIntOrigin::ArgCount => {
                arg_count_idx = Some(ci);
                callee_int_dirty_idx.push(None);
                init_ints.push(outer.b.const_int(call.args.len() as i64, span));
            }
            FuncIntOrigin::Positional(pos) => {
                pos_int_index.insert(pos, ci);
                callee_int_dirty_idx.push(None);
                let val = eval_ints
                    .get((pos - 1) as usize)
                    .and_then(|o| *o)
                    .unwrap_or(zero);
                init_ints.push(val);
            }
        }
    }

    let mut callee_bytes_vars = plan.bytes_vars.clone();
    let mut bytes_index = FxHashMap::default();
    let mut pos_bytes_index = FxHashMap::default();
    let mut callee_bytes_dirty_idx = Vec::with_capacity(callee_bytes_vars.len());
    let mut init_bytes = Vec::with_capacity(callee_bytes_vars.len());
    for (ci, var) in callee_bytes_vars.iter_mut().enumerate() {
        match var.origin {
            FuncBytesOrigin::Global(sym) => {
                bytes_index.insert(sym, ci);
                let oi = call.bytes_map[ci]?;
                var.slot = outer.bytes_vars[oi].slot;
                callee_bytes_dirty_idx.push(outer.bytes_dirty_idx[oi]);
                init_bytes.push(live.bytes[oi]);
            }
            FuncBytesOrigin::Local(sym) => {
                bytes_index.insert(sym, ci);
                let oi = call.bytes_map[ci]?;
                var.slot = outer.bytes_vars[oi].slot;
                callee_bytes_dirty_idx.push(None);
                init_bytes.push(empty_bytes);
            }
            FuncBytesOrigin::Positional(pos) => {
                pos_bytes_index.insert(pos, ci);
                callee_bytes_dirty_idx.push(None);
                let val = eval_bytes
                    .get((pos - 1) as usize)
                    .and_then(|o| *o)
                    .unwrap_or(empty_bytes);
                init_bytes.push(val);
            }
        }
    }

    let init_status = if matches!(plan.body, FuncStmt::Empty) {
        zero
    } else {
        live.status
    };

    let after_inline_bb = outer.b.create_block();
    let saved_lit_dedup = std::mem::take(&mut outer.lit_dedup);
    let mut fctx = FuncLowerCtx {
        b: outer.b,
        unit: &call.callee_unit,
        int_vars: &plan.int_vars,
        int_index: &int_index,
        pos_int_index: &pos_int_index,
        arg_count_idx,
        int_dirty_idx: &callee_int_dirty_idx,
        bytes_vars: &callee_bytes_vars,
        bytes_index: &bytes_index,
        pos_bytes_index: &pos_bytes_index,
        bytes_dirty_idx: &callee_bytes_dirty_idx,
        dirty_slots: outer.dirty_slots,
        arith_word_assoc_exists: &plan.arith_word_assoc_exists,
        arith_word_always_one: &plan.arith_word_always_one,
        array_base: outer.array_base,
        has_loops: true,
        has_fallible: outer.has_fallible,
        scratch_unsafe: true,
        return_bb: after_inline_bb,
        expected_epoch: outer.expected_epoch,
        deopt_fallback: outer.deopt_header,
        deopt_loop: outer.deopt_header,
        loop_stack: Vec::new(),
        span,
        lit_dedup: saved_lit_dedup,
        trim_pat_indices: Vec::new(),
        match_pat_raws: Vec::new(),
    };

    let after_state = fctx.add_state_params(after_inline_bb);
    let entry_state = FuncLiveState {
        ints: init_ints,
        bytes: init_bytes,
        dirty: live.dirty.clone(),
        status: init_status,
    };

    if let Some(fallthrough) = fctx.lower_stmt(&plan.body, entry_state) {
        fctx.b.jump(after_inline_bb, fallthrough.to_args());
    }

    let lit_dedup_back = fctx.lit_dedup;
    let trim_pats = fctx.trim_pat_indices;
    let match_pats = fctx.match_pat_raws;
    outer.lit_dedup = lit_dedup_back;
    outer.trim_pat_indices.extend(trim_pats);
    outer.match_pat_raws.extend(match_pats);

    outer.b.switch_to_block(after_inline_bb);
    for (ci, var) in plan.int_vars.iter().enumerate() {
        if let FuncIntOrigin::Global(_) = var.origin
            && var.written
            && let Some(oi) = call.global_int_map[ci]
        {
            live.ints[oi] = after_state.ints[ci];
        }
    }
    for (ci, var) in callee_bytes_vars.iter().enumerate() {
        if let FuncBytesOrigin::Global(_) = var.origin
            && var.written
            && let Some(oi) = call.bytes_map[ci]
        {
            live.bytes[oi] = after_state.bytes[ci];
        }
    }
    live.dirty = after_state.dirty;
    live.status = after_state.status;
    Some(live)
}

pub(super) fn inline_call_writes_sym(unit: &HirUnit, call: &OsrInlineCall, sym: Symbol) -> bool {
    call.callee_plan
        .int_vars
        .iter()
        .any(|v| v.written && v.origin == FuncIntOrigin::Global(sym))
        || call.args.iter().any(|arg| match arg {
            OsrInlineArg::PureUnused => false,
            OsrInlineArg::Bytes { expr, .. } => bytes_expr_writes_sym(unit, expr, sym),
            OsrInlineArg::Int { expr, .. } => int_expr_writes_sym(unit, expr, sym),
            OsrInlineArg::Both { bytes, int } => {
                bytes_expr_writes_sym(unit, bytes, sym) || int_expr_writes_sym(unit, int, sym)
            }
        })
}

fn int_expr_may_have_effect(unit: &HirUnit, expr: &OsrIntExpr) -> bool {
    match expr {
        OsrIntExpr::Const(_) | OsrIntExpr::Var(_) => false,
        OsrIntExpr::Arith(aid) => arith_may_have_effect(unit, *aid),
        OsrIntExpr::BytesLen(b) => bytes_expr_may_have_effect(unit, b),
    }
}

fn bytes_expr_may_have_effect(unit: &HirUnit, expr: &OsrBytesExpr) -> bool {
    match expr {
        OsrBytesExpr::Literal(_) | OsrBytesExpr::Var(_) | OsrBytesExpr::Trim { .. } => false,
        OsrBytesExpr::ArrayGet { index, .. } => int_expr_may_have_effect(unit, index),
        OsrBytesExpr::AssocGet { key, .. } => bytes_expr_may_have_effect(unit, key),
        OsrBytesExpr::IntToStr(e) => int_expr_may_have_effect(unit, e),
        OsrBytesExpr::Concat(parts) => parts.iter().any(|p| bytes_expr_may_have_effect(unit, p)),
    }
}

fn arith_may_have_effect(unit: &HirUnit, id: ArithId) -> bool {
    let Some((expr, _)) = unit.arith(id) else {
        return true;
    };
    match expr {
        ArithExpr::Int(_) | ArithExpr::Var(_) | ArithExpr::Word(_) => false,
        ArithExpr::Unary { expr, .. } => arith_may_have_effect(unit, *expr),
        ArithExpr::Binary { op, lhs, rhs } => {
            matches!(op, ArithBinOp::Div | ArithBinOp::Rem)
                || arith_may_have_effect(unit, *lhs)
                || arith_may_have_effect(unit, *rhs)
        }
        ArithExpr::Comma { lhs, rhs } => {
            arith_may_have_effect(unit, *lhs) || arith_may_have_effect(unit, *rhs)
        }
        ArithExpr::Assign { .. }
        | ArithExpr::PreInc { .. }
        | ArithExpr::PreDec { .. }
        | ArithExpr::PostInc { .. }
        | ArithExpr::PostDec { .. } => true,
        _ => true,
    }
}

fn remap_func_plan_slots(plan: &mut FuncPlan, arr_map: &[u16], assoc_map: &[u16]) {
    remap_stmt(&mut plan.body, arr_map, assoc_map);
    for (slot, _, key) in plan.arith_word_assoc_exists.values_mut() {
        *slot = assoc_map[*slot as usize];
        remap_bytes(key, arr_map, assoc_map);
    }
}

fn remap_stmt(stmt: &mut FuncStmt, arr_map: &[u16], assoc_map: &[u16]) {
    match stmt {
        FuncStmt::Seq(items) => {
            for s in items {
                remap_stmt(s, arr_map, assoc_map);
            }
        }
        FuncStmt::Cond(c) => remap_cond(c, arr_map, assoc_map),
        FuncStmt::IntAssign { expr, .. } => remap_int(expr, arr_map, assoc_map),
        FuncStmt::BytesAssign { expr, .. } => remap_bytes(expr, arr_map, assoc_map),
        FuncStmt::AssocSet {
            assoc_slot,
            key,
            val,
            ..
        } => {
            *assoc_slot = assoc_map[*assoc_slot as usize];
            remap_bytes(key, arr_map, assoc_map);
            remap_bytes(val, arr_map, assoc_map);
        }
        FuncStmt::If {
            branches,
            else_body,
        } => {
            for (c, b) in branches {
                remap_cond(c, arr_map, assoc_map);
                remap_stmt(b, arr_map, assoc_map);
            }
            if let Some(eb) = else_body {
                remap_stmt(eb, arr_map, assoc_map);
            }
        }
        FuncStmt::Case { scrutinee, arms } => {
            remap_bytes(scrutinee, arr_map, assoc_map);
            for arm in arms {
                remap_stmt(&mut arm.body, arr_map, assoc_map);
            }
        }
        FuncStmt::Loop { kind, body } => {
            match kind {
                FuncLoopKind::While(c) | FuncLoopKind::Until(c) => {
                    remap_cond(c, arr_map, assoc_map);
                }
                FuncLoopKind::CFor { .. } => {}
            }
            remap_stmt(body, arr_map, assoc_map);
        }
        FuncStmt::And { first, second } | FuncStmt::Or { first, second } => {
            remap_stmt(first, arr_map, assoc_map);
            remap_stmt(second, arr_map, assoc_map);
        }
        FuncStmt::Not(inner) => remap_stmt(inner, arr_map, assoc_map),
        FuncStmt::Return(Some(expr)) => remap_int(expr, arr_map, assoc_map),
        _ => {}
    }
}

fn remap_cond(cond: &mut FuncCond, arr_map: &[u16], assoc_map: &[u16]) {
    match cond {
        FuncCond::Not(i) => remap_cond(i, arr_map, assoc_map),
        FuncCond::And(a, b) | FuncCond::Or(a, b) => {
            remap_cond(a, arr_map, assoc_map);
            remap_cond(b, arr_map, assoc_map);
        }
        FuncCond::IntCmp { lhs, rhs, .. } => {
            remap_int(lhs, arr_map, assoc_map);
            remap_int(rhs, arr_map, assoc_map);
        }
        FuncCond::BytesNonEmpty(b)
        | FuncCond::BytesEmpty(b)
        | FuncCond::PatternMatch { src: b, .. } => remap_bytes(b, arr_map, assoc_map),
        FuncCond::BytesEq { lhs, rhs, .. } => {
            remap_bytes(lhs, arr_map, assoc_map);
            remap_bytes(rhs, arr_map, assoc_map);
        }
        FuncCond::Const(_) | FuncCond::Arith(_) => {}
    }
}

fn remap_int(expr: &mut FuncIntExpr, arr_map: &[u16], assoc_map: &[u16]) {
    match expr {
        FuncIntExpr::BytesLen(b) => remap_bytes(b, arr_map, assoc_map),
        FuncIntExpr::AssocExists {
            assoc_slot, key, ..
        } => {
            *assoc_slot = assoc_map[*assoc_slot as usize];
            remap_bytes(key, arr_map, assoc_map);
        }
        _ => {}
    }
}

fn remap_bytes(expr: &mut FuncBytesExpr, arr_map: &[u16], assoc_map: &[u16]) {
    match expr {
        FuncBytesExpr::ArrayGet { arr_slot, index } => {
            *arr_slot = arr_map[*arr_slot as usize];
            remap_int(index, arr_map, assoc_map);
        }
        FuncBytesExpr::AssocGet {
            assoc_slot, key, ..
        } => {
            *assoc_slot = assoc_map[*assoc_slot as usize];
            remap_bytes(key, arr_map, assoc_map);
        }
        FuncBytesExpr::Literal(_) | FuncBytesExpr::Var(_) | FuncBytesExpr::Trim { .. } => {}
    }
}

/// Checks whether all monomorphically inlined shell functions still point to the exact `entry.id`
/// captured when the OSR loop was compiled (triggers recompilation on redefinition or removal).
pub(super) fn inlined_funcs_ids_match(
    inlined: &[(Symbol, u64)],
    state: &osh_state::ShellState,
) -> bool {
    inlined
        .iter()
        .all(|&(sym, id)| state.functions.get(sym).is_some_and(|e| e.id == id))
}

/// Checks on every OSR entry that all inlined callees still satisfy all mutable eligibility flags
/// (`id`, `!traced`, `!trace_local`, `!warn_nested_var`, `sticky_emulation.is_none()`, dialect).
pub(super) fn inlined_funcs_allow_osr(
    inlined: &[(Symbol, u64)],
    state: &osh_state::ShellState,
) -> bool {
    inlined.iter().all(|&(sym, id)| {
        state.functions.get(sym).is_some_and(|e| {
            e.id == id
                && !e.traced
                && !e.trace_local
                && !e.warn_nested_var
                && e.sticky_emulation.is_none()
                && e.dialect == state.policy.dialect
        })
    })
}

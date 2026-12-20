//! Compiles shell function calls inside a native loop into the loop itself.

use std::sync::Arc;

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArithBinOp, ArithExpr, ArithId, HirUnit, WordId};

use rustc_hash::FxHashSet;

use crate::osr::analyze::{Analyzer, analyze_function_with_int_hints};
use crate::osr::inline_args::{analyze_call_args, lower_arg_guard};
use crate::osr::layout::{VarIndex, VarTable};
use crate::osr::lower_ctx::{LiveState, LowerCtx};
use crate::osr::plan::{
    BytesExpr, BytesOrigin, InlineArg, InlineCall, IntExpr, IntOrigin, MAX_INLINE_DEPTH,
    MAX_SCRATCH, NativeStmt,
};

/// Maximum statement count allowed in a single inlined callee body.
const MAX_INLINE_STMTS: usize = 48;

/// Maximum cumulative statement count allowed across all inlined calls in one caller.
const MAX_TOTAL_INLINE_STMTS: usize = 192;

/// Attempts to analyze a simple command `f arg1 ...` inside an OSR loop or shell function as a
/// monomorphic inlineable shell function call guarded by `(func_sym, entry.id)`.
pub(super) fn try_analyze_inline_call(
    analyzer: &mut Analyzer<'_>,
    name: &[u8],
    call_args: &[WordId],
) -> Option<NativeStmt> {
    if analyzer.feedback.no_inlining || analyzer.inline_depth >= MAX_INLINE_DEPTH {
        return None;
    }
    let func_sym = analyzer.state.interner.lookup(name)?;
    let entry = analyzer.state.functions.get(func_sym)?.clone();

    if entry.traced
        || entry.trace_local
        || entry.sticky_emulation.is_some()
        || entry.warn_nested_var
        || entry.dialect != analyzer.state.policy.dialect
        || analyzer.active_callees.contains(&entry.id)
    {
        return None;
    }

    let callee_hir = entry.try_hir().ok()?;
    let outer_ints: FxHashSet<Symbol> = analyzer
        .hints
        .ints
        .iter()
        .copied()
        .chain(analyzer.int_index.keys().copied())
        .filter(|sym| !analyzer.local_syms.contains(sym))
        .collect();
    let mut next_active = analyzer.active_callees.clone();
    next_active.push(entry.id);
    let callee_plan = analyze_function_with_int_hints(
        callee_hir,
        entry.root,
        analyzer.state,
        analyzer.feedback,
        &outer_ints,
        analyzer.inline_depth + 1,
        &next_active,
    )?;
    // Keep inlined callees free of loops.
    if callee_plan.has_loops {
        return None;
    }
    let callee_stmts = callee_plan.body.stmt_count();
    if callee_stmts > MAX_INLINE_STMTS
        || analyzer.inlined_stmts.saturating_add(callee_stmts) > MAX_TOTAL_INLINE_STMTS
    {
        return None;
    }

    let callee = &callee_plan.footprint;
    if analyzer.state.policy.nounset && call_args.len() < callee.max_pos_arg {
        return None;
    }

    let args = analyze_call_args(analyzer, &callee_plan.footprint, call_args)?;
    let arg_scratch = args.iter().map(InlineArg::scratch_uses).sum::<usize>();
    if arg_scratch + callee_plan.body.scratch_uses() > MAX_SCRATCH {
        return None;
    }

    let mut global_int_map = Vec::with_capacity(callee.int_vars.len());
    let mut assigned = Vec::new();
    for var in &callee.int_vars {
        match var.origin {
            IntOrigin::Global(sym) => {
                let outer_idx = analyzer.use_int_var(
                    sym,
                    var.uses.read_before_write,
                    var.uses.written_as_arith,
                    var.uses.written_as_scalar,
                )?;
                analyzer.footprint.int_vars[outer_idx].uses.literal_base |= var.uses.literal_base;
                if var.uses.str_read {
                    let at_entry =
                        var.uses.str_entry && !analyzer.int_assigned.contains(&outer_idx);
                    analyzer.require_int_text(outer_idx, at_entry)?;
                }
                if var.uses.written && !var.conditionally_written {
                    assigned.push(outer_idx);
                }
                global_int_map.push(Some(outer_idx));
            }
            IntOrigin::Local(_) | IntOrigin::ArgCount | IntOrigin::Positional(_) => {
                global_int_map.push(None);
            }
        }
    }

    analyzer.int_assigned.extend(assigned);

    let mut bytes_map = Vec::with_capacity(callee.bytes_vars.len());
    for var in &callee.bytes_vars {
        match var.origin {
            BytesOrigin::Global(sym) => {
                let outer_idx = analyzer.use_bytes_var(sym, var.read_before_write, var.written)?;
                bytes_map.push(Some(outer_idx));
            }
            BytesOrigin::Local(sym) | BytesOrigin::Lent(sym) => {
                let outer_idx = analyzer.lend_bytes_slot(sym);
                bytes_map.push(Some(outer_idx));
            }
            BytesOrigin::Positional(_) => bytes_map.push(None),
        }
    }

    let mut array_slots = Vec::with_capacity(callee.array_vars.len());
    for arr in &callee.array_vars {
        array_slots.push(analyzer.use_array_var(arr.sym, false)?);
    }

    let mut assoc_slots = Vec::with_capacity(callee.assoc_vars.len());
    for assoc in &callee.assoc_vars {
        assoc_slots.push(analyzer.use_assoc_var(assoc.sym, assoc.written)?);
    }

    let outer = &mut analyzer.footprint;
    outer.has_bytes_len |= callee.has_bytes_len;
    outer.has_array_index_get |= callee.has_array_index_get;
    outer.has_assoc_get |= callee.has_assoc_get;
    outer.has_assoc_set |= callee.has_assoc_set;
    outer.has_fallible_arith |= callee.has_fallible_arith || callee_plan.has_deopt_fallback;
    outer.has_local_decl |= callee.has_local_decl;
    outer.unquoted_args = outer.unquoted_args.or(callee.unquoted_args);
    for &name in &callee.checked_builtins {
        analyzer.mark_builtin_checked(name);
    }
    analyzer.has_deopt_fallback |= callee_plan.has_deopt_fallback;
    analyzer.inlined_stmts = analyzer.inlined_stmts.saturating_add(callee_stmts);
    let call_depth = callee_plan.max_inline_depth.saturating_add(1);
    analyzer.max_inline_depth = analyzer.max_inline_depth.max(call_depth);
    for &(sym, id) in callee_plan
        .inlined_funcs
        .iter()
        .chain(std::iter::once(&(func_sym, entry.id)))
    {
        if !analyzer.inlined_funcs.contains(&(sym, id)) {
            analyzer.inlined_funcs.push((sym, id));
        }
    }

    Some(NativeStmt::InlineCall(Box::new(InlineCall {
        callee_unit: Arc::clone(callee_hir),
        callee_plan,
        args,
        global_int_map,
        bytes_map,
        array_slots,
        assoc_slots,
    })))
}

/// Lowers an inlined call into the MIR of the enclosing loop.
pub(super) fn lower_inline_call(
    outer: &mut LowerCtx<'_>,
    call: &InlineCall,
    mut live: LiveState,
) -> Option<LiveState> {
    let span = outer.span;
    let plan = &call.callee_plan;

    let mut args = Vec::with_capacity(call.args.len());
    for arg in &call.args {
        args.push(match arg {
            InlineArg::PureUnused => (None, None),
            InlineArg::Bytes { expr, bind, guard } => {
                let (v, next) = outer.lower_bytes_expr(expr, live)?;
                live = next;
                if *guard {
                    lower_arg_guard(outer, v);
                }
                (bind.then_some(v), None)
            }
            InlineArg::Int { expr, bind } => {
                let (v, next) = outer.lower_int_expr(expr, live)?;
                live = next;
                (None, bind.then_some(v))
            }
            InlineArg::Both { bytes, int } => {
                let (bv, next) = outer.lower_bytes_expr(bytes, live)?;
                let (iv, next) = outer.lower_int_expr(int, next)?;
                live = next;
                (Some(bv), Some(iv))
            }
            InlineArg::IntBoth { expr } => {
                let (iv, next) = outer.lower_int_expr(expr, live)?;
                let bv = outer.b.int_to_bytes(iv, span);
                live = next;
                (Some(bv), Some(iv))
            }
        });
    }
    let arg_at = |pos: u32| args.get(pos as usize - 1).copied().unwrap_or((None, None));

    let zero = outer.b.const_int(0, span);
    let empty = outer.literal(&SmallBytes::empty());

    let ints = plan.footprint.int_vars.clone();
    let mut int_dirty = Vec::with_capacity(ints.len());
    let mut init_ints = Vec::with_capacity(ints.len());
    for (var, outer_idx) in ints.iter().zip(&call.global_int_map) {
        int_dirty.push(outer_idx.and_then(|idx| outer.vars.int_dirty[idx]));
        init_ints.push(match var.origin {
            IntOrigin::Global(_) => live.ints[(*outer_idx)?],
            IntOrigin::Local(_) => zero,
            IntOrigin::ArgCount => outer.b.const_int(call.args.len() as i64, span),
            IntOrigin::Positional(pos) => arg_at(pos).1.unwrap_or(zero),
        });
    }

    let mut bytes = plan.footprint.bytes_vars.clone();
    let mut bytes_dirty = Vec::with_capacity(bytes.len());
    let mut init_bytes = Vec::with_capacity(bytes.len());
    for (var, outer_idx) in bytes.iter_mut().zip(&call.bytes_map) {
        bytes_dirty.push(outer_idx.and_then(|idx| outer.vars.bytes_dirty[idx]));
        if let Some(idx) = *outer_idx {
            var.slot = outer.vars.bytes[idx].slot;
        }
        init_bytes.push(match var.origin {
            BytesOrigin::Global(_) => live.bytes[(*outer_idx)?],
            BytesOrigin::Local(_) | BytesOrigin::Lent(_) => empty,
            BytesOrigin::Positional(pos) => {
                // Marks the slot unstable so `r=$1` copies bytes a later iteration recycles.
                var.written = match call.args.get(pos as usize - 1) {
                    Some(InlineArg::Bytes {
                        expr: BytesExpr::Var(idx),
                        ..
                    }) => outer.vars.bytes[*idx].written,
                    Some(arg) => !arg_is_stable(arg),
                    None => false,
                };
                arg_at(pos).0.unwrap_or(empty)
            }
        });
    }

    let init_status = if matches!(plan.body, NativeStmt::Empty) {
        zero
    } else {
        live.status
    };
    let vars = VarTable {
        index: VarIndex::new(&ints, &bytes),
        ints,
        bytes,
        int_dirty,
        bytes_dirty,
        dirty_slots: outer.vars.dirty_slots.clone(),
    };

    let after_bb = outer.b.create_block();
    let mut inner = LowerCtx {
        b: outer.b,
        unit: &call.callee_unit,
        vars: &vars,
        exists: &plan.exists,
        array_vars: &plan.footprint.array_vars,
        array_slots: Some(&call.array_slots),
        assoc_slots: Some(&call.assoc_slots),
        array_base: outer.array_base,
        has_fallible: outer.has_fallible,
        copies_scratch: true,
        args_split: outer.args_split,
        has_iter: false,
        has_rem: false,
        end_bb: after_bb,
        loop_stack: Vec::new(),
        expected_epoch: outer.expected_epoch,
        deopt_fallback: outer.deopt_fallback,
        deopt_loop: outer.deopt_loop,
        span,
        patterns: std::mem::take(&mut outer.patterns),
    };
    let after = inner.add_state_params(after_bb, false);
    let entry_state = LiveState {
        ints: init_ints,
        bytes: init_bytes,
        dirty: live.dirty,
        status: init_status,
        iter: None,
        rem: None,
    };
    if let Some(end) = inner.lower_stmt(&plan.body, entry_state) {
        inner.b.jump(after_bb, end.to_args(false));
    }
    outer.patterns = inner.patterns;

    outer.b.switch_to_block(after_bb);
    for ((var, outer_idx), val) in vars.ints.iter().zip(&call.global_int_map).zip(after.ints) {
        if let Some(idx) = *outer_idx
            && var.uses.written
        {
            live.ints[idx] = val;
        }
    }
    for ((var, outer_idx), val) in vars.bytes.iter().zip(&call.bytes_map).zip(after.bytes) {
        if let Some(idx) = *outer_idx
            && var.written
            && var.global().is_some()
        {
            live.bytes[idx] = val;
        }
    }
    live.dirty = after.dirty;
    live.status = after.status;
    Some(live)
}

/// Returns `true` when evaluating `expr` can change state or deoptimize.
pub(super) fn int_expr_may_have_effect(unit: &HirUnit, expr: &IntExpr) -> bool {
    matches!(expr, IntExpr::Element { .. })
        || expr.any_arith(unit, &mut |id| arith_may_have_effect(unit, id))
}

/// Returns `true` when evaluating `expr` can change state or deoptimize.
pub(super) fn bytes_expr_may_have_effect(unit: &HirUnit, expr: &BytesExpr) -> bool {
    matches!(expr, BytesExpr::OneField(_))
        || expr.any_arith(unit, &mut |id| arith_may_have_effect(unit, id))
}

fn arg_is_stable(arg: &InlineArg) -> bool {
    match arg {
        InlineArg::PureUnused | InlineArg::Int { .. } => true,
        InlineArg::IntBoth { .. } => false,
        InlineArg::Bytes { expr, .. } | InlineArg::Both { bytes: expr, .. } => {
            matches!(expr, BytesExpr::Literal(_) | BytesExpr::Var(_))
        }
    }
}

fn arith_may_have_effect(unit: &HirUnit, id: ArithId) -> bool {
    let Some((expr, _)) = unit.native_arith(id) else {
        return true;
    };
    match expr {
        ArithExpr::Int(_) | ArithExpr::Var(_) => false,
        // `${a[i]}` deoptimizes when the element is not an integer; nested `$((...))` recurses.
        ArithExpr::Word(wid) => {
            if let Some(inner) = crate::osr::analyze_helpers::unwrap_arith_word(unit, *wid) {
                arith_may_have_effect(unit, inner)
            } else {
                unit.word(*wid).is_none_or(|(word, _)| {
                    matches!(
                        crate::osr::analyze_helpers::unwrap_single_part(&word.parts),
                        Some(osh_hir::WordPart::Param(p)) if p.subscript.is_some()
                    )
                })
            }
        }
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

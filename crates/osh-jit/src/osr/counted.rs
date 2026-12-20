//! Single-counter strip-mining detection for unit-stepped OSR counted loops.

use crate::mir::CmpOp;
use osh_core::Symbol;
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, HirUnit};
use rustc_hash::FxHashMap;

use crate::osr::plan::{Cond, IntExpr, LoopKind, LoopPlan, NativeStmt};

#[derive(Copy, Clone)]
pub(super) enum CountedBound {
    Const(i64),
    Var(usize),
}

#[derive(Copy, Clone)]
pub(super) struct CountedLoop {
    pub(super) iv: usize,
    pub(super) bound: CountedBound,
}

pub(super) fn detect_counted_loop(
    unit: &HirUnit,
    plan: &LoopPlan,
    int_index: &FxHashMap<Symbol, usize>,
) -> Option<CountedLoop> {
    match &plan.kind {
        LoopKind::While(Cond::Arith(cond_id)) => {
            let (iv, iv_sym, bound) = match_arith_upper_bound(unit, *cond_id, plan, int_index)?;
            if plan.body.has_continue() || !body_has_sole_unit_inc(unit, &plan.body, iv, iv_sym) {
                return None;
            }
            Some(CountedLoop { iv, bound })
        }
        LoopKind::While(Cond::IntCmp {
            op: op @ (CmpOp::Lt | CmpOp::Le),
            lhs: IntExpr::Var(iv),
            rhs,
        }) => {
            let iv_sym = plan.footprint.int_vars[*iv].global()?;
            let bound = match rhs {
                IntExpr::Const(b) => CountedBound::Const(if *op == CmpOp::Le {
                    b.checked_add(1)?
                } else {
                    *b
                }),
                IntExpr::Var(b_idx)
                    if *op == CmpOp::Lt
                        && *b_idx != *iv
                        && !plan.footprint.int_vars[*b_idx].uses.written =>
                {
                    CountedBound::Var(*b_idx)
                }
                _ => return None,
            };
            if plan.body.has_continue() || !body_has_sole_unit_inc(unit, &plan.body, *iv, iv_sym) {
                return None;
            }
            Some(CountedLoop { iv: *iv, bound })
        }
        LoopKind::CFor {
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
    plan: &LoopPlan,
    int_index: &FxHashMap<Symbol, usize>,
) -> Option<(usize, Symbol, CountedBound)> {
    let ArithExpr::Binary { op, lhs, rhs } = unit.native_arith(cond_id)?.0 else {
        return None;
    };
    if !matches!(op, ArithBinOp::Lt | ArithBinOp::Le) {
        return None;
    }
    let ArithExpr::Var(iv_sym) = unit.native_arith(lhs)?.0 else {
        return None;
    };
    let iv = *int_index.get(&iv_sym)?;
    let bound = match unit.native_arith(rhs)?.0 {
        ArithExpr::Int(b) => CountedBound::Const(if op == ArithBinOp::Le {
            b.checked_add(1)?
        } else {
            b
        }),
        ArithExpr::Var(b_sym) if op == ArithBinOp::Lt => {
            let b_idx = *int_index.get(&b_sym)?;
            if b_idx == iv || plan.footprint.int_vars[b_idx].uses.written {
                return None;
            }
            CountedBound::Var(b_idx)
        }
        _ => return None,
    };
    Some((iv, iv_sym, bound))
}

fn is_unit_inc_of(unit: &HirUnit, id: ArithId, sym: Symbol) -> bool {
    let is_sym = |a: ArithId| matches!(unit.native_arith(a).map(|(e, _)| e), Some(ArithExpr::Var(v)) if *v == sym);
    let is_one = |a: ArithId| {
        matches!(
            unit.native_arith(a).map(|(e, _)| e),
            Some(ArithExpr::Int(1))
        )
    };
    match unit.native_arith(id).map(|(e, _)| e) {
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
            unit.native_arith(*value).map(|(e, _)| e),
            Some(ArithExpr::Binary { op: ArithBinOp::Add, lhs, rhs })
                if (is_sym(*lhs) && is_one(*rhs)) || (is_sym(*rhs) && is_one(*lhs))
        ),
        _ => false,
    }
}

fn body_has_sole_unit_inc(unit: &HirUnit, body: &NativeStmt, iv: usize, iv_sym: Symbol) -> bool {
    let items: &[NativeStmt] = match body {
        NativeStmt::Seq(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    let mut found_inc = false;
    for stmt in items {
        match stmt {
            NativeStmt::Arith(aid) if is_unit_inc_of(unit, *aid, iv_sym) => {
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

fn stmt_writes_int_var(unit: &HirUnit, stmt: &NativeStmt, iv: usize, iv_sym: Symbol) -> bool {
    stmt.assigns_int(iv) || stmt.any_arith(unit, &mut |id| arith_writes_sym(unit, id, iv_sym))
}

fn arith_writes_sym(unit: &HirUnit, id: ArithId, sym: Symbol) -> bool {
    match unit.native_arith(id).map(|(e, _)| e) {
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
        Some(ArithExpr::Subscript { index, .. }) => arith_writes_sym(unit, *index, sym),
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
        Some(ArithExpr::Word(wid)) => crate::osr::analyze_helpers::unwrap_arith_word(unit, *wid)
            .is_some_and(|inner| arith_writes_sym(unit, inner, sym)),
        _ => false,
    }
}

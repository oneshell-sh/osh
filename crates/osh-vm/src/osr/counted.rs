//! Single-counter strip-mining detection for unit-stepped OSR counted loops.

use osh_core::Symbol;
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, HirUnit};
use osh_mir::CmpOp;
use rustc_hash::FxHashMap;

use crate::osr::expanded_text::word_element_index;
use crate::osr::plan::{OsrBytesExpr, OsrCond, OsrIntExpr, OsrLoopKind, OsrLoopPlan, OsrStmt};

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
                    if *op == CmpOp::Lt && *b_idx != *iv && !plan.int_vars[*b_idx].uses.written =>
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
            if b_idx == iv || plan.int_vars[b_idx].uses.written {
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
        OsrStmt::ArraySet { index, val, .. } => {
            int_expr_writes_sym(unit, index, iv_sym) || bytes_expr_writes_sym(unit, val, iv_sym)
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
        OsrStmt::InlineCall(call) => {
            crate::osr::inline_call::inline_call_writes_sym(unit, call, iv_sym)
        }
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

pub(super) fn int_expr_writes_sym(unit: &HirUnit, expr: &OsrIntExpr, sym: Symbol) -> bool {
    match expr {
        OsrIntExpr::Const(_) | OsrIntExpr::Var(_) => false,
        OsrIntExpr::Arith(aid) => arith_writes_sym(unit, *aid, sym),
        OsrIntExpr::BytesLen(b) => bytes_expr_writes_sym(unit, b, sym),
        OsrIntExpr::Element { word, .. } => {
            word_element_index(unit, *word).is_none_or(|index| arith_writes_sym(unit, index, sym))
        }
    }
}

pub(super) fn bytes_expr_writes_sym(unit: &HirUnit, expr: &OsrBytesExpr, sym: Symbol) -> bool {
    match expr {
        OsrBytesExpr::Literal(_) | OsrBytesExpr::Var(_) | OsrBytesExpr::Trim { .. } => false,
        OsrBytesExpr::ArrayGet { index, .. } => int_expr_writes_sym(unit, index, sym),
        OsrBytesExpr::AssocGet { key, .. } | OsrBytesExpr::OneField(key) => {
            bytes_expr_writes_sym(unit, key, sym)
        }
        OsrBytesExpr::IntToStr(e) => int_expr_writes_sym(unit, e, sym),
        OsrBytesExpr::Concat(parts) => parts.iter().any(|p| bytes_expr_writes_sym(unit, p, sym)),
    }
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
        _ => false,
    }
}

//! Finds the arithmetic that native expressions and statements evaluate.

use osh_hir::{ArithId, HirUnit};

use crate::osr::expanded_text::word_element_index;
use crate::osr::plan::{BytesExpr, Cond, InlineArg, InnerLoopKind, IntExpr, NativeStmt};

type Test<'a> = &'a mut dyn FnMut(ArithId) -> bool;

impl IntExpr {
    /// Returns `true` when `test` holds for an arithmetic expression evaluated here.
    pub(super) fn any_arith(&self, unit: &HirUnit, test: Test<'_>) -> bool {
        match self {
            Self::Const(_) | Self::Var(_) | Self::Status => false,
            Self::Arith(id) => test(*id),
            Self::BytesLen(inner) | Self::AssocExists { key: inner, .. } => {
                inner.any_arith(unit, test)
            }
            Self::Element { word, .. } => word_element_index(unit, *word).is_none_or(test),
        }
    }
}

impl BytesExpr {
    /// Returns `true` when `test` holds for an arithmetic expression evaluated here.
    pub(super) fn any_arith(&self, unit: &HirUnit, test: Test<'_>) -> bool {
        match self {
            Self::Literal(_) | Self::Var(_) | Self::Trim { .. } => false,
            Self::ArrayGet { index, .. } => index.any_arith(unit, test),
            Self::AssocGet { key, .. } | Self::OneField(key) => key.any_arith(unit, test),
            Self::IntToStr(inner) => inner.any_arith(unit, test),
            Self::Concat(parts) => parts.iter().any(|part| part.any_arith(unit, test)),
        }
    }
}

impl Cond {
    fn any_arith(&self, unit: &HirUnit, test: Test<'_>) -> bool {
        match self {
            Self::Const(_) => false,
            Self::Arith(id) => test(*id),
            Self::Not(inner) => inner.any_arith(unit, test),
            Self::And(a, b) | Self::Or(a, b) => a.any_arith(unit, test) || b.any_arith(unit, test),
            Self::IntCmp { lhs, rhs, .. } => lhs.any_arith(unit, test) || rhs.any_arith(unit, test),
            Self::BytesNonEmpty(expr)
            | Self::BytesEmpty(expr)
            | Self::PatternMatch { src: expr, .. } => expr.any_arith(unit, test),
            Self::BytesEq { lhs, rhs, .. } => {
                lhs.any_arith(unit, test) || rhs.any_arith(unit, test)
            }
        }
    }
}

impl NativeStmt {
    /// Returns `true` when `test` holds for an arithmetic expression that this statement or one
    /// inside it evaluates. Bodies of inlined functions belong to another unit and do not count.
    pub(super) fn any_arith(&self, unit: &HirUnit, test: Test<'_>) -> bool {
        let own = match self {
            Self::Arith(id) => test(*id),
            Self::Cond(cond) => cond.any_arith(unit, test),
            Self::IntAssign { expr, .. } | Self::Return(Some(expr)) => expr.any_arith(unit, test),
            Self::BytesAssign { expr, .. } => expr.any_arith(unit, test),
            Self::AssocSet { key, val, .. } => {
                key.any_arith(unit, test) || val.any_arith(unit, test)
            }
            Self::ArraySet { index, val, .. } => {
                index.any_arith(unit, test) || val.any_arith(unit, test)
            }
            Self::If { branches, .. } => branches.iter().any(|(c, _)| c.any_arith(unit, test)),
            Self::Case { scrutinee, .. } => scrutinee.any_arith(unit, test),
            Self::Loop { kind, .. } => match kind {
                InnerLoopKind::While(cond) | InnerLoopKind::Until(cond) => {
                    cond.any_arith(unit, test)
                }
                InnerLoopKind::CFor { init, cond, step } => {
                    [init, cond, step].into_iter().flatten().any(|id| test(*id))
                }
            },
            Self::InlineCall(call) => call.args.iter().any(|arg| match arg {
                InlineArg::PureUnused => false,
                InlineArg::Bytes { expr, .. } => expr.any_arith(unit, test),
                InlineArg::Int { expr, .. } => expr.any_arith(unit, test),
                InlineArg::Both { bytes, int } => {
                    bytes.any_arith(unit, test) || int.any_arith(unit, test)
                }
                InlineArg::IntBoth { expr } => expr.any_arith(unit, test),
            }),
            Self::Empty
            | Self::Seq(_)
            | Self::And { .. }
            | Self::Or { .. }
            | Self::Not(_)
            | Self::SetStatus(_)
            | Self::Return(None)
            | Self::Break
            | Self::Continue
            | Self::DeoptFallback => false,
        };
        own || self.any_child(&mut |child| child.any_arith(unit, test))
    }

    /// Returns `true` when the statement assigns the integer slot `idx` outside arithmetic.
    pub(super) fn assigns_int(&self, idx: usize) -> bool {
        let own = match self {
            Self::IntAssign { dst, .. } => *dst == idx,
            Self::InlineCall(call) => {
                let vars = &call.callee_plan.footprint.int_vars;
                vars.iter()
                    .zip(&call.global_int_map)
                    .any(|(var, outer)| var.uses.written && *outer == Some(idx))
            }
            _ => false,
        };
        own || self.any_child(&mut |child| child.assigns_int(idx))
    }
}

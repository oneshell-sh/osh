//! Finds which variables loops and functions use as integers and which as text.

use osh_core::Symbol;
use osh_hir::{
    ArithExpr, ArithId, AssignRhs, AssignTarget, CondExpr, CondId, HirUnit, LoopStmt, ParamOp,
    ParamTarget, SimpleForm, Stmt, StmtId, Subscript, WordId, WordPart, literal_text,
};
use osh_state::ShellState;
use rustc_hash::FxHashSet;

use crate::osr::analyze_helpers::unwrap_single_part;
use crate::osr::expanded_text::element_index;
use crate::osr::feedback::BailoutFeedback;
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::simple_cmd::prescan_test;

/// Variables whose representation some use decides.
#[derive(Default)]
pub(super) struct VarHints {
    /// Read or written by arithmetic.
    pub(super) ints: FxHashSet<Symbol>,
    /// Read as text, or assigned text that may not be a number.
    pub(super) bytes: FxHashSet<Symbol>,
    /// Assigned a number as text (`x=$((e))`, `x=${#y}`), which suits both representations.
    computed: FxHashSet<Symbol>,
    /// Declared with `local`/`typeset`/`declare` inside this unit, so outer global hints do not apply.
    pub(super) locals: FxHashSet<Symbol>,
}

impl VarHints {
    /// Collects the hints of `stmt_id`, so `a=$b` and `a=123` resolve the same way wherever they
    /// stand.
    pub(super) fn of(
        unit: &HirUnit,
        state: &ShellState,
        stmt_id: StmtId,
        feedback: &BailoutFeedback,
    ) -> Self {
        let mut hints = Self::default();
        prescan_stmt(unit, state, stmt_id, &mut hints);
        let computed = std::mem::take(&mut hints.computed);
        hints
            .ints
            .extend(computed.into_iter().filter(|s| !hints.bytes.contains(s)));
        for &sym in &feedback.avoid_int_syms {
            hints.ints.remove(&sym);
            hints.bytes.insert(sym);
        }
        hints
    }
}

fn prescan_stmt(unit: &HirUnit, state: &ShellState, stmt_id: StmtId, hints: &mut VarHints) {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return;
    };
    match stmt {
        Stmt::Loop(lp) => match lp {
            LoopStmt::While { cond, body, .. } | LoopStmt::Until { cond, body, .. } => {
                prescan_stmt(unit, state, *cond, hints);
                prescan_stmt(unit, state, *body, hints);
            }
            LoopStmt::CFor {
                cond, step, body, ..
            } => {
                if let Some(c) = cond {
                    prescan_arith(unit, *c, hints);
                }
                if let Some(s) = step {
                    prescan_arith(unit, *s, hints);
                }
                prescan_stmt(unit, state, *body, hints);
            }
            LoopStmt::Repeat { body, .. } => {
                prescan_stmt(unit, state, *body, hints);
            }
            LoopStmt::ForIn { var, body, .. } => {
                hints.bytes.insert(*var);
                prescan_stmt(unit, state, *body, hints);
            }
            LoopStmt::Select { .. } => {}
        },
        Stmt::List { first, second, .. } => {
            prescan_stmt(unit, state, *first, hints);
            prescan_stmt(unit, state, *second, hints);
        }
        Stmt::Block { body, .. } => prescan_stmt(unit, state, *body, hints),
        Stmt::Pipeline { stages, .. } => {
            for &s in stages {
                prescan_stmt(unit, state, s, hints);
            }
        }
        Stmt::If {
            branches,
            else_body,
            ..
        } => {
            for &(c, b) in branches {
                prescan_stmt(unit, state, c, hints);
                prescan_stmt(unit, state, b, hints);
            }
            if let Some(eb) = else_body {
                prescan_stmt(unit, state, *eb, hints);
            }
        }
        Stmt::Case {
            scrutinee, arms, ..
        } => {
            prescan_word_as_bytes(unit, *scrutinee, hints);
            for arm in arms {
                prescan_stmt(unit, state, arm.body, hints);
            }
        }
        Stmt::ArithCmd { expr, .. } => prescan_arith(unit, *expr, hints),
        Stmt::CondCmd { expr, .. } => prescan_cond(unit, *expr, hints),
        Stmt::Simple(cmd) => {
            for assign in &cmd.assigns {
                if let AssignRhs::Scalar(rhs) = assign.rhs {
                    let target = match assign.target {
                        AssignTarget::Var(sym) => Some(sym),
                        AssignTarget::Subscript { .. } => None,
                    };
                    prescan_assign(unit, target, rhs, hints);
                }
            }
            match cmd.form(unit) {
                SimpleForm::Test { expr, .. } => prescan_test(unit, &expr, hints),
                SimpleForm::Declare {
                    integer, operands, ..
                } => {
                    for &word in operands {
                        if let Some(sym) = declared_name(unit, state, word) {
                            hints.locals.insert(sym);
                            if integer {
                                hints.ints.insert(sym);
                            }
                        }
                    }
                }
                _ => {}
            }
            for &wid in &cmd.args {
                let Some((word, _)) = unit.word(wid) else {
                    continue;
                };
                // `local b=$((a + 1))` is one double-quoted part that reads `a` as an integer.
                let parts = match word.parts.as_slice() {
                    [WordPart::DoubleQuoted(inner)] => inner,
                    parts => parts,
                };
                for part in parts {
                    if let WordPart::Arith(aid) = part {
                        prescan_arith(unit, *aid, hints);
                    }
                }
            }
        }
        _ => {}
    }
}

fn prescan_assign(unit: &HirUnit, target: Option<Symbol>, rhs: WordId, hints: &mut VarHints) {
    let Some((word, _)) = unit.word(rhs) else {
        return;
    };
    let is_text = match unwrap_single_part(&word.parts) {
        Some(WordPart::Literal { bytes, .. }) => {
            parse_canonical_decimal(bytes.as_bytes()).is_none()
        }
        Some(WordPart::Arith(id)) => {
            prescan_arith(unit, *id, hints);
            hints.computed.extend(target);
            false
        }
        Some(WordPart::Param(p)) => {
            let source = match p.target {
                ParamTarget::Named(sym) => Some(sym),
                _ => None,
            };
            match (&p.op, &p.subscript) {
                (ParamOp::Length, None) => {
                    hints.bytes.extend(source);
                    hints.computed.extend(target);
                    false
                }
                (ParamOp::Trim { .. }, _) => {
                    hints.bytes.extend(source);
                    true
                }
                (ParamOp::None, Some(sub)) => {
                    if let Subscript::Index(index) = sub {
                        prescan_arith(unit, *index, hints);
                    }
                    true
                }
                // `x=$y` takes the representation of `y`.
                _ => false,
            }
        }
        _ => true,
    };
    if is_text {
        hints.bytes.extend(target);
    }
}

pub(super) fn prescan_arith(unit: &HirUnit, id: ArithId, hints: &mut VarHints) {
    let Some((expr, _)) = unit.native_arith(id) else {
        return;
    };
    match expr {
        ArithExpr::Var(sym) => {
            hints.ints.insert(*sym);
        }
        ArithExpr::Word(wid) => {
            if let Some((w, _)) = unit.word(*wid)
                && let Some(WordPart::Param(p)) = unwrap_single_part(&w.parts)
                && let ParamTarget::Named(sym) = p.target
            {
                if p.subscript.is_some() {
                    if let Some(index) = element_index(p) {
                        prescan_arith(unit, index, hints);
                    }
                    return;
                }
                match p.op {
                    ParamOp::None => {
                        hints.ints.insert(sym);
                    }
                    ParamOp::Length => {
                        hints.bytes.insert(sym);
                    }
                    _ => {}
                }
            }
        }
        ArithExpr::Unary { expr, .. } => prescan_arith(unit, *expr, hints),
        ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
            prescan_arith(unit, *lhs, hints);
            prescan_arith(unit, *rhs, hints);
        }
        ArithExpr::Subscript { index, .. } => prescan_arith(unit, *index, hints),
        ArithExpr::Assign {
            target,
            index,
            value,
            ..
        } => {
            match index {
                Some(index) => prescan_arith(unit, *index, hints),
                None => {
                    hints.ints.insert(*target);
                }
            }
            prescan_arith(unit, *value, hints);
        }
        ArithExpr::PreInc { var, index }
        | ArithExpr::PreDec { var, index }
        | ArithExpr::PostInc { var, index }
        | ArithExpr::PostDec { var, index } => match index {
            Some(index) => prescan_arith(unit, *index, hints),
            None => {
                hints.ints.insert(*var);
            }
        },
        _ => {}
    }
}

fn prescan_cond(unit: &HirUnit, id: CondId, hints: &mut VarHints) {
    let Some((expr, _)) = unit.cond(id) else {
        return;
    };
    match expr {
        CondExpr::WordNonEmpty(w) => prescan_word_as_bytes(unit, *w, hints),
        CondExpr::Not(inner) => prescan_cond(unit, *inner, hints),
        CondExpr::And(a, b) | CondExpr::Or(a, b) => {
            prescan_cond(unit, *a, hints);
            prescan_cond(unit, *b, hints);
        }
        CondExpr::Unary { op, arg } if matches!(op.as_bytes(), b"-n" | b"-z") => {
            prescan_word_as_bytes(unit, *arg, hints);
        }
        CondExpr::Binary { op, lhs, rhs } => match op.as_bytes() {
            b"-lt" | b"-le" | b"-gt" | b"-ge" | b"-eq" | b"-ne" => {
                prescan_word_as_int(unit, *lhs, hints);
                prescan_word_as_int(unit, *rhs, hints);
            }
            b"==" | b"=" | b"!=" => {
                prescan_word_as_bytes(unit, *lhs, hints);
                prescan_word_as_bytes(unit, *rhs, hints);
            }
            _ => {}
        },
        _ => {}
    }
}

pub(super) fn prescan_word_as_int(unit: &HirUnit, wid: WordId, hints: &mut VarHints) {
    let Some((w, _)) = unit.word(wid) else {
        return;
    };
    if let Some(part) = unwrap_single_part(&w.parts) {
        match part {
            WordPart::Arith(aid) => prescan_arith(unit, *aid, hints),
            WordPart::Param(p) if p.subscript.is_none() => {
                if let ParamTarget::Named(sym) = p.target {
                    match p.op {
                        ParamOp::None => {
                            hints.ints.insert(sym);
                        }
                        ParamOp::Length => {
                            hints.bytes.insert(sym);
                        }
                        _ => {}
                    }
                }
            }
            WordPart::Param(p) => {
                if let Some(index) = element_index(p) {
                    prescan_arith(unit, index, hints);
                }
            }
            _ => {}
        }
    }
}

pub(super) fn prescan_word_as_bytes(unit: &HirUnit, wid: WordId, hints: &mut VarHints) {
    let Some((w, _)) = unit.word(wid) else {
        return;
    };
    if let Some(WordPart::Param(p)) = unwrap_single_part(&w.parts)
        && p.subscript.is_none()
        && matches!(p.op, ParamOp::None | ParamOp::Trim { .. })
        && let ParamTarget::Named(sym) = p.target
    {
        hints.bytes.insert(sym);
    }
}

/// Returns the variable that the operand `name`, `name=text`, or `name=$x` of `integer` declares.
fn declared_name(unit: &HirUnit, state: &ShellState, wid: WordId) -> Option<Symbol> {
    let parts = &unit.word(wid)?.0.parts;
    if let Some(lit) = literal_text(parts) {
        let name = lit.as_bytes().split(|&c| c == b'=').next()?;
        return state.interner.lookup(name);
    }
    let [WordPart::DoubleQuoted(inner)] = parts.as_slice() else {
        return None;
    };
    let WordPart::Literal { bytes, .. } = inner.first()? else {
        return None;
    };
    state.interner.lookup(bytes.as_bytes())
}

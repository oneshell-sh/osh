//! Tier-2 analysis of simple commands that only compute a status: constants and tests.
//!
//! [`SimpleForm`] already says what the command is. Unlike `[[ ... ]]`, the operands of
//! `[ ... ]` are ordinary arguments: an unquoted empty one disappears, `=` compares text instead
//! of a pattern, and integers are decimal text, not arithmetic.

use osh_core::Symbol;
use osh_hir::{
    HirUnit, SimpleForm, TestBinaryOp, TestExpr, TestIntOp, WordId, WordPart, literal_text,
};
use osh_mir::CmpOp;
use rustc_hash::FxHashSet;

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{prescan_word_as_bytes, prescan_word_as_int, unwrap_single_part};
use crate::osr::func_analyze::FuncAnalyzer;
use crate::osr::func_plan::{FuncBytesExpr, FuncCond, FuncIntExpr};
use crate::osr::inline_args::{args_split, is_unquoted_expansion};
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::plan::{OsrBytesExpr, OsrCond, OsrIntExpr};

const fn cmp_op(op: TestIntOp) -> CmpOp {
    match op {
        TestIntOp::Eq => CmpOp::Eq,
        TestIntOp::Ne => CmpOp::Ne,
        TestIntOp::Lt => CmpOp::Lt,
        TestIntOp::Le => CmpOp::Le,
        TestIntOp::Gt => CmpOp::Gt,
        TestIntOp::Ge => CmpOp::Ge,
    }
}

/// Returns `false` for literal words whose expansion may differ from their text.
fn operand_is_stable(unit: &HirUnit, wid: WordId) -> bool {
    unit.word_literal(wid).is_none() || unit.fixed_arg(wid).is_some()
}

/// Collects integer and text hints from the operands of a test.
pub(super) fn prescan_test(
    unit: &HirUnit,
    expr: &TestExpr<WordId>,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    match expr {
        TestExpr::NonEmpty(word)
        | TestExpr::Unary {
            op: b'n' | b'z',
            arg: word,
        } => prescan_word_as_bytes(unit, *word, forced_bytes),
        TestExpr::Binary { op, lhs, rhs } => match op {
            TestBinaryOp::Int(_) => {
                prescan_word_as_int(unit, *lhs, forced_int, forced_bytes);
                prescan_word_as_int(unit, *rhs, forced_int, forced_bytes);
            }
            TestBinaryOp::TextEq | TestBinaryOp::TextNe => {
                prescan_word_as_bytes(unit, *lhs, forced_bytes);
                prescan_word_as_bytes(unit, *rhs, forced_bytes);
            }
            _ => {}
        },
        TestExpr::Not(inner) => prescan_test(unit, inner, forced_int, forced_bytes),
        _ => {}
    }
}

impl Analyzer<'_> {
    /// Analyzes a constant or test command as a condition.
    pub(super) fn analyze_simple_cond(&mut self, form: &SimpleForm<'_>) -> Option<OsrCond> {
        match form {
            SimpleForm::Const { builtin, success } => {
                self.mark_builtin_checked(builtin);
                Some(OsrCond::IntCmp {
                    op: if *success { CmpOp::Eq } else { CmpOp::Ne },
                    lhs: OsrIntExpr::Const(0),
                    rhs: OsrIntExpr::Const(0),
                })
            }
            SimpleForm::Test { builtin, expr } => {
                self.mark_builtin_checked(builtin);
                self.analyze_test(expr)
            }
            _ => None,
        }
    }

    fn analyze_test(&mut self, expr: &TestExpr<WordId>) -> Option<OsrCond> {
        Some(match expr {
            TestExpr::NonEmpty(word)
            | TestExpr::Unary {
                op: b'n',
                arg: word,
            } => OsrCond::BytesNonEmpty(self.analyze_test_text(*word)?),
            TestExpr::Unary {
                op: b'z',
                arg: word,
            } => OsrCond::BytesEmpty(self.analyze_test_text(*word)?),
            TestExpr::Binary { op, lhs, rhs } => match op {
                TestBinaryOp::Int(op) => OsrCond::IntCmp {
                    op: cmp_op(*op),
                    lhs: self.analyze_test_int(*lhs)?,
                    rhs: self.analyze_test_int(*rhs)?,
                },
                TestBinaryOp::TextEq | TestBinaryOp::TextNe => OsrCond::BytesEq {
                    lhs: self.analyze_test_text(*lhs)?,
                    rhs: self.analyze_test_text(*rhs)?,
                    negated: *op == TestBinaryOp::TextNe,
                },
                _ => return None,
            },
            TestExpr::Not(inner) => OsrCond::Not(Box::new(self.analyze_test(inner)?)),
            // All operands expand before `-a` and `-o` run, unlike `&&` and `||`.
            _ => return None,
        })
    }

    fn note_test_operand(&mut self, wid: WordId) -> Option<bool> {
        let unquoted = is_unquoted_expansion(&self.unit.word(wid)?.0.parts);
        if unquoted {
            self.unquoted_args = Some(args_split(self.state));
        }
        Some(unquoted)
    }

    fn analyze_test_int(&mut self, wid: WordId) -> Option<OsrIntExpr> {
        self.note_test_operand(wid)?;
        if let Some(WordPart::Param(p)) = unwrap_single_part(&self.unit.word(wid)?.0.parts)
            && p.subscript.is_some()
        {
            self.check_element_expansion(p)?;
            return Some(OsrIntExpr::Element {
                word: wid,
                empty_is_zero: false,
            });
        }
        self.analyze_int_arg(wid, true)
    }

    fn analyze_test_text(&mut self, wid: WordId) -> Option<OsrBytesExpr> {
        if !operand_is_stable(self.unit, wid) {
            return None;
        }
        let unquoted = self.note_test_operand(wid)?;
        let (expr, guard) = self.analyze_bytes_arg(wid, unquoted)?;
        Some(if guard {
            OsrBytesExpr::OneField(Box::new(expr))
        } else {
            expr
        })
    }
}

impl FuncAnalyzer<'_> {
    /// Analyzes a constant or test command as a condition.
    pub(super) fn analyze_simple_cond(&mut self, form: &SimpleForm<'_>) -> Option<FuncCond> {
        match form {
            SimpleForm::Const { builtin, success } => {
                self.mark_builtin_checked(builtin);
                Some(FuncCond::Const(*success))
            }
            SimpleForm::Test { builtin, expr } => {
                self.mark_builtin_checked(builtin);
                self.analyze_test(expr)
            }
            _ => None,
        }
    }

    fn analyze_test(&mut self, expr: &TestExpr<WordId>) -> Option<FuncCond> {
        Some(match expr {
            TestExpr::NonEmpty(word)
            | TestExpr::Unary {
                op: b'n',
                arg: word,
            } => FuncCond::BytesNonEmpty(self.analyze_test_text(*word)?),
            TestExpr::Unary {
                op: b'z',
                arg: word,
            } => FuncCond::BytesEmpty(self.analyze_test_text(*word)?),
            TestExpr::Binary { op, lhs, rhs } => match op {
                TestBinaryOp::Int(op) => FuncCond::IntCmp {
                    op: cmp_op(*op),
                    lhs: self.analyze_test_int(*lhs)?,
                    rhs: self.analyze_test_int(*rhs)?,
                },
                TestBinaryOp::TextEq | TestBinaryOp::TextNe => FuncCond::BytesEq {
                    lhs: self.analyze_test_text(*lhs)?,
                    rhs: self.analyze_test_text(*rhs)?,
                    negated: *op == TestBinaryOp::TextNe,
                },
                _ => return None,
            },
            TestExpr::Not(inner) => FuncCond::Not(Box::new(self.analyze_test(inner)?)),
            // All operands expand before `-a` and `-o` run, unlike `&&` and `||`.
            _ => return None,
        })
    }

    fn analyze_test_int(&mut self, wid: WordId) -> Option<FuncIntExpr> {
        let parts = &self.unit.word(wid)?.0.parts;
        if is_unquoted_expansion(parts) {
            self.unquoted_args = Some(args_split(self.state));
        }
        if let Some(lit) = literal_text(parts) {
            return parse_canonical_decimal(lit.as_bytes()).map(FuncIntExpr::Const);
        }
        let expr = self.analyze_int_word(wid)?;
        if let FuncIntExpr::Var(idx) = expr {
            self.note_text_read(idx);
        }
        Some(expr)
    }

    /// Function code has no guard for operands that expand to zero or several fields, so only
    /// quoted and integer operands qualify.
    fn analyze_test_text(&mut self, wid: WordId) -> Option<FuncBytesExpr> {
        if !operand_is_stable(self.unit, wid) {
            return None;
        }
        let unquoted = is_unquoted_expansion(&self.unit.word(wid)?.0.parts);
        let expr = self.analyze_bytes_word(wid)?;
        if unquoted {
            if !matches!(expr, FuncBytesExpr::IntToStr(_)) {
                return None;
            }
            self.unquoted_args = Some(args_split(self.state));
        }
        Some(expr)
    }
}

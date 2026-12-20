//! Tier-2 analysis of simple commands that only compute a status: constants and tests.
//!
//! [`SimpleForm`] already says what the command is. Unlike `[[ ... ]]`, the operands of
//! `[ ... ]` are ordinary arguments: an unquoted empty one disappears, `=` compares text instead
//! of a pattern, and integers are decimal text, not arithmetic.

use crate::mir::CmpOp;
use osh_hir::{HirUnit, SimpleForm, TestBinaryOp, TestExpr, TestIntOp, WordId, WordPart};

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::unwrap_single_part;
use crate::osr::inline_args::{args_split, is_unquoted_expansion};
use crate::osr::plan::{BytesExpr, Cond, IntExpr};
use crate::osr::prescan::{VarHints, prescan_word_as_bytes, prescan_word_as_int};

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
pub(super) fn prescan_test(unit: &HirUnit, expr: &TestExpr<WordId>, hints: &mut VarHints) {
    match expr {
        TestExpr::NonEmpty(word)
        | TestExpr::Unary {
            op: b'n' | b'z',
            arg: word,
        } => prescan_word_as_bytes(unit, *word, hints),
        TestExpr::Binary { op, lhs, rhs } => match op {
            TestBinaryOp::Int(_) => {
                prescan_word_as_int(unit, *lhs, hints);
                prescan_word_as_int(unit, *rhs, hints);
            }
            TestBinaryOp::TextEq | TestBinaryOp::TextNe => {
                prescan_word_as_bytes(unit, *lhs, hints);
                prescan_word_as_bytes(unit, *rhs, hints);
            }
            _ => {}
        },
        TestExpr::Not(inner) => prescan_test(unit, inner, hints),
        _ => {}
    }
}

impl Analyzer<'_> {
    /// Analyzes a constant or test command as a condition.
    pub(super) fn analyze_simple_cond(&mut self, form: &SimpleForm<'_>) -> Option<Cond> {
        match form {
            SimpleForm::Const { builtin, success } => {
                self.mark_builtin_checked(builtin);
                Some(Cond::Const(*success))
            }
            SimpleForm::Test { builtin, expr } => {
                self.mark_builtin_checked(builtin);
                self.analyze_test(expr)
            }
            _ => None,
        }
    }

    fn analyze_test(&mut self, expr: &TestExpr<WordId>) -> Option<Cond> {
        Some(match expr {
            TestExpr::NonEmpty(word)
            | TestExpr::Unary {
                op: b'n',
                arg: word,
            } => Cond::BytesNonEmpty(self.analyze_test_text(*word)?),
            TestExpr::Unary {
                op: b'z',
                arg: word,
            } => Cond::BytesEmpty(self.analyze_test_text(*word)?),
            TestExpr::Binary { op, lhs, rhs } => match op {
                TestBinaryOp::Int(op) => Cond::IntCmp {
                    op: cmp_op(*op),
                    lhs: self.analyze_test_int(*lhs)?,
                    rhs: self.analyze_test_int(*rhs)?,
                },
                TestBinaryOp::TextEq | TestBinaryOp::TextNe => Cond::BytesEq {
                    lhs: self.analyze_test_text(*lhs)?,
                    rhs: self.analyze_test_text(*rhs)?,
                    negated: *op == TestBinaryOp::TextNe,
                },
                _ => return None,
            },
            TestExpr::Not(inner) => Cond::Not(Box::new(self.analyze_test(inner)?)),
            // All operands expand before `-a` and `-o` run, unlike `&&` and `||`.
            _ => return None,
        })
    }

    fn note_test_operand(&mut self, wid: WordId) -> Option<bool> {
        let unquoted = is_unquoted_expansion(&self.unit.word(wid)?.0.parts);
        if unquoted {
            self.footprint.unquoted_args = Some(args_split(self.state));
        }
        Some(unquoted)
    }

    fn analyze_test_int(&mut self, wid: WordId) -> Option<IntExpr> {
        self.note_test_operand(wid)?;
        if let Some(WordPart::Param(p)) = unwrap_single_part(&self.unit.word(wid)?.0.parts)
            && p.subscript.is_some()
        {
            self.check_element_expansion(p)?;
            return Some(IntExpr::Element {
                word: wid,
                empty_is_zero: false,
            });
        }
        self.analyze_int_arg(wid, true)
    }

    fn analyze_test_text(&mut self, wid: WordId) -> Option<BytesExpr> {
        if !operand_is_stable(self.unit, wid) {
            return None;
        }
        let unquoted = self.note_test_operand(wid)?;
        let (expr, guard) = self.analyze_bytes_arg(wid, unquoted)?;
        Some(if guard {
            BytesExpr::OneField(Box::new(expr))
        } else {
            expr
        })
    }
}

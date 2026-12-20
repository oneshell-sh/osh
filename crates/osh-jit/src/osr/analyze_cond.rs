//! Condition eligibility for native loops and functions.

use crate::mir::{CmpOp, CompiledPattern};
use osh_core::{DialectId, SmallBytes};
use osh_hir::{
    BlockScopeKind, CondExpr, CondId, ListOp, Stmt, StmtId, WordId, WordPart, is_glob_meta_byte,
};

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::extract_constant_pattern;
use crate::osr::plan::Cond;

/// Scans unescaped `(#...)` glob flag groups outside `[...]` and returns `(has_b, has_m)`.
#[must_use]
pub fn has_backref_or_match_flag(pat: &[u8]) -> (bool, bool) {
    let mut has_b = false;
    let mut has_m = false;
    let mut in_bracket = false;
    let mut i = 0usize;
    while i < pat.len() {
        if pat[i] == b'\\' {
            i = (i + 2).min(pat.len());
            continue;
        }
        if in_bracket {
            if pat[i..].starts_with(b"[:")
                && let Some(rel) = pat[i + 2..].windows(2).position(|w| w == b":]")
            {
                i += 2 + rel + 2;
                continue;
            }
            if pat[i] == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        if pat[i] == b'[' {
            in_bracket = true;
            i += 1;
            if pat.get(i) == Some(&b'^') || pat.get(i) == Some(&b'!') {
                i += 1;
            }
            if pat.get(i) == Some(&b']') {
                i += 1;
            }
            continue;
        }
        if pat[i..].starts_with(b"(#")
            && let Some(rel) = pat[i + 2..].iter().position(|&c| c == b')')
        {
            let body = &pat[i + 2..i + 2 + rel];
            if body.first() != Some(&b'q') {
                if body.contains(&b'b') {
                    has_b = true;
                }
                if body.contains(&b'm') {
                    has_m = true;
                }
            }
            i += 2 + rel + 1;
            continue;
        }
        i += 1;
    }
    (has_b, has_m)
}

impl Analyzer<'_> {
    pub(super) fn analyze_cond_stmt(&mut self, stmt_id: StmtId) -> Option<Cond> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                Some(Cond::Arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } if redirs.is_empty() => self.analyze_cond_expr(*expr),
            Stmt::Simple(cmd) if cmd.is_bare() => self.analyze_simple_cond(&cmd.form(self.unit)),
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            } if redirs.is_empty() => self.analyze_cond_stmt(*body),
            Stmt::Pipeline {
                stages,
                negated,
                timed: None,
                ..
            } if stages.len() == 1 => {
                let inner = self.analyze_cond_stmt(stages[0])?;
                Some(if *negated {
                    Cond::Not(Box::new(inner))
                } else {
                    inner
                })
            }
            Stmt::List {
                first,
                op: ListOp::And,
                second,
            } => {
                let a = self.analyze_cond_stmt(*first)?;
                let b = self.analyze_cond_stmt(*second)?;
                Some(Cond::And(Box::new(a), Box::new(b)))
            }
            Stmt::List {
                first,
                op: ListOp::Or,
                second,
            } => {
                let a = self.analyze_cond_stmt(*first)?;
                let b = self.analyze_cond_stmt(*second)?;
                Some(Cond::Or(Box::new(a), Box::new(b)))
            }
            _ => None,
        }
    }

    pub(super) fn analyze_cond_expr(&mut self, id: CondId) -> Option<Cond> {
        let expr = &self.unit.cond(id)?.0;
        match expr {
            CondExpr::WordNonEmpty(w) => {
                let b = self.analyze_bytes_word(*w)?;
                Some(Cond::BytesNonEmpty(b))
            }
            CondExpr::Not(inner) => Some(Cond::Not(Box::new(self.analyze_cond_expr(*inner)?))),
            CondExpr::And(lhs, rhs) => {
                let a = self.analyze_cond_expr(*lhs)?;
                let b = self.analyze_cond_expr(*rhs)?;
                Some(Cond::And(Box::new(a), Box::new(b)))
            }
            CondExpr::Or(lhs, rhs) => {
                let a = self.analyze_cond_expr(*lhs)?;
                let b = self.analyze_cond_expr(*rhs)?;
                Some(Cond::Or(Box::new(a), Box::new(b)))
            }
            CondExpr::Unary { op, arg } => match op.as_bytes() {
                b"-n" => {
                    let b = self.analyze_bytes_word(*arg)?;
                    Some(Cond::BytesNonEmpty(b))
                }
                b"-z" => {
                    let b = self.analyze_bytes_word(*arg)?;
                    Some(Cond::BytesEmpty(b))
                }
                _ => None,
            },
            CondExpr::Binary { op, lhs, rhs } => match op.as_bytes() {
                b"-lt" | b"-le" | b"-gt" | b"-ge" | b"-eq" | b"-ne" => {
                    let cmp = match op.as_bytes() {
                        b"-lt" => CmpOp::Lt,
                        b"-le" => CmpOp::Le,
                        b"-gt" => CmpOp::Gt,
                        b"-ge" => CmpOp::Ge,
                        b"-eq" => CmpOp::Eq,
                        b"-ne" => CmpOp::Ne,
                        _ => unreachable!(),
                    };
                    let l = self.analyze_int_word(*lhs)?;
                    let r = self.analyze_int_word(*rhs)?;
                    Some(Cond::IntCmp {
                        op: cmp,
                        lhs: l,
                        rhs: r,
                    })
                }
                b"==" | b"=" | b"!=" => {
                    let negated = op.as_bytes() == b"!=";
                    let l = self.analyze_bytes_word(*lhs)?;
                    if self.rhs_is_literal_equality(*rhs)
                        && !self.state.core.options.glob_nocase()
                        && let Some(r) = self.analyze_bytes_word(*rhs)
                    {
                        return Some(Cond::BytesEq {
                            lhs: l,
                            rhs: r,
                            negated,
                        });
                    }
                    let (pat, raw) = self.analyze_pattern(*rhs)?;
                    Some(Cond::PatternMatch {
                        src: l,
                        pattern: pat,
                        raw_pattern: raw,
                        negated,
                    })
                }
                _ => None,
            },
        }
    }

    /// Returns a constant pattern that native code can match, with its text.
    pub(super) fn analyze_pattern(&self, word: WordId) -> Option<(CompiledPattern, SmallBytes)> {
        let pattern = extract_constant_pattern(self.unit, word)?;
        let CompiledPattern::Glob(raw) = &pattern else {
            return None;
        };
        let raw = raw.clone();
        if self.state.core.options.get(osh_core::OptId::ExtendedGlob)
            && has_backref_or_match_flag(raw.as_bytes()) != (false, false)
        {
            return None;
        }
        Some((pattern, raw))
    }

    fn rhs_is_literal_equality(&self, rhs: WordId) -> bool {
        let Some((word, _)) = self.unit.word(rhs) else {
            return false;
        };
        if word.parts.is_empty() {
            return true;
        }
        if word.parts.iter().all(|p| {
            matches!(
                p,
                WordPart::DoubleQuoted(_) | WordPart::Literal { quoted: true, .. }
            )
        }) {
            return true;
        }
        if word.parts.len() == 1
            && matches!(word.parts[0], WordPart::Param(_))
            && self.unit.dialect == DialectId::Zsh
            && !self.state.core.options.glob_on_expansion()
        {
            return true;
        }
        word.parts.iter().all(|p| {
            matches!(
                p,
                WordPart::Literal { bytes, quoted: false }
                    if !bytes.as_bytes().iter().copied().any(is_glob_meta_byte)
            )
        })
    }
}

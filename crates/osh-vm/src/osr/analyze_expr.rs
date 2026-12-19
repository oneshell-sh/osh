//! Expression and condition eligibility analysis methods for OSR [`Analyzer`].

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, BlockScopeKind, CondExpr, CondId,
    ListOp, ParamExpand, ParamOp, ParamTarget, SimpleCmd, Stmt, StmtId, Subscript, WordId,
    WordPart,
};
use osh_mir::{CmpOp, CompiledPattern};
use osh_state::Value;

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{
    extract_constant_pattern, extract_pure_literal, has_no_param_mods, is_glob_meta_byte,
    is_plain_named_param, parse_decimal_i64, unwrap_single_part, word_has_subscript_flags,
};
use crate::osr::expanded_text::element_index;
use crate::osr::plan::{OsrBytesExpr, OsrCond, OsrIntExpr};

/// Upper bound on concatenated word parts so transient results never outlive the
/// 32-entry OSR scratch ring within one expression.
const MAX_CONCAT_PARTS: usize = 8;

impl Analyzer<'_> {
    pub(super) fn check_arith(&mut self, id: ArithId) -> Option<()> {
        if let Some(fixed) = self.unit.expanded_arith_for(id) {
            self.check_expanded_text(fixed)?;
            return self.check_arith(fixed);
        }
        let expr = &self.unit.native_arith(id)?.0;
        match expr {
            ArithExpr::Int(_) => Some(()),
            ArithExpr::Var(sym) => {
                self.use_int_var(*sym, true, false, false)?;
                Some(())
            }
            ArithExpr::Word(wid) => {
                let word = &self.unit.word(*wid)?.0;
                match unwrap_single_part(&word.parts)? {
                    WordPart::Literal { bytes, .. } => {
                        parse_decimal_i64(bytes.as_bytes())?;
                        Some(())
                    }
                    WordPart::Param(p) if is_plain_named_param(p) => {
                        let ParamTarget::Named(sym) = p.target else {
                            return None;
                        };
                        self.use_int_var(sym, true, false, false)?;
                        Some(())
                    }
                    WordPart::Param(p) if element_index(p).is_some() => {
                        self.check_element_expansion(p)
                    }
                    WordPart::Param(p)
                        if matches!(p.op, ParamOp::Length)
                            && p.subscript.is_none()
                            && has_no_param_mods(p) =>
                    {
                        let ParamTarget::Named(sym) = p.target else {
                            return None;
                        };
                        self.use_bytes_var(sym, true, false)?;
                        self.has_bytes_len = true;
                        Some(())
                    }
                    _ => None,
                }
            }
            ArithExpr::Unary { op, expr } => {
                match op {
                    ArithUnaryOp::Plus
                    | ArithUnaryOp::Neg
                    | ArithUnaryOp::BitNot
                    | ArithUnaryOp::LogNot => {}
                }
                self.check_arith(*expr)
            }
            ArithExpr::Binary { op, lhs, rhs } => {
                if matches!(op, ArithBinOp::Div | ArithBinOp::Rem)
                    && !self.is_safe_const_divisor(*rhs)
                {
                    self.has_fallible_arith = true;
                }
                if !matches!(
                    op,
                    ArithBinOp::Add
                        | ArithBinOp::Sub
                        | ArithBinOp::Mul
                        | ArithBinOp::Div
                        | ArithBinOp::Rem
                        | ArithBinOp::Eq
                        | ArithBinOp::Ne
                        | ArithBinOp::Lt
                        | ArithBinOp::Le
                        | ArithBinOp::Gt
                        | ArithBinOp::Ge
                        | ArithBinOp::LogAnd
                        | ArithBinOp::LogOr
                ) {
                    return None;
                }
                self.check_arith(*lhs)?;
                self.check_arith(*rhs)
            }
            ArithExpr::Assign {
                op,
                target,
                index: None,
                value,
            } => {
                if matches!(op, ArithAssignOp::DivAssign | ArithAssignOp::RemAssign)
                    && !self.is_safe_const_divisor(*value)
                {
                    self.has_fallible_arith = true;
                }
                if !matches!(
                    op,
                    ArithAssignOp::Assign
                        | ArithAssignOp::AddAssign
                        | ArithAssignOp::SubAssign
                        | ArithAssignOp::MulAssign
                        | ArithAssignOp::DivAssign
                        | ArithAssignOp::RemAssign
                ) {
                    return None;
                }
                self.check_arith(*value)?;
                let reads_target = !matches!(op, ArithAssignOp::Assign);
                self.use_int_var(*target, reads_target, true, false)?;
                Some(())
            }
            ArithExpr::PreInc { var, index: None }
            | ArithExpr::PreDec { var, index: None }
            | ArithExpr::PostInc { var, index: None }
            | ArithExpr::PostDec { var, index: None } => {
                self.use_int_var(*var, true, true, false)?;
                Some(())
            }
            ArithExpr::Comma { lhs, rhs } => {
                self.check_arith(*lhs)?;
                self.check_arith(*rhs)
            }
            _ => self.check_arith_element(id),
        }
    }

    pub(super) fn analyze_int_word(&mut self, wid: WordId) -> Option<OsrIntExpr> {
        let word = &self.unit.word(wid)?.0;
        if let Some(lit) = extract_pure_literal(&word.parts) {
            return Some(OsrIntExpr::Const(parse_decimal_i64(lit.as_bytes())?));
        }
        match unwrap_single_part(&word.parts)? {
            WordPart::Arith(aid) => {
                self.check_arith(*aid)?;
                Some(OsrIntExpr::Arith(*aid))
            }
            WordPart::Param(p) => {
                if p.subscript.is_some() || !has_no_param_mods(p) {
                    return None;
                }
                let ParamTarget::Named(sym) = p.target else {
                    return None;
                };
                match p.op {
                    ParamOp::None => {
                        let idx = self.use_int_var(sym, true, false, false)?;
                        Some(OsrIntExpr::Var(idx))
                    }
                    ParamOp::Length => {
                        let bidx = self.use_bytes_var(sym, true, false)?;
                        self.has_bytes_len = true;
                        Some(OsrIntExpr::BytesLen(Box::new(OsrBytesExpr::Var(bidx))))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn analyze_bytes_word(&mut self, wid: WordId) -> Option<OsrBytesExpr> {
        let word = &self.unit.word(wid)?.0;
        if word.parts.is_empty() {
            return Some(OsrBytesExpr::Literal(SmallBytes::empty()));
        }
        if let Some(lit) = extract_pure_literal(&word.parts) {
            return Some(OsrBytesExpr::Literal(lit));
        }
        match unwrap_single_part(&word.parts)? {
            WordPart::Param(p) => self.analyze_bytes_param(p),
            _ => None,
        }
    }

    /// Analyzes an assignment-context word (scalar RHS or associative key/value), where no
    /// field splitting, globbing, or brace expansion applies, so literals, scalar parameters,
    /// integer variables, and `$((...))` may be concatenated left to right.
    pub(super) fn analyze_assign_bytes_word(&mut self, wid: WordId) -> Option<OsrBytesExpr> {
        if let Some(expr) = self.analyze_bytes_word(wid) {
            return Some(expr);
        }
        let unit = self.unit;
        let mut out = Vec::new();
        self.collect_assign_parts(&unit.word(wid)?.0.parts, false, &mut out)?;
        match out.len() {
            0 => Some(OsrBytesExpr::Literal(SmallBytes::empty())),
            1 => out.pop(),
            2..=MAX_CONCAT_PARTS => Some(OsrBytesExpr::Concat(out)),
            _ => None,
        }
    }

    fn collect_assign_parts(
        &mut self,
        parts: &[WordPart],
        in_dquote: bool,
        out: &mut Vec<OsrBytesExpr>,
    ) -> Option<()> {
        for (pos, part) in parts.iter().enumerate() {
            let expr = match part {
                WordPart::Literal { bytes, quoted } => {
                    let b = bytes.as_bytes();
                    // Unquoted `~`, glob metacharacters, and a leading `=` may expand.
                    if !(in_dquote || *quoted)
                        && (b.contains(&b'~')
                            || b.iter().copied().any(is_glob_meta_byte)
                            || (pos == 0 && b.first() == Some(&b'=')))
                    {
                        return None;
                    }
                    if b.is_empty() {
                        continue;
                    }
                    OsrBytesExpr::Literal(bytes.clone())
                }
                WordPart::DoubleQuoted(inner) => {
                    self.collect_assign_parts(inner, true, out)?;
                    continue;
                }
                WordPart::Arith(aid) => {
                    self.check_arith(*aid)?;
                    OsrBytesExpr::IntToStr(Box::new(OsrIntExpr::Arith(*aid)))
                }
                WordPart::Param(p) => match self.analyze_bytes_param(p) {
                    Some(expr) => expr,
                    None => self.analyze_int_str_param(p)?,
                },
                _ => return None,
            };
            out.push(expr);
        }
        Some(())
    }

    /// Reads a plain integer-tracked `$i` as its decimal string.
    fn analyze_int_str_param(&mut self, p: &ParamExpand) -> Option<OsrBytesExpr> {
        if !is_plain_named_param(p) {
            return None;
        }
        let ParamTarget::Named(sym) = p.target else {
            return None;
        };
        let idx = self.read_int_text(sym)?;
        Some(OsrBytesExpr::IntToStr(Box::new(OsrIntExpr::Var(idx))))
    }

    fn analyze_bytes_param(&mut self, p: &ParamExpand) -> Option<OsrBytesExpr> {
        if !has_no_param_mods(p) {
            return None;
        }
        let ParamTarget::Named(sym) = p.target else {
            return None;
        };
        match (&p.subscript, &p.op) {
            (None, ParamOp::None) => {
                let idx = self.use_bytes_var(sym, true, false)?;
                Some(OsrBytesExpr::Var(idx))
            }
            (
                None,
                ParamOp::Trim {
                    side,
                    longest,
                    pattern,
                },
            ) => {
                let pat = extract_constant_pattern(self.unit, *pattern)?;
                let src = self.use_bytes_var(sym, true, false)?;
                Some(OsrBytesExpr::Trim {
                    src,
                    side: *side,
                    longest: *longest,
                    pattern: pat,
                })
            }
            (Some(sub), ParamOp::None) => self.analyze_subscript_read(sym, sub),
            _ => None,
        }
    }

    fn analyze_subscript_read(&mut self, sym: Symbol, sub: &Subscript) -> Option<OsrBytesExpr> {
        match self.runtime_value_kind(sym)? {
            Value::AssocArray(_) => {
                let key = match sub {
                    Subscript::Key(w) | Subscript::IndexOrKey { key: w, .. } => {
                        if word_has_subscript_flags(self.unit, *w) {
                            return None;
                        }
                        self.analyze_bytes_word(*w)?
                    }
                    Subscript::Index(aid) => match self.unit.native_arith(*aid)?.0 {
                        ArithExpr::Var(ksym) => {
                            let bytes = self.state.interner.try_resolve(ksym)?;
                            OsrBytesExpr::Literal(SmallBytes::from_slice(bytes))
                        }
                        ArithExpr::Int(n) => OsrBytesExpr::Literal(SmallBytes::from(n.to_string())),
                        _ => return None,
                    },
                    _ => return None,
                };
                let assoc_slot = self.use_assoc_var(sym, false)?;
                self.has_assoc_get = true;
                Some(OsrBytesExpr::AssocGet {
                    assoc_slot,
                    var_sym: sym,
                    key: Box::new(key),
                })
            }
            Value::DenseArray(_) | Value::SparseArray(_) => {
                let index = match sub {
                    Subscript::Index(aid) | Subscript::IndexOrKey { arith: aid, .. } => {
                        self.check_arith(*aid)?;
                        OsrIntExpr::Arith(*aid)
                    }
                    Subscript::Key(w) => {
                        if word_has_subscript_flags(self.unit, *w) {
                            return None;
                        }
                        self.analyze_int_word(*w)?
                    }
                    _ => return None,
                };
                let arr_slot = self.use_array_var(sym, false)?;
                self.has_array_index_get = true;
                Some(OsrBytesExpr::ArrayGet {
                    arr_slot,
                    index: Box::new(index),
                })
            }
            _ => None,
        }
    }

    /// Analyzes a bare `:`, `true`, or `false` as a constant condition.
    pub(super) fn analyze_const_command(&mut self, cmd: &SimpleCmd) -> Option<OsrCond> {
        if cmd.args.len() != 1 || !cmd.assigns.is_empty() || !cmd.redirs.is_empty() {
            return None;
        }
        let name = extract_pure_literal(&self.unit.word(cmd.args[0])?.0.parts)?;
        let (builtin, op): (&'static [u8], _) = match name.as_bytes() {
            b":" => (b":", CmpOp::Eq),
            b"true" => (b"true", CmpOp::Eq),
            b"false" => (b"false", CmpOp::Ne),
            _ => return None,
        };
        if !self.checked_builtins.contains(&builtin) {
            self.checked_builtins.push(builtin);
        }
        Some(OsrCond::IntCmp {
            op,
            lhs: OsrIntExpr::Const(0),
            rhs: OsrIntExpr::Const(0),
        })
    }

    pub(super) fn analyze_cond_stmt(&mut self, stmt_id: StmtId) -> Option<OsrCond> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                Some(OsrCond::Arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } if redirs.is_empty() => self.analyze_cond_expr(*expr),
            Stmt::Simple(cmd) => self.analyze_const_command(cmd),
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            } if redirs.is_empty() => self.analyze_cond_stmt(*body),
            Stmt::Pipeline {
                stages,
                negated,
                timed: false,
                ..
            } if stages.len() == 1 => {
                let inner = self.analyze_cond_stmt(stages[0])?;
                Some(if *negated {
                    OsrCond::Not(Box::new(inner))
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
                Some(OsrCond::And(Box::new(a), Box::new(b)))
            }
            Stmt::List {
                first,
                op: ListOp::Or,
                second,
            } => {
                let a = self.analyze_cond_stmt(*first)?;
                let b = self.analyze_cond_stmt(*second)?;
                Some(OsrCond::Or(Box::new(a), Box::new(b)))
            }
            _ => None,
        }
    }

    pub(super) fn analyze_cond_expr(&mut self, id: CondId) -> Option<OsrCond> {
        let expr = &self.unit.cond(id)?.0;
        match expr {
            CondExpr::WordNonEmpty(w) => {
                let b = self.analyze_bytes_word(*w)?;
                Some(OsrCond::BytesNonEmpty(b))
            }
            CondExpr::Not(inner) => Some(OsrCond::Not(Box::new(self.analyze_cond_expr(*inner)?))),
            CondExpr::And(lhs, rhs) => {
                let a = self.analyze_cond_expr(*lhs)?;
                let b = self.analyze_cond_expr(*rhs)?;
                Some(OsrCond::And(Box::new(a), Box::new(b)))
            }
            CondExpr::Or(lhs, rhs) => {
                let a = self.analyze_cond_expr(*lhs)?;
                let b = self.analyze_cond_expr(*rhs)?;
                Some(OsrCond::Or(Box::new(a), Box::new(b)))
            }
            CondExpr::Unary { op, arg } => match op.as_bytes() {
                b"-n" => {
                    let b = self.analyze_bytes_word(*arg)?;
                    Some(OsrCond::BytesNonEmpty(b))
                }
                b"-z" => {
                    let b = self.analyze_bytes_word(*arg)?;
                    Some(OsrCond::BytesEmpty(b))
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
                    Some(OsrCond::IntCmp {
                        op: cmp,
                        lhs: l,
                        rhs: r,
                    })
                }
                b"==" | b"=" | b"!=" => {
                    let negated = op.as_bytes() == b"!=";
                    let l = self.analyze_bytes_word(*lhs)?;
                    if self.rhs_is_literal_equality(*rhs)
                        && !self.state.policy.glob_nocase
                        && let Some(r) = self.analyze_bytes_word(*rhs)
                    {
                        return Some(OsrCond::BytesEq {
                            lhs: l,
                            rhs: r,
                            negated,
                        });
                    }
                    let pat = extract_constant_pattern(self.unit, *rhs)?;
                    let raw = match &pat {
                        CompiledPattern::Glob(b) => b.clone(),
                        _ => return None,
                    };
                    if self.state.syntax.extended_glob
                        && (raw.as_bytes().windows(4).any(|w| w == b"(#b)")
                            || raw.as_bytes().windows(4).any(|w| w == b"(#m)"))
                    {
                        return None;
                    }
                    Some(OsrCond::PatternMatch {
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

    fn is_safe_const_divisor(&self, id: ArithId) -> bool {
        let Some((expr, _)) = self.unit.native_arith(id) else {
            return false;
        };
        let n = match expr {
            ArithExpr::Int(n) => *n,
            ArithExpr::Word(wid) => {
                let Some((word, _)) = self.unit.word(*wid) else {
                    return false;
                };
                let Some(lit) = extract_pure_literal(&word.parts) else {
                    return false;
                };
                let Some(parsed) = parse_decimal_i64(lit.as_bytes()) else {
                    return false;
                };
                parsed
            }
            _ => return false,
        };
        n != 0 && n != -1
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
            && !self.state.policy.glob_on_expansion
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

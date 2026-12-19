//! Expression and condition eligibility analysis for Whole-Function Tier-2 Forge JIT.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, BlockScopeKind, CondExpr, CondId,
    ListOp, ParamExpand, ParamOp, ParamTarget, SpecialParam, Stmt, StmtId, Subscript, WordId,
    WordPart,
};
use osh_mir::{CmpOp, CompiledPattern};
use osh_state::Value;

use crate::osr::analyze_helpers::{
    extract_constant_pattern, extract_pure_literal, has_no_param_mods, is_glob_meta_byte,
    parse_decimal_i64, unwrap_single_part, word_has_subscript_flags,
};
use crate::osr::func_analyze::FuncAnalyzer;
use crate::osr::func_plan::{FuncBytesExpr, FuncCond, FuncIntExpr};

impl FuncAnalyzer<'_> {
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
            ArithExpr::Word(wid) => self.check_arith_word(*wid),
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
            _ => None,
        }
    }

    fn check_arith_word(&mut self, wid: WordId) -> Option<()> {
        let word = &self.unit.word(wid)?.0;
        let part = unwrap_single_part(&word.parts)?;
        match part {
            WordPart::Literal { bytes, .. } => {
                parse_decimal_i64(bytes.as_bytes())?;
                Some(())
            }
            WordPart::Param(p) => self.check_arith_param(wid, p),
            _ => None,
        }
    }

    fn check_arith_param(&mut self, wid: WordId, p: &ParamExpand) -> Option<()> {
        if !p.zsh_flags.is_empty()
            || !p.modifiers.is_empty()
            || p.split_override.is_some()
            || p.glob_override.is_some()
            || p.rc_expand_override.is_some()
        {
            return None;
        }
        if p.exists_test {
            if !matches!(p.op, ParamOp::None) {
                return None;
            }
            return match (&p.target, &p.subscript) {
                (ParamTarget::Named(sym), Some(sub))
                    if matches!(self.runtime_value_kind(*sym), Some(Value::AssocArray(_))) =>
                {
                    let key = self.analyze_assoc_subscript_key(sub)?;
                    let assoc_slot = self.use_assoc_var(*sym, false)?;
                    self.has_assoc_get = true;
                    self.arith_word_assoc_exists
                        .insert(wid, (assoc_slot, *sym, key));
                    Some(())
                }
                (ParamTarget::Named(sym), None)
                    if matches!(self.runtime_value_kind(*sym), Some(Value::AssocArray(_))) =>
                {
                    let _ = self.use_assoc_var(*sym, false)?;
                    self.arith_word_always_one.insert(wid);
                    Some(())
                }
                (ParamTarget::Positional(n), None) if *n >= 1 => {
                    let _ = self.use_arg_count();
                    Some(())
                }
                _ => None,
            };
        }
        if p.subscript.is_some() {
            return None;
        }
        match (&p.target, &p.op) {
            (ParamTarget::Named(sym), ParamOp::None) => {
                self.use_int_var(*sym, true, false, false)?;
                Some(())
            }
            (ParamTarget::Named(sym), ParamOp::Length) => {
                self.use_bytes_var(*sym, true, false)?;
                self.has_bytes_len = true;
                Some(())
            }
            (ParamTarget::Positional(n), ParamOp::None) if *n >= 1 => {
                self.use_pos_int(*n)?;
                Some(())
            }
            (ParamTarget::Positional(n), ParamOp::Length) if *n >= 1 => {
                self.use_pos_bytes(*n)?;
                self.has_bytes_len = true;
                Some(())
            }
            (ParamTarget::Special(SpecialParam::ArgCount), ParamOp::None) => {
                let _ = self.use_arg_count();
                Some(())
            }
            (ParamTarget::Special(SpecialParam::Status), ParamOp::None) => Some(()),
            _ => None,
        }
    }

    pub(super) fn analyze_int_word(&mut self, wid: WordId) -> Option<FuncIntExpr> {
        let word = &self.unit.word(wid)?.0;
        self.analyze_int_parts(&word.parts)
    }

    pub(super) fn analyze_int_parts(&mut self, parts: &[WordPart]) -> Option<FuncIntExpr> {
        if let Some(lit) = extract_pure_literal(parts) {
            return Some(FuncIntExpr::Const(parse_decimal_i64(lit.as_bytes())?));
        }
        match unwrap_single_part(parts)? {
            WordPart::Arith(aid) => {
                self.check_arith(*aid)?;
                Some(FuncIntExpr::Arith(*aid))
            }
            WordPart::Param(p) => self.analyze_int_param(p),
            _ => None,
        }
    }

    fn analyze_int_param(&mut self, p: &ParamExpand) -> Option<FuncIntExpr> {
        if !p.zsh_flags.is_empty()
            || !p.modifiers.is_empty()
            || p.split_override.is_some()
            || p.glob_override.is_some()
            || p.rc_expand_override.is_some()
        {
            return None;
        }
        if p.exists_test {
            if !matches!(p.op, ParamOp::None) {
                return None;
            }
            if let (ParamTarget::Named(sym), Some(sub)) = (&p.target, &p.subscript)
                && matches!(self.runtime_value_kind(*sym), Some(Value::AssocArray(_)))
            {
                let key = self.analyze_assoc_subscript_key(sub)?;
                let assoc_slot = self.use_assoc_var(*sym, false)?;
                self.has_assoc_get = true;
                return Some(FuncIntExpr::AssocExists {
                    assoc_slot,
                    var_sym: *sym,
                    key: Box::new(key),
                });
            }
            if let (ParamTarget::Named(sym), None) = (&p.target, &p.subscript)
                && matches!(self.runtime_value_kind(*sym), Some(Value::AssocArray(_)))
            {
                let _ = self.use_assoc_var(*sym, false)?;
                return Some(FuncIntExpr::Const(1));
            }
            return None;
        }
        if p.subscript.is_some() {
            return None;
        }
        match (&p.target, &p.op) {
            (ParamTarget::Named(sym), ParamOp::None) => {
                let idx = self.use_int_var(*sym, true, false, false)?;
                Some(FuncIntExpr::Var(idx))
            }
            (ParamTarget::Named(sym), ParamOp::Length) => {
                let bidx = self.use_bytes_var(*sym, true, false)?;
                self.has_bytes_len = true;
                Some(FuncIntExpr::BytesLen(Box::new(FuncBytesExpr::Var(bidx))))
            }
            (ParamTarget::Positional(n), ParamOp::None) if *n >= 1 => {
                let idx = self.use_pos_int(*n)?;
                Some(FuncIntExpr::Var(idx))
            }
            (ParamTarget::Positional(n), ParamOp::Length) if *n >= 1 => {
                let bidx = self.use_pos_bytes(*n)?;
                self.has_bytes_len = true;
                Some(FuncIntExpr::BytesLen(Box::new(FuncBytesExpr::Var(bidx))))
            }
            (ParamTarget::Special(SpecialParam::ArgCount), ParamOp::None) => {
                Some(FuncIntExpr::Var(self.use_arg_count()))
            }
            (ParamTarget::Special(SpecialParam::Status), ParamOp::None) => {
                Some(FuncIntExpr::Status)
            }
            _ => None,
        }
    }

    pub(super) fn analyze_bytes_word(&mut self, wid: WordId) -> Option<FuncBytesExpr> {
        let word = &self.unit.word(wid)?.0;
        self.analyze_bytes_parts(&word.parts)
    }

    pub(super) fn analyze_bytes_parts(&mut self, parts: &[WordPart]) -> Option<FuncBytesExpr> {
        if parts.is_empty() {
            return Some(FuncBytesExpr::Literal(SmallBytes::empty()));
        }
        if let Some(lit) = extract_pure_literal(parts) {
            return Some(FuncBytesExpr::Literal(lit));
        }
        match unwrap_single_part(parts)? {
            WordPart::Param(p) => self.analyze_bytes_param(p),
            WordPart::Arith(aid) => {
                self.check_arith(*aid)?;
                Some(FuncBytesExpr::IntToStr(Box::new(FuncIntExpr::Arith(*aid))))
            }
            _ => None,
        }
    }

    fn analyze_bytes_param(&mut self, p: &ParamExpand) -> Option<FuncBytesExpr> {
        if !has_no_param_mods(p) {
            return None;
        }
        match (&p.target, &p.subscript, &p.op) {
            (ParamTarget::Named(sym), None, ParamOp::None) if self.is_int_sym(*sym) => {
                let idx = self.read_int_text(*sym)?;
                Some(FuncBytesExpr::IntToStr(Box::new(FuncIntExpr::Var(idx))))
            }
            (ParamTarget::Named(sym), None, ParamOp::None) => {
                let idx = self.use_bytes_var(*sym, true, false)?;
                Some(FuncBytesExpr::Var(idx))
            }
            (ParamTarget::Positional(n), None, ParamOp::None) if *n >= 1 => {
                let idx = self.use_pos_bytes(*n)?;
                Some(FuncBytesExpr::Var(idx))
            }
            (
                ParamTarget::Named(sym),
                None,
                ParamOp::Trim {
                    side,
                    longest,
                    pattern,
                },
            ) => {
                let pat = extract_constant_pattern(self.unit, *pattern)?;
                let src = self.use_bytes_var(*sym, true, false)?;
                Some(FuncBytesExpr::Trim {
                    src,
                    side: *side,
                    longest: *longest,
                    pattern: pat,
                })
            }
            (
                ParamTarget::Positional(n),
                None,
                ParamOp::Trim {
                    side,
                    longest,
                    pattern,
                },
            ) if *n >= 1 => {
                let pat = extract_constant_pattern(self.unit, *pattern)?;
                let src = self.use_pos_bytes(*n)?;
                Some(FuncBytesExpr::Trim {
                    src,
                    side: *side,
                    longest: *longest,
                    pattern: pat,
                })
            }
            (ParamTarget::Named(sym), Some(sub), ParamOp::None) => {
                self.analyze_subscript_read(*sym, sub)
            }
            _ => None,
        }
    }

    pub(super) fn analyze_assoc_key_word(&mut self, wid: WordId) -> Option<FuncBytesExpr> {
        let word = &self.unit.word(wid)?.0;
        if let Some(WordPart::Literal {
            bytes,
            quoted: false,
        }) = word.parts.first()
            && bytes.as_bytes().starts_with(b"(")
        {
            let raw = bytes.as_bytes();
            if raw == b"(e)" {
                return self.analyze_bytes_parts(&word.parts[1..]);
            }
            if let Some(rest) = raw.strip_prefix(b"(e)")
                && word.parts.len() == 1
            {
                return Some(FuncBytesExpr::Literal(SmallBytes::from_slice(rest)));
            }
            return None;
        }
        self.analyze_bytes_parts(&word.parts)
    }

    fn analyze_assoc_subscript_key(&mut self, sub: &Subscript) -> Option<FuncBytesExpr> {
        match sub {
            Subscript::Key(w) | Subscript::IndexOrKey { key: w, .. } => {
                self.analyze_assoc_key_word(*w)
            }
            Subscript::Index(aid) => match self.unit.native_arith(*aid)?.0 {
                ArithExpr::Var(ksym) => {
                    let bytes = self.state.interner.try_resolve(ksym)?;
                    Some(FuncBytesExpr::Literal(SmallBytes::from_slice(bytes)))
                }
                ArithExpr::Int(n) => Some(FuncBytesExpr::Literal(SmallBytes::from(n.to_string()))),
                _ => None,
            },
            _ => None,
        }
    }

    fn analyze_subscript_read(&mut self, sym: Symbol, sub: &Subscript) -> Option<FuncBytesExpr> {
        if self.is_local_sym(sym) {
            return None;
        }
        match self.runtime_value_kind(sym)? {
            Value::AssocArray(_) => {
                let key = self.analyze_assoc_subscript_key(sub)?;
                let assoc_slot = self.use_assoc_var(sym, false)?;
                self.has_assoc_get = true;
                Some(FuncBytesExpr::AssocGet {
                    assoc_slot,
                    var_sym: sym,
                    key: Box::new(key),
                })
            }
            Value::DenseArray(_) => {
                let index = match sub {
                    Subscript::Index(aid) | Subscript::IndexOrKey { arith: aid, .. } => {
                        self.check_arith(*aid)?;
                        FuncIntExpr::Arith(*aid)
                    }
                    Subscript::Key(w) => {
                        if word_has_subscript_flags(self.unit, *w) {
                            return None;
                        }
                        self.analyze_int_word(*w)?
                    }
                    _ => return None,
                };
                let arr_slot = self.use_array_var(sym)?;
                self.has_array_index_get = true;
                Some(FuncBytesExpr::ArrayGet {
                    arr_slot,
                    index: Box::new(index),
                })
            }
            _ => None,
        }
    }

    pub(super) fn analyze_cond_stmt(&mut self, stmt_id: StmtId) -> Option<FuncCond> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                Some(FuncCond::Arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } if redirs.is_empty() => self.analyze_cond_expr(*expr),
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
                    FuncCond::Not(Box::new(inner))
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
                Some(FuncCond::And(Box::new(a), Box::new(b)))
            }
            Stmt::List {
                first,
                op: ListOp::Or,
                second,
            } => {
                let a = self.analyze_cond_stmt(*first)?;
                let b = self.analyze_cond_stmt(*second)?;
                Some(FuncCond::Or(Box::new(a), Box::new(b)))
            }
            Stmt::Simple(cmd)
                if cmd.assigns.is_empty() && cmd.redirs.is_empty() && cmd.args.len() == 1 =>
            {
                let first = extract_pure_literal(&self.unit.word(cmd.args[0])?.0.parts)?;
                match first.as_bytes() {
                    b":" => {
                        self.mark_builtin_checked(b":");
                        Some(FuncCond::Const(true))
                    }
                    b"true" => {
                        self.mark_builtin_checked(b"true");
                        Some(FuncCond::Const(true))
                    }
                    b"false" => {
                        self.mark_builtin_checked(b"false");
                        Some(FuncCond::Const(false))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn analyze_cond_expr(&mut self, id: CondId) -> Option<FuncCond> {
        let expr = &self.unit.cond(id)?.0;
        match expr {
            CondExpr::WordNonEmpty(w) => {
                let b = self.analyze_bytes_word(*w)?;
                Some(FuncCond::BytesNonEmpty(b))
            }
            CondExpr::Not(inner) => Some(FuncCond::Not(Box::new(self.analyze_cond_expr(*inner)?))),
            CondExpr::And(lhs, rhs) => {
                let a = self.analyze_cond_expr(*lhs)?;
                let b = self.analyze_cond_expr(*rhs)?;
                Some(FuncCond::And(Box::new(a), Box::new(b)))
            }
            CondExpr::Or(lhs, rhs) => {
                let a = self.analyze_cond_expr(*lhs)?;
                let b = self.analyze_cond_expr(*rhs)?;
                Some(FuncCond::Or(Box::new(a), Box::new(b)))
            }
            CondExpr::Unary { op, arg } => match op.as_bytes() {
                b"-n" => Some(FuncCond::BytesNonEmpty(self.analyze_bytes_word(*arg)?)),
                b"-z" => Some(FuncCond::BytesEmpty(self.analyze_bytes_word(*arg)?)),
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
                    Some(FuncCond::IntCmp {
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
                        return Some(FuncCond::BytesEq {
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
                    Some(FuncCond::PatternMatch {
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

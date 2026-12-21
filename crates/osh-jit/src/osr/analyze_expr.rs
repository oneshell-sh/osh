//! Expression eligibility for native loops and functions.

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ParamExpand, ParamOp, ParamTarget, SpecialParam,
    Subscript, WordId, WordPart, is_glob_meta_byte, literal_text,
};
use osh_state::Value;

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{
    extract_constant_pattern, has_no_param_mods_in, has_no_value_mods_in, is_plain_named_param,
    parse_decimal_i64, unwrap_single_part, word_has_subscript_flags,
};
use crate::osr::expanded_text::element_index;
use crate::osr::plan::{BytesExpr, IntExpr, MAX_SCRATCH};

/// Upper bound on concatenated word parts in one expression.
const MAX_CONCAT_PARTS: usize = 8;

impl Analyzer<'_> {
    pub(super) fn check_arith(&mut self, id: ArithId) -> Option<()> {
        if let Some(fixed) = self.unit.expanded_arith_for(id) {
            self.check_expanded_text(fixed)?;
            return self.check_arith(fixed);
        }
        match self.unit.native_arith(id)?.0 {
            ArithExpr::Int(_) => Some(()),
            ArithExpr::Var(sym) => self.use_int_var(sym, true, false, false).map(|_| ()),
            ArithExpr::Word(wid) => self.check_arith_word(wid),
            ArithExpr::Unary { expr, .. } => self.check_arith(expr),
            ArithExpr::Binary { op, lhs, rhs } => {
                if !is_supported_bin_op(op) {
                    return None;
                }
                if matches!(op, ArithBinOp::Div | ArithBinOp::Rem) {
                    self.note_divisor(rhs);
                }
                self.check_arith(lhs)?;
                self.check_arith(rhs)
            }
            ArithExpr::Assign {
                op,
                target,
                index: None,
                value,
            } => {
                if !is_supported_assign_op(op) {
                    return None;
                }
                if matches!(op, ArithAssignOp::DivAssign | ArithAssignOp::RemAssign) {
                    self.note_divisor(value);
                }
                self.check_arith(value)?;
                self.use_arith_target(id, target, !matches!(op, ArithAssignOp::Assign))
            }
            ArithExpr::PreInc { var, index: None }
            | ArithExpr::PreDec { var, index: None }
            | ArithExpr::PostInc { var, index: None }
            | ArithExpr::PostDec { var, index: None } => self.use_arith_target(id, var, true),
            ArithExpr::Comma { lhs, rhs } => {
                self.check_arith(lhs)?;
                self.check_arith(rhs)
            }
            _ => self.check_arith_element(id),
        }
    }

    /// Records that the arithmetic node `id` writes the variable `sym`.
    fn use_arith_target(&mut self, id: ArithId, sym: Symbol, is_read: bool) -> Option<()> {
        let format = self.unit.arith_format(id);
        if format.is_some_and(|f| f.output.is_some()) {
            return None;
        }
        let idx = self.use_int_var(sym, is_read, true, false)?;
        self.footprint.int_vars[idx].uses.literal_base |= format.is_some();
        Some(())
    }

    fn check_arith_word(&mut self, wid: WordId) -> Option<()> {
        let word = &self.unit.word(wid)?.0;
        if let Some(WordPart::Param(p)) = unwrap_single_part(&word.parts)
            && element_index(p).is_some()
            && !p.exists_test
        {
            return self.check_element_expansion(p);
        }
        match unwrap_single_part(&word.parts)? {
            WordPart::Param(p)
                if p.exists_test && matches!(p.target, ParamTarget::Positional(1..)) =>
            {
                let allow_bare = self.state.core.options.array_base() == ArrayBase::OneBased;
                let is_plain = has_no_value_mods_in(p, allow_bare) && matches!(p.op, ParamOp::None);
                return (is_plain && p.subscript.is_none())
                    .then(|| self.use_arg_count())?
                    .map(|_| ());
            }
            WordPart::Arith(inner) => return self.check_arith(*inner),
            _ => {}
        }
        // The lowering finds everything again from the word, except what `${+name}` tests.
        match self.analyze_int_word(wid)? {
            IntExpr::AssocExists {
                assoc_slot,
                var_sym,
                key,
            } => {
                let element = (assoc_slot, var_sym, *key);
                self.exists.elements.insert(wid, element);
            }
            IntExpr::Const(_) if literal_text(&word.parts).is_none() => {
                self.exists.always.insert(wid);
            }
            _ => {}
        }
        Some(())
    }

    pub(super) fn analyze_int_word(&mut self, wid: WordId) -> Option<IntExpr> {
        self.analyze_int_parts(&self.unit.word(wid)?.0.parts)
    }

    pub(super) fn analyze_int_parts(&mut self, parts: &[WordPart]) -> Option<IntExpr> {
        if let Some(lit) = literal_text(parts) {
            return Some(IntExpr::Const(parse_decimal_i64(lit.as_bytes())?));
        }
        match unwrap_single_part(parts)? {
            WordPart::Arith(id) => {
                self.check_arith(*id)?;
                Some(IntExpr::Arith(*id))
            }
            WordPart::Param(p) => self.analyze_int_param(p),
            _ => None,
        }
    }

    /// Returns `true` for a plain parameter that is already known to hold an integer.
    pub(super) fn is_int_param(&self, p: &ParamExpand) -> bool {
        matches!(p.target, ParamTarget::Named(sym) if self.is_int_sym(sym))
            && is_plain_named_param(p)
    }

    fn analyze_int_param(&mut self, p: &ParamExpand) -> Option<IntExpr> {
        let allow_bare = self.state.core.options.array_base() == ArrayBase::OneBased;
        if !has_no_value_mods_in(p, allow_bare) {
            return None;
        }
        if p.exists_test {
            return self.analyze_exists_test(p);
        }
        if p.subscript.is_some() {
            return None;
        }
        match (&p.target, &p.op) {
            (ParamTarget::Named(sym), ParamOp::None) => {
                self.use_int_var(*sym, true, false, false).map(IntExpr::Var)
            }
            (ParamTarget::Positional(n), ParamOp::None) => self.use_pos_int(*n).map(IntExpr::Var),
            (ParamTarget::Special(SpecialParam::ArgCount), ParamOp::None) => {
                self.use_arg_count().map(IntExpr::Var)
            }
            (ParamTarget::Special(SpecialParam::Status), ParamOp::None) if self.is_function() => {
                Some(IntExpr::Status)
            }
            (_, ParamOp::Length) => {
                let var = self.use_bytes_target(&p.target)?;
                self.footprint.has_bytes_len = true;
                Some(IntExpr::BytesLen(Box::new(BytesExpr::Var(var))))
            }
            _ => None,
        }
    }

    /// Analyzes `${+m}`, `${+m[key]}`, or `${+n}`.
    fn analyze_exists_test(&mut self, p: &ParamExpand) -> Option<IntExpr> {
        if !matches!(p.op, ParamOp::None) || !self.is_function() {
            return None;
        }
        let ParamTarget::Named(sym) = p.target else {
            return None;
        };
        if !matches!(self.runtime_value_kind(sym), Some(Value::AssocArray(_))) {
            return None;
        }
        let Some(sub) = &p.subscript else {
            self.use_assoc_var(sym, false)?;
            return Some(IntExpr::Const(1));
        };
        let key = self.analyze_assoc_key(sub)?;
        let assoc_slot = self.use_assoc_var(sym, false)?;
        self.footprint.has_assoc_get = true;
        Some(IntExpr::AssocExists {
            assoc_slot,
            var_sym: sym,
            key: Box::new(key),
        })
    }

    fn use_bytes_target(&mut self, target: &ParamTarget) -> Option<usize> {
        match *target {
            ParamTarget::Named(sym) => self.use_bytes_var(sym, true, false),
            ParamTarget::Positional(n) => self.use_pos_bytes(n),
            _ => None,
        }
    }

    pub(super) fn analyze_bytes_word(&mut self, wid: WordId) -> Option<BytesExpr> {
        self.analyze_bytes_parts(&self.unit.word(wid)?.0.parts)
    }

    pub(super) fn analyze_bytes_parts(&mut self, parts: &[WordPart]) -> Option<BytesExpr> {
        if parts.is_empty() {
            return Some(BytesExpr::Literal(SmallBytes::empty()));
        }
        if let Some(lit) = literal_text(parts) {
            return Some(BytesExpr::Literal(lit));
        }
        self.analyze_bytes_part(unwrap_single_part(parts)?)
    }

    fn analyze_bytes_part(&mut self, part: &WordPart) -> Option<BytesExpr> {
        match part {
            WordPart::Param(p) => self.analyze_bytes_param(p),
            WordPart::Arith(id) => {
                self.check_arith(*id)?;
                Some(BytesExpr::IntToStr(Box::new(IntExpr::Arith(*id))))
            }
            _ => None,
        }
    }

    fn analyze_bytes_param(&mut self, p: &ParamExpand) -> Option<BytesExpr> {
        let allow_bare = self.state.core.options.array_base() == ArrayBase::OneBased;
        if !has_no_param_mods_in(p, allow_bare) {
            return None;
        }
        match (&p.subscript, &p.op) {
            (None, ParamOp::None) if self.is_int_param(p) => {
                let ParamTarget::Named(sym) = p.target else {
                    return None;
                };
                let idx = self.read_int_text(sym)?;
                Some(BytesExpr::IntToStr(Box::new(IntExpr::Var(idx))))
            }
            (None, ParamOp::Length) => {
                Some(BytesExpr::IntToStr(Box::new(self.analyze_int_param(p)?)))
            }
            (None, ParamOp::None) if matches!(p.target, ParamTarget::Special(_)) => {
                Some(BytesExpr::IntToStr(Box::new(self.analyze_int_param(p)?)))
            }
            (None, ParamOp::None) => self.use_bytes_target(&p.target).map(BytesExpr::Var),
            (
                None,
                ParamOp::Trim {
                    side,
                    longest,
                    pattern,
                },
            ) => {
                let pattern = extract_constant_pattern(self.unit, *pattern)?;
                Some(BytesExpr::Trim {
                    src: self.use_bytes_target(&p.target)?,
                    side: *side,
                    longest: *longest,
                    pattern,
                })
            }
            (Some(sub), ParamOp::None) => {
                let ParamTarget::Named(sym) = p.target else {
                    return None;
                };
                self.analyze_subscript_read(sym, sub)
            }
            _ => None,
        }
    }

    /// Analyzes an assignment-context word (scalar RHS or associative key/value), where no
    /// field splitting, globbing, or brace expansion applies, so literals, scalar parameters,
    /// integer variables, and `$((...))` may be concatenated left to right.
    pub(super) fn analyze_assign_bytes_word(&mut self, wid: WordId) -> Option<BytesExpr> {
        if let Some(expr) = self.analyze_bytes_word(wid) {
            return Some(expr);
        }
        let unit = self.unit;
        let mut out = Vec::new();
        self.collect_assign_parts(&unit.word(wid)?.0.parts, false, &mut out)?;
        match out.len() {
            0 => Some(BytesExpr::Literal(SmallBytes::empty())),
            1 => out.pop(),
            2..=MAX_CONCAT_PARTS => Some(BytesExpr::Concat(out)),
            _ => None,
        }
        .filter(|expr| expr.scratch_uses() <= MAX_SCRATCH)
    }

    fn collect_assign_parts(
        &mut self,
        parts: &[WordPart],
        in_dquote: bool,
        out: &mut Vec<BytesExpr>,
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
                    BytesExpr::Literal(bytes.clone())
                }
                WordPart::DoubleQuoted(inner) => {
                    self.collect_assign_parts(inner, true, out)?;
                    continue;
                }
                part => self.analyze_bytes_part(part)?,
            };
            out.push(expr);
        }
        Some(())
    }

    /// Analyzes the text of an associative array key, which may have the Zsh flag `(e)`.
    pub(super) fn analyze_assoc_key_word(&mut self, wid: WordId) -> Option<BytesExpr> {
        let parts = &self.unit.word(wid)?.0.parts;
        if !word_has_subscript_flags(self.unit, wid) {
            return self.analyze_assign_bytes_word(wid);
        }
        let Some(WordPart::Literal { bytes, .. }) = parts.first() else {
            return None;
        };
        if self.unit.dialect == DialectId::Bash {
            return None;
        }
        let rest = bytes.as_bytes().strip_prefix(b"(e)")?;
        if rest.is_empty() {
            self.analyze_bytes_parts(&parts[1..])
        } else if parts.len() == 1 {
            Some(BytesExpr::Literal(SmallBytes::from_slice(rest)))
        } else {
            None
        }
    }

    fn analyze_assoc_key(&mut self, sub: &Subscript) -> Option<BytesExpr> {
        match sub {
            Subscript::Key(w) | Subscript::IndexOrKey { key: w, .. } => {
                self.analyze_assoc_key_word(*w)
            }
            Subscript::Index(id) => match self.unit.native_arith(*id)?.0 {
                ArithExpr::Var(name) => {
                    let bytes = self.state.core.interner.try_resolve(name)?;
                    Some(BytesExpr::Literal(SmallBytes::from_slice(bytes)))
                }
                ArithExpr::Int(n) => Some(BytesExpr::Literal(SmallBytes::from(n.to_string()))),
                _ => None,
            },
            _ => None,
        }
    }

    fn analyze_subscript_read(&mut self, sym: Symbol, sub: &Subscript) -> Option<BytesExpr> {
        if self.is_local_sym(sym) {
            return None;
        }
        match self.runtime_value_kind(sym)? {
            Value::AssocArray(_) => {
                let key = self.analyze_assoc_key(sub)?;
                let assoc_slot = self.use_assoc_var(sym, false)?;
                self.footprint.has_assoc_get = true;
                Some(BytesExpr::AssocGet {
                    assoc_slot,
                    var_sym: sym,
                    key: Box::new(key),
                })
            }
            kind @ (Value::DenseArray(_) | Value::SparseArray(_)) => {
                let is_sparse = matches!(kind, Value::SparseArray(_));
                let index = match sub {
                    Subscript::Index(id) | Subscript::IndexOrKey { arith: id, .. } => {
                        self.check_arith(*id)?;
                        IntExpr::Arith(*id)
                    }
                    Subscript::Key(w) if !word_has_subscript_flags(self.unit, *w) => {
                        self.analyze_int_word(*w)?
                    }
                    _ => return None,
                };
                let arr_slot = self.use_array_var(sym, false)?;
                self.footprint.has_array_index_get = true;
                if is_sparse && self.state.core.options.array_base() != ArrayBase::OneBased {
                    self.footprint.has_fallible_arith = true;
                }
                Some(BytesExpr::ArrayGet {
                    arr_slot,
                    index: Box::new(index),
                })
            }
            _ => None,
        }
    }

    /// Division deoptimizes on a zero divisor and on `i64::MIN / -1`.
    fn note_divisor(&mut self, id: ArithId) {
        let constant = match self.unit.native_arith(id).map(|(expr, _)| expr) {
            Some(ArithExpr::Int(n)) => Some(*n),
            Some(ArithExpr::Word(wid)) => self
                .unit
                .word(*wid)
                .and_then(|(word, _)| literal_text(&word.parts))
                .and_then(|lit| parse_decimal_i64(lit.as_bytes())),
            _ => None,
        };
        self.footprint.has_fallible_arith |= constant.is_none_or(|n| n == 0 || n == -1);
    }
}

const fn is_supported_bin_op(op: ArithBinOp) -> bool {
    matches!(
        op,
        ArithBinOp::Add
            | ArithBinOp::Sub
            | ArithBinOp::Mul
            | ArithBinOp::Div
            | ArithBinOp::Rem
            | ArithBinOp::BitAnd
            | ArithBinOp::BitOr
            | ArithBinOp::BitXor
            | ArithBinOp::Shl
            | ArithBinOp::Shr
            | ArithBinOp::Eq
            | ArithBinOp::Ne
            | ArithBinOp::Lt
            | ArithBinOp::Le
            | ArithBinOp::Gt
            | ArithBinOp::Ge
            | ArithBinOp::LogAnd
            | ArithBinOp::LogOr
    )
}

pub(super) const fn is_supported_assign_op(op: ArithAssignOp) -> bool {
    matches!(
        op,
        ArithAssignOp::Assign
            | ArithAssignOp::AddAssign
            | ArithAssignOp::SubAssign
            | ArithAssignOp::MulAssign
            | ArithAssignOp::DivAssign
            | ArithAssignOp::RemAssign
            | ArithAssignOp::BitAndAssign
            | ArithAssignOp::BitOrAssign
            | ArithAssignOp::BitXorAssign
            | ArithAssignOp::ShlAssign
            | ArithAssignOp::ShrAssign
    )
}

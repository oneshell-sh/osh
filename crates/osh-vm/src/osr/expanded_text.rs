//! Decides when arithmetic containing `$x` can run natively although the shell expands the text
//! first and parses the result: `$(( $i + 1 ))` in Bash and `a[$i+1]=x` in both dialects.
//!
//! Expansions must yield canonical decimal text, which the OSR entry guard, native writes, and
//! [`osh_mir::MirInst::ArrayGetInt`] ensure. This module rejects the shapes where even such text
//! parses or evaluates differently from a variable read.

use osh_hir::{
    ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, HirUnit, ParamExpand, ParamOp, ParamTarget,
    Subscript, WordId, WordPart,
};

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{has_no_param_mods, unwrap_single_part};
use crate::osr::func_analyze::FuncAnalyzer;

#[derive(Default)]
struct Expansions<'a> {
    params: Vec<&'a ParamExpand>,
    nested_write: bool,
}

/// Returns the scalar `$x` and `$1` reads in `id`, or `None` when the text must be expanded first.
fn plain_expansions(unit: &HirUnit, id: ArithId) -> Option<Vec<&ParamExpand>> {
    let mut found = Expansions::default();
    collect(unit, id, true, &mut found)?;
    // `i++ + $i` expands `$i` before the increment. A write at the root happens last anyway.
    (!found.nested_write || found.params.is_empty()).then_some(found.params)
}

fn collect<'a>(unit: &'a HirUnit, id: ArithId, root: bool, out: &mut Expansions<'a>) -> Option<()> {
    match &unit.native_arith(id)?.0 {
        ArithExpr::Int(_) | ArithExpr::Var(_) => Some(()),
        ArithExpr::Word(wid) => {
            let WordPart::Param(p) = unwrap_single_part(&unit.word(*wid)?.0.parts)? else {
                return None;
            };
            if !has_no_param_mods(p)
                || !matches!(p.target, ParamTarget::Named(_) | ParamTarget::Positional(_))
            {
                return None;
            }
            if let Some(index) = element_index(p) {
                let mut inner = Expansions::default();
                collect(unit, index, false, &mut inner)?;
                if inner.nested_write {
                    return None;
                }
                out.params.extend(inner.params);
            } else if p.subscript.is_some() || !matches!(p.op, ParamOp::None | ParamOp::Length) {
                return None;
            }
            out.params.push(p);
            Some(())
        }
        ArithExpr::Unary { op, expr } => {
            if matches!(op, ArithUnaryOp::Neg) && starts_with_expansion(unit, *expr) {
                return None;
            }
            collect(unit, *expr, false, out)
        }
        ArithExpr::Binary { op, lhs, rhs } => {
            // A negative value after `-` would read as `--`.
            if matches!(op, ArithBinOp::Sub) && starts_with_expansion(unit, *rhs) {
                return None;
            }
            collect(unit, *lhs, false, out)?;
            let before = out.params.len();
            collect(unit, *rhs, false, out)?;
            // The shell expands `0 && ${a[i]}` even though native code skips the element check.
            let skippable = matches!(op, ArithBinOp::LogAnd | ArithBinOp::LogOr);
            let reads_element = out.params[before..].iter().any(|p| p.subscript.is_some());
            (!(skippable && reads_element)).then_some(())
        }
        ArithExpr::Subscript { index, .. } => collect(unit, *index, false, out),
        ArithExpr::Comma { lhs, rhs } => {
            collect(unit, *lhs, false, out)?;
            collect(unit, *rhs, false, out)
        }
        ArithExpr::Assign { index, value, .. } => {
            out.nested_write |= !root;
            if let Some(index) = index {
                collect(unit, *index, false, out)?;
            }
            collect(unit, *value, false, out)
        }
        ArithExpr::PreInc { index, .. }
        | ArithExpr::PreDec { index, .. }
        | ArithExpr::PostInc { index, .. }
        | ArithExpr::PostDec { index, .. } => {
            out.nested_write |= !root;
            index.map_or(Some(()), |index| collect(unit, index, false, out))
        }
        _ => None,
    }
}

/// Returns the arithmetic index of a plain `${a[index]}` read.
pub(super) fn element_index(p: &ParamExpand) -> Option<ArithId> {
    match (&p.subscript, &p.op) {
        (Some(Subscript::Index(id) | Subscript::IndexOrKey { arith: id, .. }), ParamOp::None) => {
            Some(*id)
        }
        _ => None,
    }
}

/// Returns the arithmetic index of a word that is exactly `${a[index]}`.
pub(super) fn word_element_index(unit: &HirUnit, wid: WordId) -> Option<ArithId> {
    match unwrap_single_part(&unit.word(wid)?.0.parts)? {
        WordPart::Param(p) => element_index(p),
        _ => None,
    }
}

/// Returns `true` when the source text of `id` starts with an expansion such as `$x`.
fn starts_with_expansion(unit: &HirUnit, id: ArithId) -> bool {
    match unit.native_arith(id).map(|(expr, _)| expr) {
        Some(ArithExpr::Word(_)) => true,
        Some(ArithExpr::Binary { lhs, .. }) => starts_with_expansion(unit, *lhs),
        _ => false,
    }
}

impl Analyzer<'_> {
    /// Requires each `$x` in expand-first arithmetic `id` to hold canonical decimal text.
    pub(super) fn check_expanded_text(&mut self, id: ArithId) -> Option<()> {
        for p in plain_expansions(self.unit, id)? {
            if p.subscript.is_some() || !matches!(p.op, ParamOp::None) {
                continue;
            }
            let ParamTarget::Named(sym) = p.target else {
                return None;
            };
            self.read_int_text(sym)?;
        }
        Some(())
    }
}

impl FuncAnalyzer<'_> {
    /// Requires each `$x` and `$1` in expand-first arithmetic `id` to hold canonical decimal text.
    pub(super) fn check_expanded_text(&mut self, id: ArithId) -> Option<()> {
        for p in plain_expansions(self.unit, id)? {
            if p.subscript.is_some() || !matches!(p.op, ParamOp::None) {
                continue;
            }
            match p.target {
                ParamTarget::Named(sym) => {
                    self.read_int_text(sym)?;
                }
                ParamTarget::Positional(n) if n >= 1 => {
                    let idx = self.use_pos_int(n)?;
                    self.note_text_read(idx);
                }
                _ => return None,
            }
        }
        Some(())
    }
}

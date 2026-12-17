//! Word/pattern extraction and variable-type hint pre-scanning helpers for OSR analysis.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{
    ArithExpr, ArithId, AssignRhs, AssignTarget, CharClassItem, CondExpr, CondId, GlobPart,
    HirUnit, LoopStmt, ParamExpand, ParamOp, ParamTarget, Stmt, StmtId, Subscript, WordId,
    WordPart,
};
use osh_mir::CompiledPattern;
use rustc_hash::FxHashSet;

use crate::osr::plan::OsrStmt;

pub(super) fn flatten_seq(stmt: OsrStmt, out: &mut Vec<OsrStmt>) {
    match stmt {
        OsrStmt::Empty => {}
        OsrStmt::Seq(items) => out.extend(items),
        other => out.push(other),
    }
}

pub(super) fn is_flow_count_one(unit: &HirUnit, opt: Option<WordId>) -> bool {
    let Some(wid) = opt else {
        return true;
    };
    let Some((word, _)) = unit.word(wid) else {
        return false;
    };
    let Some(lit) = extract_pure_literal(&word.parts) else {
        return false;
    };
    parse_decimal_i64(lit.as_bytes()) == Some(1)
}

pub(super) fn unwrap_single_part(parts: &[WordPart]) -> Option<&WordPart> {
    if parts.len() != 1 {
        return None;
    }
    match &parts[0] {
        WordPart::DoubleQuoted(inner) if inner.len() == 1 => Some(&inner[0]),
        other => Some(other),
    }
}

pub(super) fn has_no_param_mods(p: &ParamExpand) -> bool {
    p.zsh_flags.is_empty()
        && p.modifiers.is_empty()
        && !p.exists_test
        && p.split_override.is_none()
        && p.glob_override.is_none()
        && p.rc_expand_override.is_none()
}

pub(super) fn is_plain_named_param(p: &ParamExpand) -> bool {
    matches!(p.target, ParamTarget::Named(_))
        && p.subscript.is_none()
        && matches!(p.op, ParamOp::None)
        && has_no_param_mods(p)
}

pub(super) fn extract_pure_literal(parts: &[WordPart]) -> Option<SmallBytes> {
    if parts.is_empty() {
        return Some(SmallBytes::empty());
    }
    if parts.len() == 1 {
        match &parts[0] {
            WordPart::Literal { bytes, .. } => return Some(bytes.clone()),
            WordPart::DoubleQuoted(inner) if inner.is_empty() => return Some(SmallBytes::empty()),
            WordPart::DoubleQuoted(inner) if inner.len() == 1 => {
                if let WordPart::Literal { bytes, .. } = &inner[0] {
                    return Some(bytes.clone());
                }
            }
            _ => {}
        }
    }
    let mut buf = Vec::new();
    for part in parts {
        match part {
            WordPart::Literal { bytes, .. } => buf.extend_from_slice(bytes.as_bytes()),
            WordPart::DoubleQuoted(inner) => {
                for sub in inner {
                    let WordPart::Literal { bytes, .. } = sub else {
                        return None;
                    };
                    buf.extend_from_slice(bytes.as_bytes());
                }
            }
            _ => return None,
        }
    }
    Some(SmallBytes::from(buf))
}

pub(super) fn parse_decimal_i64(bytes: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(bytes).ok()?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<i64>().ok()
}

pub(super) fn word_has_subscript_flags(unit: &HirUnit, wid: WordId) -> bool {
    let Some((word, _)) = unit.word(wid) else {
        return true;
    };
    matches!(
        word.parts.first(),
        Some(WordPart::Literal { bytes, quoted: false }) if bytes.as_bytes().starts_with(b"(")
    )
}

pub(super) fn extract_constant_pattern(unit: &HirUnit, word_id: WordId) -> Option<CompiledPattern> {
    let word = &unit.word(word_id)?.0;
    let mut raw = Vec::new();
    for part in &word.parts {
        match part {
            WordPart::Literal { bytes, quoted } => {
                if *quoted {
                    escape_glob_meta(bytes.as_bytes(), &mut raw);
                } else {
                    raw.extend_from_slice(bytes.as_bytes());
                }
            }
            WordPart::DoubleQuoted(inner) => {
                for sub in inner {
                    let WordPart::Literal { bytes, .. } = sub else {
                        return None;
                    };
                    escape_glob_meta(bytes.as_bytes(), &mut raw);
                }
            }
            WordPart::Glob(GlobPart::Star) => raw.push(b'*'),
            WordPart::Glob(GlobPart::Question) => raw.push(b'?'),
            WordPart::Glob(GlobPart::CharClass { negated, items }) => {
                raw.push(b'[');
                if *negated {
                    raw.push(b'!');
                }
                for item in items {
                    match item {
                        CharClassItem::Byte(b) => raw.push(*b),
                        CharClassItem::Range(lo, hi) => {
                            raw.push(*lo);
                            raw.push(b'-');
                            raw.push(*hi);
                        }
                        CharClassItem::Named(name) => {
                            raw.extend_from_slice(b"[:");
                            raw.extend_from_slice(name.as_bytes());
                            raw.extend_from_slice(b":]");
                        }
                    }
                }
                raw.push(b']');
            }
            _ => return None,
        }
    }
    Some(CompiledPattern::Glob(SmallBytes::from(raw)))
}

pub(super) const fn is_glob_meta_byte(b: u8) -> bool {
    matches!(
        b,
        b'*' | b'?' | b'[' | b']' | b'\\' | b'(' | b')' | b'|' | b'^' | b'~' | b'#' | b'<' | b'>'
    )
}

fn escape_glob_meta(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if is_glob_meta_byte(b) {
            out.push(b'\\');
        }
        out.push(b);
    }
}

/// Pre-scans `stmt_id` to collect symbols forced to integer vs byte-string representation
/// so `a=$b` and `a=123` resolve cleanly independent of statement ordering.
pub(super) fn prescan_var_hints(
    unit: &HirUnit,
    stmt_id: StmtId,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return;
    };
    match stmt {
        Stmt::Loop(lp) => match lp {
            LoopStmt::While { cond, body, .. } | LoopStmt::Until { cond, body, .. } => {
                prescan_var_hints(unit, *cond, forced_int, forced_bytes);
                prescan_var_hints(unit, *body, forced_int, forced_bytes);
            }
            LoopStmt::CFor {
                cond, step, body, ..
            } => {
                if let Some(c) = cond {
                    prescan_arith(unit, *c, forced_int, forced_bytes);
                }
                if let Some(s) = step {
                    prescan_arith(unit, *s, forced_int, forced_bytes);
                }
                prescan_var_hints(unit, *body, forced_int, forced_bytes);
            }
            LoopStmt::Repeat { body, .. } => {
                prescan_var_hints(unit, *body, forced_int, forced_bytes);
            }
            LoopStmt::ForIn { var, body, .. } => {
                forced_bytes.insert(*var);
                prescan_var_hints(unit, *body, forced_int, forced_bytes);
            }
            LoopStmt::Select { .. } => {}
        },
        Stmt::List { first, second, .. } => {
            prescan_var_hints(unit, *first, forced_int, forced_bytes);
            prescan_var_hints(unit, *second, forced_int, forced_bytes);
        }
        Stmt::Block { body, .. } => prescan_var_hints(unit, *body, forced_int, forced_bytes),
        Stmt::Pipeline { stages, .. } => {
            for &s in stages {
                prescan_var_hints(unit, s, forced_int, forced_bytes);
            }
        }
        Stmt::If {
            branches,
            else_body,
            ..
        } => {
            for &(c, b) in branches {
                prescan_var_hints(unit, c, forced_int, forced_bytes);
                prescan_var_hints(unit, b, forced_int, forced_bytes);
            }
            if let Some(eb) = else_body {
                prescan_var_hints(unit, *eb, forced_int, forced_bytes);
            }
        }
        Stmt::ArithCmd { expr, .. } => prescan_arith(unit, *expr, forced_int, forced_bytes),
        Stmt::CondCmd { expr, .. } => prescan_cond(unit, *expr, forced_int, forced_bytes),
        Stmt::Simple(cmd) => {
            for assign in &cmd.assigns {
                if let AssignRhs::Scalar(wid) = assign.rhs
                    && let Some((w, _)) = unit.word(wid)
                    && let Some(part) = unwrap_single_part(&w.parts)
                {
                    match part {
                        WordPart::Arith(aid) => {
                            prescan_arith(unit, *aid, forced_int, forced_bytes);
                            if let AssignTarget::Var(sym) = assign.target {
                                forced_int.insert(sym);
                            }
                        }
                        WordPart::Param(p) => {
                            if let ParamTarget::Named(src) = p.target {
                                match p.op {
                                    ParamOp::Length => {
                                        forced_bytes.insert(src);
                                        if let AssignTarget::Var(sym) = assign.target {
                                            forced_int.insert(sym);
                                        }
                                    }
                                    ParamOp::Trim { .. } => {
                                        forced_bytes.insert(src);
                                        if let AssignTarget::Var(sym) = assign.target {
                                            forced_bytes.insert(sym);
                                        }
                                    }
                                    ParamOp::None if p.subscript.is_some() => {
                                        if let AssignTarget::Var(sym) = assign.target {
                                            forced_bytes.insert(sym);
                                        }
                                        if let Some(Subscript::Index(aid)) = p.subscript {
                                            prescan_arith(unit, aid, forced_int, forced_bytes);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
}

fn prescan_arith(
    unit: &HirUnit,
    id: ArithId,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    let Some((expr, _)) = unit.arith(id) else {
        return;
    };
    match expr {
        ArithExpr::Var(sym) => {
            forced_int.insert(*sym);
        }
        ArithExpr::Word(wid) => {
            if let Some((w, _)) = unit.word(*wid)
                && let Some(WordPart::Param(p)) = unwrap_single_part(&w.parts)
                && p.subscript.is_none()
                && let ParamTarget::Named(sym) = p.target
            {
                match p.op {
                    ParamOp::None => {
                        forced_int.insert(sym);
                    }
                    ParamOp::Length => {
                        forced_bytes.insert(sym);
                    }
                    _ => {}
                }
            }
        }
        ArithExpr::Unary { expr, .. } => prescan_arith(unit, *expr, forced_int, forced_bytes),
        ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
            prescan_arith(unit, *lhs, forced_int, forced_bytes);
            prescan_arith(unit, *rhs, forced_int, forced_bytes);
        }
        ArithExpr::Assign { target, value, .. } => {
            forced_int.insert(*target);
            prescan_arith(unit, *value, forced_int, forced_bytes);
        }
        ArithExpr::PreInc { var, .. }
        | ArithExpr::PreDec { var, .. }
        | ArithExpr::PostInc { var, .. }
        | ArithExpr::PostDec { var, .. } => {
            forced_int.insert(*var);
        }
        _ => {}
    }
}

fn prescan_cond(
    unit: &HirUnit,
    id: CondId,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    let Some((expr, _)) = unit.cond(id) else {
        return;
    };
    match expr {
        CondExpr::WordNonEmpty(w) => prescan_word_as_bytes(unit, *w, forced_bytes),
        CondExpr::Not(inner) => prescan_cond(unit, *inner, forced_int, forced_bytes),
        CondExpr::And(a, b) | CondExpr::Or(a, b) => {
            prescan_cond(unit, *a, forced_int, forced_bytes);
            prescan_cond(unit, *b, forced_int, forced_bytes);
        }
        CondExpr::Unary { op, arg } if matches!(op.as_bytes(), b"-n" | b"-z") => {
            prescan_word_as_bytes(unit, *arg, forced_bytes);
        }
        CondExpr::Binary { op, lhs, rhs } => match op.as_bytes() {
            b"-lt" | b"-le" | b"-gt" | b"-ge" | b"-eq" | b"-ne" => {
                prescan_word_as_int(unit, *lhs, forced_int, forced_bytes);
                prescan_word_as_int(unit, *rhs, forced_int, forced_bytes);
            }
            b"==" | b"=" | b"!=" => {
                prescan_word_as_bytes(unit, *lhs, forced_bytes);
                prescan_word_as_bytes(unit, *rhs, forced_bytes);
            }
            _ => {}
        },
        _ => {}
    }
}

fn prescan_word_as_int(
    unit: &HirUnit,
    wid: WordId,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    let Some((w, _)) = unit.word(wid) else {
        return;
    };
    if let Some(part) = unwrap_single_part(&w.parts) {
        match part {
            WordPart::Arith(aid) => prescan_arith(unit, *aid, forced_int, forced_bytes),
            WordPart::Param(p) if p.subscript.is_none() => {
                if let ParamTarget::Named(sym) = p.target {
                    match p.op {
                        ParamOp::None => {
                            forced_int.insert(sym);
                        }
                        ParamOp::Length => {
                            forced_bytes.insert(sym);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn prescan_word_as_bytes(unit: &HirUnit, wid: WordId, forced_bytes: &mut FxHashSet<Symbol>) {
    let Some((w, _)) = unit.word(wid) else {
        return;
    };
    if let Some(WordPart::Param(p)) = unwrap_single_part(&w.parts)
        && p.subscript.is_none()
        && matches!(p.op, ParamOp::None | ParamOp::Trim { .. })
        && let ParamTarget::Named(sym) = p.target
    {
        forced_bytes.insert(sym);
    }
}

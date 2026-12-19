//! Word/pattern extraction and variable-type hint pre-scanning helpers for OSR analysis.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{
    ArithBinOp, ArithExpr, ArithId, AssignRhs, AssignTarget, CharClassItem, CondExpr, CondId,
    GlobPart, HirUnit, LoopStmt, ParamExpand, ParamOp, ParamTarget, Stmt, StmtId, Subscript,
    WordId, WordPart,
};
use osh_mir::CompiledPattern;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::osr::expanded_text::element_index;
use crate::osr::plan::{OsrBytesExpr, OsrCond, OsrIntExpr, OsrLoopKind, OsrStmt};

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
            for &wid in &cmd.args {
                if let Some((w, _)) = unit.word(wid)
                    && let Some(WordPart::Arith(aid)) = unwrap_single_part(&w.parts)
                {
                    prescan_arith(unit, *aid, forced_int, forced_bytes);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn prescan_arith(
    unit: &HirUnit,
    id: ArithId,
    forced_int: &mut FxHashSet<Symbol>,
    forced_bytes: &mut FxHashSet<Symbol>,
) {
    let Some((expr, _)) = unit.native_arith(id) else {
        return;
    };
    match expr {
        ArithExpr::Var(sym) => {
            forced_int.insert(*sym);
        }
        ArithExpr::Word(wid) => {
            if let Some((w, _)) = unit.word(*wid)
                && let Some(WordPart::Param(p)) = unwrap_single_part(&w.parts)
                && let ParamTarget::Named(sym) = p.target
            {
                if p.subscript.is_some() {
                    if let Some(index) = element_index(p) {
                        prescan_arith(unit, index, forced_int, forced_bytes);
                    }
                    return;
                }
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
        ArithExpr::Subscript { index, .. } => prescan_arith(unit, *index, forced_int, forced_bytes),
        ArithExpr::Assign {
            target,
            index,
            value,
            ..
        } => {
            match index {
                Some(index) => prescan_arith(unit, *index, forced_int, forced_bytes),
                None => {
                    forced_int.insert(*target);
                }
            }
            prescan_arith(unit, *value, forced_int, forced_bytes);
        }
        ArithExpr::PreInc { var, index }
        | ArithExpr::PreDec { var, index }
        | ArithExpr::PostInc { var, index }
        | ArithExpr::PostDec { var, index } => match index {
            Some(index) => prescan_arith(unit, *index, forced_int, forced_bytes),
            None => {
                forced_int.insert(*var);
            }
        },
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

struct DefWrites {
    ints: Vec<bool>,
    bytes: Vec<bool>,
    may_continue: bool,
    falls_through: bool,
}

impl DefWrites {
    fn empty(n_ints: usize, n_bytes: usize) -> Self {
        Self {
            ints: vec![false; n_ints],
            bytes: vec![false; n_bytes],
            may_continue: false,
            falls_through: true,
        }
    }
}

fn union_bools(dst: &mut [bool], src: &[bool]) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d |= s;
    }
}

fn intersect_bools(dst: &mut [bool], src: &[bool]) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d &= s;
    }
}

/// Computes `(int_def_written, bytes_def_written)` marking variables guaranteed to be written on
/// every iteration path that reaches `Op::LoopBackedge`. Any written variable not marked `true`
/// receives a dynamic SSA dirty flag so never-executed conditional branches skip writeback.
pub(super) fn compute_definitely_written(
    unit: &HirUnit,
    kind: &OsrLoopKind,
    body: &OsrStmt,
    int_index: &FxHashMap<Symbol, usize>,
    n_ints: usize,
    n_bytes: usize,
) -> (Vec<bool>, Vec<bool>) {
    let mut ints = vec![false; n_ints];
    let mut bytes = vec![false; n_bytes];
    match kind {
        OsrLoopKind::While(c) | OsrLoopKind::Until(c) => {
            def_cond(unit, c, int_index, &mut ints);
        }
        OsrLoopKind::CFor { cond, step } => {
            if let Some(c) = cond {
                def_arith(unit, *c, int_index, &mut ints);
            }
            if let Some(s) = step {
                def_arith(unit, *s, int_index, &mut ints);
            }
        }
        OsrLoopKind::ForIn { var, .. } => {
            bytes[*var] = true;
        }
        OsrLoopKind::Repeat => {}
    }
    let body_res = def_stmt(unit, body, int_index, n_ints, n_bytes);
    union_bools(&mut ints, &body_res.ints);
    union_bools(&mut bytes, &body_res.bytes);
    (ints, bytes)
}

pub(super) fn def_arith(
    unit: &HirUnit,
    id: ArithId,
    int_index: &FxHashMap<Symbol, usize>,
    dst_ints: &mut [bool],
) {
    let Some((expr, _)) = unit.native_arith(id) else {
        return;
    };
    match expr {
        ArithExpr::Int(_) | ArithExpr::Var(_) | ArithExpr::Word(_) => {}
        ArithExpr::Unary { expr, .. } => def_arith(unit, *expr, int_index, dst_ints),
        ArithExpr::Binary {
            op: ArithBinOp::LogAnd | ArithBinOp::LogOr,
            lhs,
            ..
        } => def_arith(unit, *lhs, int_index, dst_ints),
        ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
            def_arith(unit, *lhs, int_index, dst_ints);
            def_arith(unit, *rhs, int_index, dst_ints);
        }
        ArithExpr::Assign { target, value, .. } => {
            def_arith(unit, *value, int_index, dst_ints);
            if let Some(&idx) = int_index.get(target) {
                dst_ints[idx] = true;
            }
        }
        ArithExpr::PreInc { var, .. }
        | ArithExpr::PreDec { var, .. }
        | ArithExpr::PostInc { var, .. }
        | ArithExpr::PostDec { var, .. } => {
            if let Some(&idx) = int_index.get(var) {
                dst_ints[idx] = true;
            }
        }
        _ => {}
    }
}

fn def_int_expr(
    unit: &HirUnit,
    expr: &OsrIntExpr,
    int_index: &FxHashMap<Symbol, usize>,
    dst_ints: &mut [bool],
) {
    match expr {
        OsrIntExpr::Arith(aid) => def_arith(unit, *aid, int_index, dst_ints),
        OsrIntExpr::BytesLen(b) => def_bytes_expr(unit, b, int_index, dst_ints),
        OsrIntExpr::Const(_) | OsrIntExpr::Var(_) => {}
    }
}

fn def_bytes_expr(
    unit: &HirUnit,
    expr: &OsrBytesExpr,
    int_index: &FxHashMap<Symbol, usize>,
    dst_ints: &mut [bool],
) {
    match expr {
        OsrBytesExpr::ArrayGet { index, .. } => def_int_expr(unit, index, int_index, dst_ints),
        OsrBytesExpr::AssocGet { key, .. } => def_bytes_expr(unit, key, int_index, dst_ints),
        OsrBytesExpr::IntToStr(e) => def_int_expr(unit, e, int_index, dst_ints),
        OsrBytesExpr::Concat(parts) => {
            for p in parts {
                def_bytes_expr(unit, p, int_index, dst_ints);
            }
        }
        OsrBytesExpr::Literal(_) | OsrBytesExpr::Var(_) | OsrBytesExpr::Trim { .. } => {}
    }
}

fn def_cond(
    unit: &HirUnit,
    cond: &OsrCond,
    int_index: &FxHashMap<Symbol, usize>,
    dst_ints: &mut [bool],
) {
    match cond {
        OsrCond::Arith(aid) => def_arith(unit, *aid, int_index, dst_ints),
        OsrCond::Not(inner) => def_cond(unit, inner, int_index, dst_ints),
        OsrCond::And(lhs, _) | OsrCond::Or(lhs, _) => def_cond(unit, lhs, int_index, dst_ints),
        OsrCond::IntCmp { lhs, rhs, .. } => {
            def_int_expr(unit, lhs, int_index, dst_ints);
            def_int_expr(unit, rhs, int_index, dst_ints);
        }
        OsrCond::BytesNonEmpty(e)
        | OsrCond::BytesEmpty(e)
        | OsrCond::PatternMatch { src: e, .. } => def_bytes_expr(unit, e, int_index, dst_ints),
        OsrCond::BytesEq { lhs, rhs, .. } => {
            def_bytes_expr(unit, lhs, int_index, dst_ints);
            def_bytes_expr(unit, rhs, int_index, dst_ints);
        }
    }
}

fn def_stmt(
    unit: &HirUnit,
    stmt: &OsrStmt,
    int_index: &FxHashMap<Symbol, usize>,
    n_ints: usize,
    n_bytes: usize,
) -> DefWrites {
    let mut out = DefWrites::empty(n_ints, n_bytes);
    match stmt {
        OsrStmt::Empty | OsrStmt::InlineCall(_) => out,
        OsrStmt::Break => {
            out.falls_through = false;
            out
        }
        OsrStmt::Continue => {
            out.may_continue = true;
            out.falls_through = false;
            out
        }
        OsrStmt::Arith(aid) => {
            def_arith(unit, *aid, int_index, &mut out.ints);
            out
        }
        OsrStmt::Cond(c) => {
            def_cond(unit, c, int_index, &mut out.ints);
            out
        }
        OsrStmt::IntAssign { dst, expr } => {
            def_int_expr(unit, expr, int_index, &mut out.ints);
            out.ints[*dst] = true;
            out
        }
        OsrStmt::BytesAssign { dst, expr } => {
            def_bytes_expr(unit, expr, int_index, &mut out.ints);
            out.bytes[*dst] = true;
            out
        }
        OsrStmt::AssocSet { key, val, .. } => {
            def_bytes_expr(unit, key, int_index, &mut out.ints);
            def_bytes_expr(unit, val, int_index, &mut out.ints);
            out
        }
        OsrStmt::ArraySet { index, val, .. } => {
            def_bytes_expr(unit, val, int_index, &mut out.ints);
            def_int_expr(unit, index, int_index, &mut out.ints);
            out
        }
        OsrStmt::Not(inner) => def_stmt(unit, inner, int_index, n_ints, n_bytes),
        OsrStmt::And { first, second } | OsrStmt::Or { first, second } => {
            let mut r = def_stmt(unit, first, int_index, n_ints, n_bytes);
            if r.falls_through {
                let s = def_stmt(unit, second, int_index, n_ints, n_bytes);
                r.may_continue |= s.may_continue;
            }
            r
        }
        OsrStmt::Seq(items) => {
            for item in items {
                let r = def_stmt(unit, item, int_index, n_ints, n_bytes);
                if !out.may_continue {
                    union_bools(&mut out.ints, &r.ints);
                    union_bools(&mut out.bytes, &r.bytes);
                }
                out.may_continue |= r.may_continue;
                if !r.falls_through {
                    out.falls_through = false;
                    break;
                }
            }
            out
        }
        OsrStmt::If {
            branches,
            else_body,
        } => {
            if let Some((first_cond, _)) = branches.first() {
                def_cond(unit, first_cond, int_index, &mut out.ints);
            }
            let mut any_continue = false;
            let mut inter: Option<(Vec<bool>, Vec<bool>)> = None;
            for (_, body) in branches {
                let r = def_stmt(unit, body, int_index, n_ints, n_bytes);
                any_continue |= r.may_continue;
                if r.falls_through {
                    match inter {
                        None => inter = Some((r.ints, r.bytes)),
                        Some((ref mut bi, ref mut bb)) => {
                            intersect_bools(bi, &r.ints);
                            intersect_bools(bb, &r.bytes);
                        }
                    }
                }
            }
            match else_body {
                Some(eb) => {
                    let r = def_stmt(unit, eb, int_index, n_ints, n_bytes);
                    any_continue |= r.may_continue;
                    if r.falls_through {
                        match inter {
                            None => inter = Some((r.ints, r.bytes)),
                            Some((ref mut bi, ref mut bb)) => {
                                intersect_bools(bi, &r.ints);
                                intersect_bools(bb, &r.bytes);
                            }
                        }
                    }
                }
                None => {
                    inter = Some((vec![false; n_ints], vec![false; n_bytes]));
                }
            }
            out.may_continue = any_continue;
            match inter {
                Some((bi, bb)) => {
                    if !any_continue {
                        union_bools(&mut out.ints, &bi);
                        union_bools(&mut out.bytes, &bb);
                    }
                    out.falls_through = true;
                }
                None => {
                    out.falls_through = false;
                }
            }
            out
        }
    }
}

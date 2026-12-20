//! Extended Zsh parameter expansion operators (`::=`, `(A)`, `:|`, `:*`, `:^`, `(w)`/`(W)`).

use std::sync::Arc;

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{ArrayOp, AssignScope, HirUnit, ParamExpand, ParamOp, Subscript, WordId};
use osh_state::ShellState;
use osh_state::Value;
use osh_sys::OsWorld;
use rustc_hash::FxHashSet;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::lazy_params::resolve_named;
use crate::expand::param::slice_ops::{expand_assign_array_elems, join_with_ifs};
use crate::expand::zsh_flags::ParamVal;
use crate::store_attr::store_text;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::assign_element;

/// The error for using an unset parameter under `set -u`.
pub(crate) fn unset_error(state: &ShellState, label: Option<&str>) -> VmError {
    let text = match state.policy.dialect {
        DialectId::Zsh => "parameter not set",
        _ => "unbound variable",
    };
    let message = match label {
        Some(label) => format!("{label}: {text}"),
        None => text.to_owned(),
    };
    match state.policy.dialect {
        // `(( $name ))` fails like any other math error.
        DialectId::Zsh => VmError::Arith(message),
        _ => VmError::Fatal(message),
    }
}

pub(super) fn missing_value_error(state: &ShellState, message: String) -> VmError {
    match state.policy.dialect {
        DialectId::Zsh => VmError::Runtime(message),
        _ => VmError::Fatal(message),
    }
}

/// The parameter that `${name:=word}` assigns to.
#[derive(Copy, Clone)]
pub(super) struct Place<'a> {
    /// Owns the subscript.
    pub(super) unit: &'a HirUnit,
    /// `None` if the target is not a named parameter.
    pub(super) sym: Option<Symbol>,
}

/// Handles `${var=w}`, `${var:=w}`, `${var::=w}`, and `${(A)var=...}` array assignment.
///
/// `colon_null` is `None` for `::=`, which assigns whatever the current value is.
pub(super) fn apply_assign_default_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    place: Place<'_>,
    val: ParamVal,
    colon_null: Option<bool>,
    word: WordId,
    param: &ParamExpand,
) -> Result<ParamVal, VmError> {
    if place.sym.is_none() && ctx.state.policy.dialect != DialectId::Zsh {
        let label = match &param.target {
            osh_hir::ParamTarget::Positional(n) => format!("${n}"),
            osh_hir::ParamTarget::Special(sp) => format!(
                "${}",
                match sp {
                    osh_hir::SpecialParam::AllAt => "@",
                    osh_hir::SpecialParam::AllStar => "*",
                    osh_hir::SpecialParam::ArgCount => "#",
                    osh_hir::SpecialParam::Status => "?",
                    osh_hir::SpecialParam::Pid => "$",
                    osh_hir::SpecialParam::LastBgPid => "!",
                    osh_hir::SpecialParam::Flags => "-",
                    osh_hir::SpecialParam::Arg0 => "0",
                    osh_hir::SpecialParam::LastArg => "_",
                }
            ),
            _ => String::new(),
        };
        if !label.is_empty() {
            return Err(VmError::Runtime(format!(
                "{label}: cannot assign in this way"
            )));
        }
    }
    if colon_null.is_some_and(|null| !is_missing(&val, null)) {
        return Ok(val);
    }
    if param.flags().assign_array {
        let elems = expand_assign_array_elems(ctx, unit, word, param.split_override)?;
        if let Some(sym) = place.sym {
            let policy = ctx.state.policy.clone();
            ctx.state.scopes.set_var(
                sym,
                Value::DenseArray(elems.clone()),
                AssignScope::Default,
                &policy,
            )?;
        }
        return Ok(ParamVal::Array(elems));
    }
    let fallback = crate::expand::bash_ops::expand_bash_word_scalar(ctx, unit, word)?;
    if let Some(sym) = place.sym {
        let is_bash = ctx.state.policy.dialect == DialectId::Bash;
        if let Some(sub) = &param.subscript {
            let eff_val = if is_bash {
                let flags = crate::store_attr::StoreAttr::flags_of(ctx.state, sym);
                let attr = crate::store_attr::StoreAttr::of_elements(flags, DialectId::Bash);
                attr.element(fallback, |raw| {
                    crate::arith::coerce_scalar_to_arith(ctx, raw, 0)
                })?
            } else {
                fallback
            };
            let is_assoc_wildcard = is_bash
                && matches!(sub, Subscript::At | Subscript::Star)
                && ctx
                    .state
                    .scopes
                    .try_get(sym, ctx.state.policy.scope_mode)?
                    .is_some_and(|s| {
                        matches!(s.value, Some(Value::AssocArray(_)))
                            || s.flags.contains(osh_state::VarFlags::ASSOC)
                    });
            if is_assoc_wildcard {
                let key = osh_core::SmallBytes::from("@");
                let slot = ctx.state.scopes.try_get(sym, ctx.state.policy.scope_mode)?;
                let mut map = slot
                    .and_then(|s| s.value.as_ref())
                    .map_or_else(rustc_hash::FxHashMap::default, Value::to_assoc);
                map.insert(key, eff_val.clone());
                ctx.state.scopes.set_var(
                    sym,
                    Value::AssocArray(Arc::new(map)),
                    AssignScope::Default,
                    &ctx.state.policy,
                )?;
                return Ok(ParamVal::Scalar(eff_val));
            }
            if assign_element(ctx, place.unit, sym, sub, eff_val.clone())? {
                return Ok(ParamVal::Scalar(eff_val));
            }
            store_text(sym, eff_val.clone(), ctx.state, ctx.world, ctx.host)?;
            return Ok(resolve_named(ctx, sym)?.val);
        }
        if is_bash
            && let Some((nr_fi, _, target, None, nr_flags)) = ctx
                .state
                .scopes
                .lookup_nameref_cell(sym, ctx.state.policy.scope_mode)
            && ctx.state.scopes.is_empty_nameref_target(target)
        {
            let vname = ctx
                .state
                .interner
                .try_resolve(sym)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if nr_flags.contains(osh_state::VarFlags::READONLY) {
                return Err(VmError::Runtime(format!("{vname}: readonly variable")));
            }
            let rhs = fallback.as_bytes();
            if !crate::vm::assign::sparse::is_valid_bash_nameref_rhs(rhs) {
                let rstr = String::from_utf8_lossy(rhs);
                return Err(VmError::Runtime(format!(
                    "`{rstr}': not a valid identifier"
                )));
            }
            let self_ref = rhs == vname.as_bytes()
                || rhs
                    .iter()
                    .position(|&b| b == b'[')
                    .is_some_and(|o| &rhs[..o] == vname.as_bytes());
            if self_ref {
                if !ctx.state.in_function() {
                    return Err(VmError::Runtime(format!(
                        "{vname}: nameref variable self references not allowed"
                    )));
                }
                let msg = format!("warning: {vname}: circular name reference");
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            }
            if let Some(open) = rhs.iter().position(|&b| b == b'[') {
                let nt = ctx.state.intern(&rhs[..open]);
                let sub = SmallBytes::from_slice(&rhs[open + 1..rhs.len() - 1]);
                ctx.state.scopes.update_nameref_cell(
                    nr_fi,
                    sym,
                    Some((nt, Some(sub))),
                    osh_state::VarFlags::empty(),
                    osh_state::VarFlags::empty(),
                );
            } else {
                let nt = ctx.state.intern(rhs);
                ctx.state.scopes.update_nameref_cell(
                    nr_fi,
                    sym,
                    Some((nt, None)),
                    osh_state::VarFlags::empty(),
                    osh_state::VarFlags::empty(),
                );
            }
            return Ok(ParamVal::Scalar(fallback));
        }
        store_text(sym, fallback.clone(), ctx.state, ctx.world, ctx.host)?;
        if ctx.state.policy.dialect != DialectId::Zsh {
            return Ok(resolve_named(ctx, sym)?.val);
        }
    }
    Ok(ParamVal::Scalar(fallback))
}

/// Evaluates `${arr:|excl}`, `${arr:*inter}`, `${arr:^other}`, `${arr:^^other}`.
pub(super) fn combine_arrays<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    op: ArrayOp,
    word: WordId,
    join_lhs: bool,
    lhs_label: Option<&str>,
) -> Result<ParamVal, VmError> {
    let other_name = expand_word_scalar(ctx, unit, word)?;
    let zips = matches!(op, ArrayOp::Zip | ArrayOp::ZipLongest);
    let other_label = String::from_utf8_lossy(other_name.as_bytes());
    if zips && !is_valid_zsh_ident(other_name.as_bytes()) {
        return Err(VmError::Runtime(format!(
            "not an identifier: {other_label}"
        )));
    }
    let check_set = |val: &ParamVal, label: Option<&str>, nounset: bool| {
        if zips && nounset && matches!(val, ParamVal::Unset) {
            let prefix = label.map(|l| format!("{l}: ")).unwrap_or_default();
            return Err(VmError::Runtime(format!("{prefix}parameter not set")));
        }
        Ok(())
    };
    check_set(val, lhs_label, ctx.state.policy.nounset)?;
    let other_val = match ctx.state.interner.lookup(other_name.as_bytes()) {
        Some(sym) => resolve_named(ctx, sym)?.val,
        None => ParamVal::Unset,
    };
    check_set(&other_val, Some(&other_label), ctx.state.policy.nounset)?;
    let other: Vec<SmallBytes> = other_val.into_elements();
    let mut lhs = match val {
        ParamVal::Unset => Vec::new(),
        _ if join_lhs => vec![join_with_ifs(ctx, val)],
        _ => val.clone().into_elements(),
    };
    Ok(ParamVal::Array(match op {
        ArrayOp::Exclude | ArrayOp::Intersect => {
            let listed: FxHashSet<&[u8]> = other.iter().map(SmallBytes::as_bytes).collect();
            let keep_listed = op == ArrayOp::Intersect;
            lhs.retain(|e| listed.contains(e.as_bytes()) == keep_listed);
            lhs
        }
        ArrayOp::ZipLongest if lhs.is_empty() => other,
        ArrayOp::ZipLongest if other.is_empty() => lhs,
        ArrayOp::Zip | ArrayOp::ZipLongest => {
            let pairs = if op == ArrayOp::Zip {
                lhs.len().min(other.len())
            } else {
                lhs.len().max(other.len())
            };
            lhs.iter()
                .cycle()
                .zip(other.iter().cycle())
                .take(pairs)
                .flat_map(|(a, b)| [a.clone(), b.clone()])
                .collect()
        }
    }))
}

fn is_valid_zsh_ident(name: &[u8]) -> bool {
    let Some(&first) = name.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && name[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Counts words in `bytes` for `${(w)#...}` (collapsing delims) and `${(W)#...}` (keeping empties).
pub(super) fn count_words_zsh(val: &ParamVal, sep: Option<&[u8]>, keep_empty: bool) -> usize {
    if let ParamVal::Array(elems) = val {
        return elems.len();
    }
    let s = val.to_scalar(b" ");
    let bytes = s.as_bytes();
    match sep {
        None if bytes.is_empty() => 0,
        None => bytes
            .split(u8::is_ascii_whitespace)
            .filter(|w| keep_empty || !w.is_empty())
            .count(),
        Some([]) => bytes.len().max(1),
        Some(del) => {
            // A separator ends a word; what follows the last one always counts.
            let mut count = 1usize;
            let mut i = 0usize;
            let mut prev_end = 0usize;
            while i + del.len() <= bytes.len() {
                if &bytes[i..i + del.len()] == del {
                    if keep_empty || i > prev_end {
                        count += 1;
                    }
                    i += del.len();
                    prev_end = i;
                } else {
                    i += 1;
                }
            }
            count
        }
    }
}

/// Returns `true` when `word_id` directly contains a `"$@"` or `$@` expansion that must preserve
/// array element boundaries inside `${1+"$@"}` / `${x:-"$@"}`.
pub(super) fn word_preserves_array_fields(unit: &HirUnit, word_id: WordId) -> bool {
    let Some((word, _)) = unit.word(word_id) else {
        return false;
    };
    word.parts.iter().any(part_has_all_at)
}

fn part_has_all_at(part: &osh_hir::WordPart) -> bool {
    match part {
        osh_hir::WordPart::Param(p) => {
            matches!(
                p.target,
                osh_hir::ParamTarget::Special(osh_hir::SpecialParam::AllAt)
            ) || matches!(p.subscript, Some(osh_hir::Subscript::At))
                || p.flags().keep_array
        }
        osh_hir::WordPart::DoubleQuoted(inner) => inner.iter().any(part_has_all_at),
        _ => false,
    }
}

/// Evaluates whether a pattern subscript (`(r)pat`, `(R)pat`, `(i)pat`, `(I)pat`) matches on `target`.
pub(in crate::expand) fn pattern_subscript_exists<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    word_id: WordId,
) -> Result<Option<bool>, VmError> {
    let matched = crate::expand::subscript::try_apply_pattern_subscript(
        ctx, unit, val, word_id, false, false,
    )?;
    Ok(matched.as_ref().map(found_something))
}

/// Whether a pattern subscript with the result `found` matched.
pub(in crate::expand) fn found_something(found: &ParamVal) -> bool {
    match found {
        ParamVal::Unset => false,
        ParamVal::Scalar(s) => !s.is_empty(),
        ParamVal::Array(elems) => !elems.is_empty(),
        ParamVal::Assoc(pairs) => !pairs.is_empty(),
    }
}

pub(super) fn try_literal_trim_pattern(
    unit: &HirUnit,
    pattern: WordId,
    extended_glob: bool,
    ksh_glob: bool,
) -> Option<&[u8]> {
    let word = &unit.word(pattern)?.0;
    if word.parts.len() != 1 {
        return None;
    }
    match &word.parts[0] {
        osh_hir::WordPart::Literal { bytes, quoted } => {
            let raw = bytes.as_bytes();
            if *quoted || !has_trim_pattern_meta(raw, extended_glob, ksh_glob) {
                Some(raw)
            } else {
                None
            }
        }
        osh_hir::WordPart::DoubleQuoted(inner) if inner.len() == 1 => match &inner[0] {
            osh_hir::WordPart::Literal { bytes, .. } => Some(bytes.as_bytes()),
            _ => None,
        },
        _ => None,
    }
}

fn has_trim_pattern_meta(bytes: &[u8], extended_glob: bool, ksh_glob: bool) -> bool {
    bytes.iter().any(|&b| {
        matches!(
            b,
            b'*' | b'?' | b'[' | b']' | b'\\' | b'(' | b')' | b'|' | b'<' | b'>'
        ) || (extended_glob && matches!(b, b'^' | b'~' | b'#'))
            || (ksh_glob && matches!(b, b'@' | b'+' | b'!'))
    })
}

pub(crate) use super::backref::glob_to_capture_regex;

/// Returns `true` when `word_id` has an unquoted `WordPart::Brace`, unquoted leading `=`,
/// or unquoted `CmdSubst` requiring field expansion in `${var:-word}`.
pub(super) fn default_word_needs_field_expand(
    unit: &HirUnit,
    word_id: WordId,
    equals_opt: bool,
) -> bool {
    let Some((word, _)) = unit.word(word_id) else {
        return false;
    };
    if crate::expand::glob_ifs::parts_have_brace_syntax(&word.parts) {
        return true;
    }
    if matches!(word.parts.as_slice(), [osh_hir::WordPart::CmdSubst { .. }]) {
        return true;
    }
    if equals_opt
        && let Some(osh_hir::WordPart::Literal {
            bytes,
            quoted: false,
        }) = word.parts.first()
        && bytes.as_bytes().starts_with(b"=")
    {
        return true;
    }
    false
}

/// Returns `true` when `word_id` contains an unquoted glob metacharacter (`*`, `?`, `[`)
/// or unquoted leading `=` that remains tokenized across Zsh `(q)` quoting (`workers/54909`).
pub(super) fn word_has_unquoted_glob_token(unit: &HirUnit, word_id: WordId) -> bool {
    let Some((word, _)) = unit.word(word_id) else {
        return false;
    };
    if let Some(osh_hir::WordPart::Literal {
        bytes,
        quoted: false,
    }) = word.parts.first()
        && bytes.as_bytes().starts_with(b"=")
    {
        return true;
    }
    word.parts.iter().any(|p| match p {
        osh_hir::WordPart::Glob(_) => true,
        osh_hir::WordPart::Literal {
            bytes,
            quoted: false,
        } => bytes
            .as_bytes()
            .iter()
            .any(|&b| matches!(b, b'*' | b'?' | b'[')),
        _ => false,
    })
}

/// The word that `${name:-word}` or `${name:+word}` stands for when the value of `name` is `val`.
pub(super) fn selected_fallback_word(op: &ParamOp, val: &ParamVal) -> Option<WordId> {
    match op {
        ParamOp::Default { colon_null, word } if is_missing(val, *colon_null) => Some(*word),
        ParamOp::Alternate { colon_null, word } if !is_missing(val, *colon_null) => Some(*word),
        _ => None,
    }
}

/// The form in which `${name:-word}` and its relatives test a list.
///
/// A list that the quotes join is tested as one string. Bash also treats a list without elements
/// as unset, and one whose only element is empty as null.
pub(super) fn as_tested_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: ParamVal,
    joined: bool,
) -> ParamVal {
    let is_bash = ctx.state.policy.dialect == DialectId::Bash;
    let len = match &val {
        ParamVal::Array(elems) => elems.len(),
        ParamVal::Assoc(pairs) => pairs.len(),
        ParamVal::Unset | ParamVal::Scalar(_) => return val,
    };
    if len == 0 {
        return if is_bash { ParamVal::Unset } else { val };
    }
    if (joined || (is_bash && len == 1)) && join_with_ifs(ctx, &val).is_empty() {
        return ParamVal::Scalar(SmallBytes::empty());
    }
    val
}

pub(super) fn is_missing(val: &ParamVal, colon_null: bool) -> bool {
    match val {
        ParamVal::Unset => true,
        ParamVal::Scalar(s) => colon_null && s.is_empty(),
        ParamVal::Array(v) => colon_null && v.is_empty(),
        ParamVal::Assoc(p) => colon_null && p.is_empty(),
    }
}

/// Whether `set -u` rejects an expansion whose subscripted value is `val`.
pub(super) fn is_missing_under_nounset<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    param: &ParamExpand,
    sym: Option<Symbol>,
    val: &ParamVal,
) -> Result<bool, VmError> {
    if !ctx.state.policy.nounset {
        return Ok(false);
    }
    let is_unset = matches!(val, ParamVal::Unset);
    if ctx.state.policy.dialect != DialectId::Bash {
        return Ok(is_unset);
    }
    let is_at_nameref = matches!(param.target, osh_hir::ParamTarget::Named(named) if ctx
        .state
        .scopes
        .resolve_nameref_subscript(named, ctx.state.policy.scope_mode)
        .ok()
        .flatten()
        .is_some_and(|(_, sub)| matches!(sub.as_bytes(), b"@" | b"*")));
    let selects_all =
        matches!(param.subscript, Some(Subscript::At | Subscript::Star)) || is_at_nameref;
    if param.op != ParamOp::Length {
        return Ok(is_unset && !selects_all);
    }
    // `${#a[i]}` asks whether `a` is an array with a value, not whether it has the element.
    let (Some(sym), Some(_)) = (sym, &param.subscript) else {
        return Ok(is_unset);
    };
    let slot = ctx.state.scopes.try_get(sym, ctx.state.policy.scope_mode)?;
    let value = slot.and_then(|slot| slot.value.as_ref());
    Ok(match value {
        Some(value) => !value.is_array(),
        None => is_unset,
    })
}

//! Extended Zsh parameter expansion operators (`::=`, `(A)`, `:|`, `:*`, `:^`, `(w)`/`(W)`).

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArrayOp, AssignScope, HirUnit, ParamExpand, ParamOp, Subscript, WordId};
use osh_state::Value;
use osh_sys::OsWorld;
use rustc_hash::FxHashSet;

use crate::arith::{eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::WordFragment;
use crate::expand::bash_ops;
use crate::expand::expand_word_scalar;
use crate::expand::lazy_params::{resolve_named, resolve_target, try_resolve_lazy_subscript};
use crate::expand::param::slice_ops::{
    apply_subscript, expand_assign_array_elems, expand_fallback_word_fragment, join_with_ifs,
};
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Handles `${var=w}`, `${var:=w}`, `${var::=w}`, and `${(A)var=...}` array assignment.
///
/// `colon_null` is `None` for `::=`, which assigns whatever the current value is.
pub(super) fn apply_assign_default_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    colon_null: Option<bool>,
    word: WordId,
    param: &ParamExpand,
    target_sym: Option<Symbol>,
) -> Result<ParamVal, VmError> {
    if colon_null.is_some_and(|null| !is_missing(&val, null)) {
        return Ok(val);
    }
    if param.flags().assign_array {
        let elems = expand_assign_array_elems(ctx, unit, word, param.split_override)?;
        if let Some(sym) = target_sym {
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
    let fallback = expand_word_scalar(ctx, unit, word)?;
    if let Some(sym) = target_sym {
        let policy = ctx.state.policy.clone();
        if let Some(sub) = &param.subscript
            && let Some(mut container) = ctx
                .state
                .scopes
                .try_get(sym, policy.scope_mode)?
                .and_then(|s| s.value.clone())
        {
            match &mut container {
                Value::AssocArray(_) => {
                    let key = match sub {
                        Subscript::Index(a) => eval_assoc_key(ctx, unit, *a)?,
                        Subscript::IndexOrKey { key, .. } | Subscript::Key(key) => {
                            expand_assoc_key_word(ctx, unit, *key)?
                        }
                        Subscript::Slice {
                            raw_key: Some(key), ..
                        } => expand_assoc_key_word(ctx, unit, *key)?,
                        _ => SmallBytes::empty(),
                    };
                    container.set_assoc(key, fallback.clone());
                    ctx.state
                        .scopes
                        .set_var(sym, container, AssignScope::Default, &policy)?;
                    return Ok(ParamVal::Scalar(fallback));
                }
                Value::DenseArray(_) | Value::SparseArray(_) => {
                    if let Some(idx) = match sub {
                        Subscript::Index(a) | Subscript::IndexOrKey { arith: a, .. } => {
                            Some(eval_arith(ctx, unit, *a)?.to_int())
                        }
                        _ => None,
                    } {
                        container.set_indexed(idx, policy.array_base, fallback.clone())?;
                        ctx.state
                            .scopes
                            .set_var(sym, container, AssignScope::Default, &policy)?;
                        return Ok(ParamVal::Scalar(fallback));
                    }
                }
                _ => {}
            }
        }
        ctx.state.scopes.set_var(
            sym,
            Value::Scalar(fallback.clone()),
            AssignScope::Default,
            &policy,
        )?;
    }
    Ok(ParamVal::Scalar(fallback))
}

/// Resolves a display name for a parameter target (`name` or positional index) for diagnostics.
pub(super) fn resolve_param_label(
    state: &osh_state::ShellState,
    target_sym: Option<Symbol>,
    target: &osh_hir::ParamTarget,
) -> Option<String> {
    match (target_sym, target) {
        (Some(sym), _) => state
            .interner
            .try_resolve(sym)
            .map(|b| String::from_utf8_lossy(b).into_owned()),
        (None, osh_hir::ParamTarget::Positional(n)) => Some(n.to_string()),
        _ => None,
    }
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
    if bytes.is_empty() {
        return 0;
    }
    match sep {
        None => bytes
            .split(u8::is_ascii_whitespace)
            .filter(|w| keep_empty || !w.is_empty())
            .count(),
        Some([]) => bytes.len(),
        Some(del) => {
            let mut count = 0usize;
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
            if keep_empty || prev_end < bytes.len() {
                count += 1;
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
pub(super) fn pattern_subscript_exists<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    word_id: WordId,
) -> Result<Option<bool>, VmError> {
    let Some(matched) = crate::expand::subscript::try_apply_pattern_subscript(
        ctx, unit, val, word_id, false, false,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(match matched {
        ParamVal::Unset => false,
        ParamVal::Scalar(s) => !s.is_empty(),
        ParamVal::Array(v) => !v.is_empty(),
        ParamVal::Assoc(p) => !p.is_empty(),
    }))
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

pub(super) fn try_expand_fallback_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    in_double_quotes: bool,
) -> Result<Option<WordFragment>, VmError> {
    let val = if let (osh_hir::ParamTarget::Named(sym), Some(sub)) =
        (&param.target, &param.subscript)
        && let Some(direct) = try_resolve_lazy_subscript(ctx, unit, *sym, sub)?
    {
        direct
    } else {
        let resolved = resolve_target(ctx, unit, &param.target, in_double_quotes, false)?;
        let mut v = resolved.val;
        if matches!(v, ParamVal::Unset)
            && let Some(sym) = resolved.sym
            && let Some(sp) = bash_ops::try_resolve_bash_special(ctx, sym)
        {
            v = sp;
        }
        if let Some(ref sub) = param.subscript {
            v = apply_subscript(ctx, unit, v, sub, in_double_quotes, false, false)?;
        }
        v
    };
    let (take_word, word_id) = match &param.op {
        ParamOp::Default { colon_null, word } => (is_missing(&val, *colon_null), *word),
        ParamOp::Alternate { colon_null, word } => (!is_missing(&val, *colon_null), *word),
        _ => return Ok(None),
    };
    if !take_word {
        return Ok(None);
    }
    let frag = expand_fallback_word_fragment(ctx, unit, param, word_id, in_double_quotes)?;
    Ok(Some(frag))
}

pub(super) fn is_missing(val: &ParamVal, colon_null: bool) -> bool {
    match val {
        ParamVal::Unset => true,
        ParamVal::Scalar(s) => colon_null && s.is_empty(),
        ParamVal::Array(v) => colon_null && v.is_empty(),
        ParamVal::Assoc(p) => colon_null && p.is_empty(),
    }
}

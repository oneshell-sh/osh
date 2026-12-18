//! Extended Zsh parameter expansion operators (`::=`, `(A)`, `:|`, `:*`, `:^`, `(S)(B)(E)(N)`, `(w)/(W)`).

use osh_core::{SmallBytes, Symbol};
use osh_hir::{
    AssignScope, HirUnit, ParamExpand, ParamOp, ReplaceMode, Subscript, TrimSide, WordId,
    ZshParamFlag,
};
use osh_pattern::CompiledPattern;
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
use crate::expand::zsh_flags::{ParamVal, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Handles `${var=w}`, `${var:=w}`, `${var::=w}`, and `${(A)var=...}` array assignment.
#[expect(
    clippy::too_many_arguments,
    reason = "assignment operator needs quoting, split override, flags, and target symbol"
)]
pub(super) fn apply_assign_default_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    colon_null: bool,
    word: WordId,
    zsh_flags: &[ZshParamFlag],
    split_override: Option<bool>,
    target_sym: Option<Symbol>,
    subscript: Option<&Subscript>,
) -> Result<ParamVal, VmError> {
    let always = has_raw_flag(zsh_flags, b"::=");
    let missing = match &val {
        ParamVal::Unset => true,
        ParamVal::Scalar(s) => colon_null && s.is_empty(),
        ParamVal::Array(v) => colon_null && v.is_empty(),
        ParamVal::Assoc(p) => colon_null && p.is_empty(),
    };
    if !always && !missing {
        return Ok(val);
    }
    if has_raw_flag(zsh_flags, b"A") {
        let elems = expand_assign_array_elems(ctx, unit, word, split_override)?;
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
        if let Some(sub) = subscript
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
                Value::DenseArray(_) => {
                    if let Some(idx) = match sub {
                        Subscript::Index(a) | Subscript::IndexOrKey { arith: a, .. } => {
                            Some(eval_arith(ctx, unit, *a)?.to_int())
                        }
                        _ => None,
                    } {
                        container.set_indexed(idx, policy.array_base, fallback.clone());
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

/// Handles Zsh `${arr:|excl}`, `${arr:*inter}`, `${arr:^other}`, `${arr:^^other}`.
pub(super) fn try_apply_array_set_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    word: WordId,
    zsh_flags: &[ZshParamFlag],
    in_double_quotes: bool,
    lhs_label: Option<&str>,
) -> Result<Option<ParamVal>, VmError> {
    let op_kind = zsh_flags.iter().find_map(|f| match f {
        ZshParamFlag::Raw(r) if matches!(r.as_bytes(), b":|" | b":*" | b":^" | b":^^") => {
            Some(r.as_bytes())
        }
        _ => None,
    });
    let Some(op_bytes) = op_kind else {
        return Ok(None);
    };
    let other_name = expand_word_scalar(ctx, unit, word)?;
    if matches!(op_bytes, b":^" | b":^^") && !is_valid_zsh_ident(other_name.as_bytes()) {
        return Err(VmError::Runtime(format!(
            "not an identifier: {}",
            String::from_utf8_lossy(other_name.as_bytes())
        )));
    }
    if matches!(op_bytes, b":^" | b":^^")
        && ctx.state.policy.nounset
        && matches!(val, ParamVal::Unset)
    {
        let msg = match lhs_label {
            Some(name) => format!("{name}: parameter not set"),
            None => "parameter not set".to_owned(),
        };
        return Err(VmError::Runtime(msg));
    }
    let other_val = if let Some(sym) = ctx.state.interner.lookup(other_name.as_bytes()) {
        resolve_named(ctx, sym)?.val
    } else {
        ParamVal::Unset
    };
    if matches!(op_bytes, b":^" | b":^^")
        && ctx.state.policy.nounset
        && matches!(other_val, ParamVal::Unset)
    {
        return Err(VmError::Runtime(format!(
            "{}: parameter not set",
            String::from_utf8_lossy(other_name.as_bytes())
        )));
    }
    let other_elems: Vec<SmallBytes> = other_val.into_elements();
    let join_lhs_scalar = in_double_quotes && !has_raw_flag(zsh_flags, b"@");
    let lhs_elems: Vec<SmallBytes> = if join_lhs_scalar {
        match val {
            ParamVal::Unset => Vec::new(),
            _ => vec![join_with_ifs(ctx, val)],
        }
    } else {
        match val {
            ParamVal::Unset => Vec::new(),
            ParamVal::Scalar(s) => vec![s.clone()],
            ParamVal::Array(v) => v.clone(),
            ParamVal::Assoc(p) => p.iter().map(|(_, v)| v.clone()).collect(),
        }
    };
    let res = match op_bytes {
        b":|" => {
            let excl: FxHashSet<&[u8]> = other_elems.iter().map(SmallBytes::as_bytes).collect();
            let kept: Vec<SmallBytes> = lhs_elems
                .into_iter()
                .filter(|e| !excl.contains(e.as_bytes()))
                .collect();
            ParamVal::Array(kept)
        }
        b":*" => {
            let inter: FxHashSet<&[u8]> = other_elems.iter().map(SmallBytes::as_bytes).collect();
            let kept: Vec<SmallBytes> = lhs_elems
                .into_iter()
                .filter(|e| inter.contains(e.as_bytes()))
                .collect();
            ParamVal::Array(kept)
        }
        b":^" => {
            let n = lhs_elems.len().min(other_elems.len());
            let mut out = Vec::with_capacity(n * 2);
            for i in 0..n {
                out.push(lhs_elems[i].clone());
                out.push(other_elems[i].clone());
            }
            ParamVal::Array(out)
        }
        b":^^" => {
            if lhs_elems.is_empty() {
                ParamVal::Array(other_elems)
            } else if other_elems.is_empty() {
                ParamVal::Array(lhs_elems)
            } else {
                let n = lhs_elems.len().max(other_elems.len());
                let mut out = Vec::with_capacity(n * 2);
                for i in 0..n {
                    out.push(lhs_elems[i % lhs_elems.len()].clone());
                    out.push(other_elems[i % other_elems.len()].clone());
                }
                ParamVal::Array(out)
            }
        }
        _ => unreachable!(),
    };
    Ok(Some(res))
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

/// Applies Zsh `(S)` substring trim with `(M)` / `(B)` / `(E)` / `(N)` flags.
pub(super) fn apply_substring_trim_op(
    val: ParamVal,
    pat: &CompiledPattern,
    side: TrimSide,
    longest: bool,
    zsh_flags: &[ZshParamFlag],
    indexing: crate::expand::locale::StrIndexing,
) -> ParamVal {
    let (flag_b, flag_e, flag_n) = (
        has_raw_flag(zsh_flags, b"B"),
        has_raw_flag(zsh_flags, b"E"),
        has_raw_flag(zsh_flags, b"N"),
    );
    let (flag_m, flag_s) = (has_raw_flag(zsh_flags, b"M"), has_raw_flag(zsh_flags, b"S"));
    let is_meta_report = flag_b || flag_e || flag_n;
    let utf8 = indexing.is_utf8();

    let effective = if is_meta_report && matches!(val, ParamVal::Unset) {
        ParamVal::Scalar(SmallBytes::empty())
    } else {
        val
    };

    effective.map_strings(|s| {
        let bytes = s.as_bytes();
        let found = find_trim_span(bytes, pat, side, longest, flag_s, utf8);
        if is_meta_report {
            let Some((start_b, end_b)) = found else {
                let mut parts = Vec::new();
                let miss_len = if utf8 {
                    crate::expand::locale::utf8_char_count(bytes)
                } else {
                    bytes.len()
                };
                let miss_pos = if matches!(side, TrimSide::Prefix) {
                    (miss_len + 1).to_string()
                } else {
                    "0".to_owned()
                };
                if flag_b {
                    parts.push(SmallBytes::from(miss_pos.clone()));
                }
                if flag_e {
                    parts.push(SmallBytes::from(miss_pos));
                }
                if flag_n {
                    parts.push(SmallBytes::from("0"));
                }
                return join_with_bytes(&parts, b" ");
            };
            let (sc, ec) = if utf8 {
                let s_c = crate::expand::locale::utf8_char_count(&bytes[..start_b]);
                let m_c = crate::expand::locale::utf8_char_count(&bytes[start_b..end_b]);
                (s_c, s_c + m_c)
            } else {
                (start_b, end_b)
            };
            let mut parts = Vec::new();
            if flag_b {
                parts.push(SmallBytes::from((sc + 1).to_string()));
            }
            if flag_e {
                parts.push(SmallBytes::from((ec + 1).to_string()));
            }
            if flag_n {
                parts.push(SmallBytes::from((ec - sc).to_string()));
            }
            return join_with_bytes(&parts, b" ");
        }
        match found {
            Some((a, b)) if flag_m => SmallBytes::from_slice(&bytes[a..b]),
            Some((a, b)) => {
                let mut out = Vec::with_capacity(bytes.len() - (b - a));
                out.extend_from_slice(&bytes[..a]);
                out.extend_from_slice(&bytes[b..]);
                SmallBytes::from(out)
            }
            None if flag_m => SmallBytes::empty(),
            None => s,
        }
    })
}

fn find_trim_span(
    bytes: &[u8],
    pat: &CompiledPattern,
    side: TrimSide,
    longest: bool,
    substring: bool,
    utf8: bool,
) -> Option<(usize, usize)> {
    let pos_vec: Vec<usize> = if utf8 {
        crate::expand::locale::utf8_char_boundaries(bytes)
    } else {
        (0..=bytes.len()).collect()
    };
    let n = bytes.len();
    if !substring {
        return match side {
            TrimSide::Prefix => {
                if longest {
                    pos_vec
                        .iter()
                        .copied()
                        .rev()
                        .find(|&e| pat.is_match(&bytes[..e]))
                        .map(|e| (0, e))
                } else {
                    pos_vec
                        .iter()
                        .copied()
                        .find(|&e| pat.is_match(&bytes[..e]))
                        .map(|e| (0, e))
                }
            }
            TrimSide::Suffix => {
                if longest {
                    pos_vec
                        .iter()
                        .copied()
                        .find(|&s| pat.is_match(&bytes[s..]))
                        .map(|s| (s, n))
                } else {
                    pos_vec
                        .iter()
                        .copied()
                        .rev()
                        .find(|&s| pat.is_match(&bytes[s..]))
                        .map(|s| (s, n))
                }
            }
        };
    }
    let starts: Vec<usize> = match side {
        TrimSide::Prefix => pos_vec.clone(),
        TrimSide::Suffix => pos_vec.iter().copied().rev().collect(),
    };
    for start in starts {
        if longest {
            if let Some(end) = pos_vec
                .iter()
                .copied()
                .rev()
                .take_while(|&e| e >= start)
                .find(|&e| pat.is_match(&bytes[start..e]))
            {
                return Some((start, end));
            }
        } else if let Some(end) = pos_vec
            .iter()
            .copied()
            .skip_while(|&e| e < start)
            .find(|&e| pat.is_match(&bytes[start..e]))
        {
            return Some((start, end));
        }
    }
    None
}

/// Shortest-match replacement for `${(S)var/pat/rep}` and `${(S)var//pat/rep}`.
pub(super) fn replace_shortest(
    bytes: &[u8],
    pat: &CompiledPattern,
    rep: &[u8],
    mode: ReplaceMode,
) -> SmallBytes {
    let n = bytes.len();
    match mode {
        ReplaceMode::Prefix => {
            if let Some(end) = (0..=n).find(|&e| pat.is_match(&bytes[..e])) {
                let mut out = Vec::with_capacity(rep.len() + n - end);
                out.extend_from_slice(rep);
                out.extend_from_slice(&bytes[end..]);
                return SmallBytes::from(out);
            }
            SmallBytes::from_slice(bytes)
        }
        ReplaceMode::Suffix => {
            if let Some(start) = (0..=n).rev().find(|&s| pat.is_match(&bytes[s..])) {
                let mut out = Vec::with_capacity(start + rep.len());
                out.extend_from_slice(&bytes[..start]);
                out.extend_from_slice(rep);
                return SmallBytes::from(out);
            }
            SmallBytes::from_slice(bytes)
        }
        ReplaceMode::Whole => {
            if pat.is_match(bytes) {
                SmallBytes::from_slice(rep)
            } else {
                SmallBytes::from_slice(bytes)
            }
        }
        ReplaceMode::First => {
            for start in 0..=n {
                if let Some(end) = (start..=n).find(|&e| pat.is_match(&bytes[start..e])) {
                    let mut out = Vec::with_capacity(start + rep.len() + (n - end));
                    out.extend_from_slice(&bytes[..start]);
                    out.extend_from_slice(rep);
                    out.extend_from_slice(&bytes[end..]);
                    return SmallBytes::from(out);
                }
            }
            SmallBytes::from_slice(bytes)
        }
        ReplaceMode::All => {
            let mut out = Vec::with_capacity(n);
            let mut pos = 0usize;
            while pos <= n {
                if let Some(end) = (pos..=n).find(|&e| pat.is_match(&bytes[pos..e])) {
                    out.extend_from_slice(rep);
                    if end == pos {
                        if pos < n {
                            out.push(bytes[pos]);
                        }
                        pos += 1;
                    } else {
                        pos = end;
                    }
                } else if pos < n {
                    out.push(bytes[pos]);
                    pos += 1;
                } else {
                    break;
                }
            }
            SmallBytes::from(out)
        }
    }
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

pub(crate) fn has_raw_flag(flags: &[ZshParamFlag], needle: &[u8]) -> bool {
    flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == needle))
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
                || has_raw_flag(&p.zsh_flags, b"@")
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

pub(crate) use super::backref::{glob_to_capture_regex, replace_with_backrefs};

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

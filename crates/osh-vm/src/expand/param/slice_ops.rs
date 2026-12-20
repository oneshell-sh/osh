//! Bash/Zsh `${var:offset[:length]}` substring/subarray extraction and locale/IFS helpers.

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::{FishIndex, HirUnit, ParamExpand, ParamOp, ParamTarget, SpecialParam, Subscript};
use osh_state::{HotOptions, Value, VarFlags};

use crate::expand::bash_params::resolve_bash_param;
use osh_sys::OsWorld;

use crate::arith::{coerce_scalar_to_arith, eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::glob_ifs::{concat_segments_literal, read_ifs, split_field_by_ifs};
use crate::expand::lazy_params::resolve_arg0;
pub(crate) use crate::expand::locale::{StrIndexing, active_str_indexing};
use crate::expand::param::label::{param_label, subscript_source, warn_bad_subscript};
use crate::expand::subscript::{
    ParsedSubFlags, expand_assoc_key_word, expand_subscript_key_word, index_param_val,
    normalize_ksh_zero_idx, resolve_pos, slice_param_val, try_apply_pattern_subscript,
};
use crate::expand::zsh_flags::ParamVal;
use crate::expand::{Segment, WordFragment, combine_fragments, expand_part, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Returns the first character (or byte) of `$IFS` for joining (`"$*"`, `"${arr[@]}"` -> scalar):
/// - `IFS` unset -> `" "`
/// - `IFS=""` (set and empty) -> `""`
/// - `IFS` non-empty -> first UTF-8 character (or byte) of `$IFS`
pub(crate) fn first_ifs_sep<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> SmallBytes {
    let Some(slot) = ctx
        .state
        .interner
        .lookup(b"IFS")
        .and_then(|sym| ctx.state.scopes.get(sym, ctx.state.policy.scope_mode))
    else {
        return SmallBytes::from(" ");
    };
    let Some(val) = slot.value.as_ref() else {
        return SmallBytes::from(" ");
    };
    let scalar = val.to_scalar_bytes(b' ');
    let bytes = scalar.as_bytes();
    if bytes.is_empty() {
        return SmallBytes::empty();
    }
    let len = if active_str_indexing(ctx).is_utf8() && bytes[0] >= 0x80 {
        crate::expand::locale::decode_first_utf8_char(bytes).map_or(1, char::len_utf8)
    } else {
        1
    };
    scalar.slice(0..len)
}

/// Applies IFS word splitting to a nested parameter expansion result (Zsh Rule 9).
pub(crate) fn split_param_val_by_ifs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: ParamVal,
) -> ParamVal {
    let ifs = read_ifs(ctx);
    if ifs.is_empty() {
        return val;
    }
    let elems = match val {
        ParamVal::Unset => return ParamVal::Unset,
        other => other.into_elements(),
    };
    let mut split_fields = Vec::new();
    for elem in elems {
        let seg = vec![Segment {
            bytes: elem,
            quoted: false,
            split_eligible: true,
            glob_eligible: false,
        }];
        split_field_by_ifs(seg, &ifs, &mut split_fields);
    }
    ParamVal::Array(
        split_fields
            .iter()
            .map(|f| concat_segments_literal(f))
            .collect(),
    )
}

/// Expands a `${var:-word}` / `${var:+word}` fallback word directly into a [`WordFragment`]
/// preserving per-part quoting, tilde, glob, and split attributes.
pub(super) fn expand_fallback_word_fragment<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    word_id: osh_hir::WordId,
    in_double_quotes: bool,
) -> Result<WordFragment, VmError> {
    let force_split_quoted = param.split_override == Some(true)
        && matches!(param.op, ParamOp::Default { .. })
        && matches!(
            param.target,
            ParamTarget::Named(sym) if ctx.state.interner.try_resolve(sym) == Some(b"")
        )
        && unit.word(word_id).is_some_and(|(w, _)| {
            matches!(
                w.parts.as_slice(),
                [osh_hir::WordPart::DoubleQuoted(inner)]
                    if inner.iter().any(|p| matches!(
                        p,
                        osh_hir::WordPart::CmdSubst { .. }
                            | osh_hir::WordPart::Param(_)
                            | osh_hir::WordPart::Arith(_)
                    ))
            )
        });
    expand_fallback_word_fragment_raw(
        ctx,
        unit,
        word_id,
        in_double_quotes,
        param.split_override,
        param.glob_override,
        force_split_quoted,
    )
}

fn expand_fallback_word_fragment_raw<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: osh_hir::WordId,
    in_double_quotes: bool,
    split_override: Option<bool>,
    glob_override: Option<bool>,
    force_split_quoted: bool,
) -> Result<WordFragment, VmError> {
    let word = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0
        .clone();
    let split_unquoted = match split_override {
        Some(v) => v,
        None => !in_double_quotes && ctx.state.policy.word_split_default,
    };
    let mut quals = Vec::new();
    let mut frags = Vec::with_capacity(word.parts.len());
    for part in &word.parts {
        let part_dquotes = in_double_quotes && split_override != Some(true);
        let mut frag = expand_part(ctx, unit, part, part_dquotes, &mut quals)?;
        adjust_fallback_fragment(
            &mut frag,
            in_double_quotes,
            split_override,
            split_unquoted,
            glob_override,
            force_split_quoted,
        );
        frags.push(frag);
    }
    if frags.is_empty() && in_double_quotes {
        // `"${name[@]:-}"` is an empty word, not an empty list.
        return Ok(WordFragment::Single(vec![Segment {
            bytes: SmallBytes::empty(),
            quoted: true,
            split_eligible: false,
            glob_eligible: false,
        }]));
    }
    let fields = combine_fragments(frags);
    if fields.len() == 1 {
        Ok(WordFragment::Single(
            fields.into_iter().next().unwrap_or_default(),
        ))
    } else {
        Ok(WordFragment::Splice(fields))
    }
}

/// Expands the RHS of `${(A)var=...}` preserving per-part quoting while applying `split_override`
/// (`=`) only to unquoted segments.
pub(super) fn expand_assign_array_elems<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: osh_hir::WordId,
    split_override: Option<bool>,
) -> Result<Vec<SmallBytes>, VmError> {
    let frag = expand_fallback_word_fragment_raw(
        ctx,
        unit,
        word_id,
        false,
        split_override,
        Some(false),
        false,
    )?;
    let fields = combine_fragments(vec![frag]);
    let ifs = read_ifs(ctx);
    let mut after_split = Vec::with_capacity(fields.len());
    for field in fields {
        split_field_by_ifs(field, &ifs, &mut after_split);
    }
    Ok(after_split
        .iter()
        .map(|f| concat_segments_literal(f))
        .collect())
}

fn adjust_fallback_fragment(
    frag: &mut WordFragment,
    in_double_quotes: bool,
    split_override: Option<bool>,
    split_unquoted: bool,
    glob_override: Option<bool>,
    force_split_quoted: bool,
) {
    let adjust_seg = |seg: &mut Segment| {
        if in_double_quotes {
            seg.glob_eligible = false;
            seg.split_eligible =
                (force_split_quoted || !seg.quoted) && split_override == Some(true);
            return;
        }
        if split_override == Some(false) {
            seg.split_eligible = false;
        } else if (force_split_quoted || !seg.quoted) && split_unquoted {
            seg.split_eligible = true;
        }
        if let Some(g) = glob_override
            && (g || !seg.quoted)
        {
            seg.glob_eligible = g;
        }
    };
    match frag {
        WordFragment::Single(segs) => {
            for s in segs {
                adjust_seg(s);
            }
        }
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
            for item in items {
                for s in item {
                    adjust_seg(s);
                }
            }
        }
    }
}

/// Joins `val` into a scalar using `first_ifs_sep(ctx)`.
pub(crate) fn join_with_ifs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: &ParamVal,
) -> SmallBytes {
    let sep = first_ifs_sep(ctx);
    val.to_scalar(sep.as_bytes())
}

/// Evaluates `${var:offset[:length]}`.
pub(super) fn apply_colon_slice<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    mut val: ParamVal,
) -> Result<ParamVal, VmError> {
    // In Zsh/Bash, `${*:offset:len}` and `${@:offset:len}` include `$0` at offset 0.
    let is_positional_all = matches!(
        param.target,
        ParamTarget::Special(SpecialParam::AllStar | SpecialParam::AllAt)
    );
    if is_positional_all {
        let mut with_zero = Vec::new();
        with_zero.push(resolve_arg0(ctx));
        with_zero.extend(val.into_elements());
        val = ParamVal::Array(with_zero);
    } else if let Some(sparse_sym) =
        crate::expand::bash_ops::sparse_array_slice_target_sym(ctx, param)
    {
        let (offset, length) = eval_colon_slice_args(ctx, unit, param)?;
        return crate::expand::bash_ops::slice_sparse_offset_len(ctx, sparse_sym, offset, length);
    } else if ctx.state.policy.array_base == ArrayBase::ZeroBased
        && param.subscript.is_none()
        && matches!(param.target, ParamTarget::Named(_))
    {
        // Under `KSH_ARRAYS` / `emulate sh`, bare `${a:0:2}` slices `a[0]` as a scalar.
        let target_sym = match param.target {
            ParamTarget::Named(sym) => Some(sym),
            _ => None,
        };
        val = crate::expand::bash_ops::decay_bare_zero_based_array(ctx, target_sym, val);
    }

    let (offset, length) = eval_colon_slice_args(ctx, unit, param)?;
    let indexing = active_str_indexing(ctx);
    slice_offset_len(val, offset, length, indexing)
}

pub(super) type ParamTypeMeta = (osh_state::Value, osh_state::VarFlags, bool);

/// Normalizes Zsh `#`, `%`, and `#%` anchor prefixes in `${var//pat/rep}` and `${var/#%pat/rep}`.
pub(super) fn normalize_replace_anchors(
    mode: osh_hir::ReplaceMode,
    pat: &[u8],
) -> (osh_hir::ReplaceMode, &[u8]) {
    match mode {
        osh_hir::ReplaceMode::All => {
            if let Some(rest) = pat.strip_prefix(b"#%") {
                (osh_hir::ReplaceMode::Whole, rest)
            } else if let Some(rest) = pat.strip_prefix(b"#") {
                (osh_hir::ReplaceMode::Prefix, rest)
            } else if let Some(rest) = pat.strip_prefix(b"%") {
                (osh_hir::ReplaceMode::Suffix, rest)
            } else {
                (mode, pat)
            }
        }
        osh_hir::ReplaceMode::Prefix => {
            if let Some(rest) = pat.strip_prefix(b"%") {
                (osh_hir::ReplaceMode::Whole, rest)
            } else {
                (mode, pat)
            }
        }
        _ => (mode, pat),
    }
}

fn eval_colon_slice_args<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
) -> Result<(i64, Option<i64>), VmError> {
    match &param.op {
        ParamOp::Slice { offset, length } => {
            let mut eval = |id| match eval_arith(ctx, unit, id) {
                Ok(val) => Ok(val.to_int()),
                Err(VmError::Arith(msg)) if ctx.state.policy.dialect != DialectId::Zsh => {
                    let label = param_label(ctx.state, unit, None, param).unwrap_or_default();
                    Err(VmError::Arith(format!("{label}: {msg}")))
                }
                Err(err) => Err(err),
            };
            let off = eval(*offset)?;
            Ok((off, length.map(eval).transpose()?))
        }
        ParamOp::SliceText(wid) => {
            let raw = expand_word_scalar(ctx, unit, *wid)?;
            let bytes = raw.as_bytes();
            let (off_bytes, len_opt) = split_slice_colon(bytes);
            let off_trim = trim_ascii_ws(off_bytes);
            let off = if off_trim.is_empty() {
                0
            } else {
                coerce_scalar_to_arith(ctx, off_trim, 0)?.to_int()
            };
            let len = match len_opt {
                None => None,
                Some(lb) => {
                    if lb.is_empty() {
                        return Err(VmError::Runtime("unrecognized modifier".to_owned()));
                    }
                    let lt = trim_ascii_ws(lb);
                    if lt.is_empty() {
                        Some(0)
                    } else {
                        Some(coerce_scalar_to_arith(ctx, lt, 0)?.to_int())
                    }
                }
            };
            Ok((off, len))
        }
        _ => Ok((0, None)),
    }
}

fn split_slice_colon(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => return (&bytes[..i], Some(&bytes[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    (bytes, None)
}

fn trim_ascii_ws(b: &[u8]) -> &[u8] {
    b.trim_ascii()
}

fn resolve_offset_bounds(
    total_len: usize,
    offset: i64,
    length: Option<i64>,
) -> Result<(usize, usize), VmError> {
    let total = total_len as i64;
    let start = if offset < 0 {
        (total + offset).max(0) as usize
    } else {
        (offset as usize).min(total_len)
    };
    let end = match length {
        None => total_len,
        Some(len) if len >= 0 => start.saturating_add(len as usize).min(total_len),
        Some(neg) => {
            let target = total + neg;
            if target < start as i64 {
                return Err(VmError::Runtime(format!(
                    "substring expression: {target} < {start}"
                )));
            }
            (target as usize).min(total_len)
        }
    };
    Ok((start, end))
}

fn slice_offset_len(
    val: ParamVal,
    offset: i64,
    length: Option<i64>,
    indexing: StrIndexing,
) -> Result<ParamVal, VmError> {
    match val {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => {
            if indexing.is_utf8()
                && let Ok(text) = s.as_str()
            {
                let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                let char_len = offsets.len();
                let (start, end) = resolve_offset_bounds(char_len, offset, length)?;
                if start >= end {
                    return Ok(ParamVal::Scalar(SmallBytes::empty()));
                }
                let b_start = offsets[start];
                let b_end = if end >= char_len {
                    text.len()
                } else {
                    offsets[end]
                };
                return Ok(ParamVal::Scalar(s.slice(b_start..b_end)));
            }
            let len = s.len();
            let (start, end) = resolve_offset_bounds(len, offset, length)?;
            if start >= end {
                Ok(ParamVal::Scalar(SmallBytes::empty()))
            } else {
                Ok(ParamVal::Scalar(s.slice(start..end)))
            }
        }
        ParamVal::Array(v) => {
            let (start, end) = resolve_offset_bounds(v.len(), offset, length)?;
            if start >= end {
                Ok(ParamVal::Array(Vec::new()))
            } else {
                Ok(ParamVal::Array(v[start..end].to_vec()))
            }
        }
        ParamVal::Assoc(pairs) => {
            let vals: Vec<SmallBytes> = pairs.into_iter().map(|(_, v)| v).collect();
            let (start, end) = resolve_offset_bounds(vals.len(), offset, length)?;
            if start >= end {
                Ok(ParamVal::Array(Vec::new()))
            } else {
                Ok(ParamVal::Array(vals[start..end].to_vec()))
            }
        }
    }
}

pub(super) fn apply_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    sub: &Subscript,
    in_double_quotes: bool,
    wants_keys: bool,
    wants_values: bool,
) -> Result<ParamVal, VmError> {
    let base = ctx.state.policy.array_base;
    let ksh_zero = ctx.state.hot_opt(HotOptions::KSH_ZERO_SUBSCRIPT);
    // Bash treats a scalar as an array with one element; elsewhere subscripts select characters.
    let val = match val {
        ParamVal::Scalar(s)
            if ctx.state.policy.dialect == DialectId::Bash
                && !matches!(sub, Subscript::At | Subscript::Star) =>
        {
            ParamVal::Array(vec![s])
        }
        val => val,
    };
    match sub {
        Subscript::At => Ok(val),
        Subscript::Star => {
            if in_double_quotes && !matches!(val, ParamVal::Unset) {
                Ok(ParamVal::Scalar(join_with_ifs(ctx, &val)))
            } else {
                Ok(val)
            }
        }
        Subscript::Key(w) => {
            if let Some(matched) =
                try_apply_pattern_subscript(ctx, unit, &val, *w, wants_keys, wants_values)?
            {
                return Ok(matched);
            }
            let key = expand_assoc_key_word(ctx, unit, *w)?;
            match val {
                ParamVal::Assoc(pairs) => Ok(lookup_assoc_pairs(pairs, key.as_bytes())),
                other => {
                    let idx = normalize_ksh_zero_idx(
                        coerce_scalar_to_arith(ctx, key.as_bytes(), 0)?.to_int(),
                        base,
                        ksh_zero,
                    );
                    Ok(index_param_val(other, idx, base, active_str_indexing(ctx)))
                }
            }
        }
        Subscript::Index(a) => match val {
            ParamVal::Assoc(pairs) => {
                let key = eval_assoc_key(ctx, unit, *a)?;
                Ok(lookup_assoc_pairs(pairs, key.as_bytes()))
            }
            other => {
                let idx =
                    normalize_ksh_zero_idx(eval_arith(ctx, unit, *a)?.to_int(), base, ksh_zero);
                Ok(index_param_val(other, idx, base, active_str_indexing(ctx)))
            }
        },
        Subscript::IndexOrKey { arith, key } => match val {
            ParamVal::Assoc(pairs) => {
                let k = expand_assoc_key_word(ctx, unit, *key)?;
                Ok(lookup_assoc_pairs(pairs, k.as_bytes()))
            }
            other => {
                let idx =
                    normalize_ksh_zero_idx(eval_arith(ctx, unit, *arith)?.to_int(), base, ksh_zero);
                Ok(index_param_val(other, idx, base, active_str_indexing(ctx)))
            }
        },
        Subscript::Slice {
            start,
            end,
            raw_key,
        } => {
            if let Some(key_w) = raw_key {
                if let ParamVal::Assoc(pairs) = val {
                    let k = expand_assoc_key_word(ctx, unit, *key_w)?;
                    return Ok(lookup_assoc_pairs(pairs, k.as_bytes()));
                }
                if let Some(matched) =
                    try_apply_pattern_subscript(ctx, unit, &val, *key_w, wants_keys, wants_values)?
                {
                    return Ok(matched);
                }
            }
            let s_idx = eval_arith(ctx, unit, *start)?.to_int();
            let e_idx = match end {
                Some(e) => Some(eval_arith(ctx, unit, *e)?.to_int()),
                None => None,
            };
            Ok(slice_param_val(
                val,
                s_idx,
                e_idx,
                base,
                active_str_indexing(ctx),
            ))
        }
        Subscript::Fish(indices) => {
            let elems = val.into_elements();
            let mut out = Vec::new();
            for item in indices {
                match item {
                    FishIndex::Single(a) => {
                        let idx = eval_arith(ctx, unit, *a)?.to_int();
                        if let Some(pos) = resolve_pos(idx, elems.len(), ArrayBase::OneBased) {
                            out.push(elems[pos].clone());
                        }
                    }
                    FishIndex::Range { start, end } => {
                        let s = match start {
                            Some(a) => eval_arith(ctx, unit, *a)?.to_int(),
                            None => 1,
                        };
                        let e = match end {
                            Some(a) => eval_arith(ctx, unit, *a)?.to_int(),
                            None => elems.len() as i64,
                        };
                        if let (Some(sp), Some(ep)) = (
                            resolve_pos(s, elems.len(), ArrayBase::OneBased),
                            resolve_pos(e, elems.len(), ArrayBase::OneBased),
                        ) && sp <= ep
                        {
                            out.extend(elems[sp..=ep].iter().cloned());
                        }
                    }
                }
            }
            Ok(ParamVal::Array(out))
        }
    }
}

pub(crate) fn lookup_assoc_pairs(pairs: Vec<(SmallBytes, SmallBytes)>, key: &[u8]) -> ParamVal {
    for (k, v) in pairs {
        if k.as_bytes() == key {
            return ParamVal::Scalar(v);
        }
    }
    ParamVal::Unset
}

/// O(1) direct subscript lookup on `ScopeStack`-stored `AssocArray` and `DenseArray` values,
/// avoiding deep cloning of large hash maps/arrays (e.g., `$_comps[$key]`, `$ZSH_HIGHLIGHT_STYLES[$key]`).
pub(crate) fn try_resolve_direct_scope_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    param: &ParamExpand,
) -> Result<Option<ParamVal>, VmError> {
    /// What the subscript selects from.
    #[derive(Copy, Clone, Eq, PartialEq)]
    enum Container {
        Assoc,
        Dense,
        Sparse,
        /// A scalar or nothing, which Bash treats as an array with one element or none.
        Text,
    }
    let Some(sub) = &param.subscript else {
        return Ok(None);
    };
    let is_bash = ctx.state.policy.dialect == DialectId::Bash;
    let container = match ctx.state.scopes.try_get(sym, ctx.state.policy.scope_mode)? {
        Some(slot) => match slot.value.as_ref() {
            Some(Value::AssocArray(_)) => {
                if ctx.state.interner.try_resolve(sym) == Some(b"sysparams") {
                    return Ok(None);
                }
                Container::Assoc
            }
            Some(Value::DenseArray(_)) => Container::Dense,
            Some(Value::SparseArray(_)) => Container::Sparse,
            None if is_bash && slot.flags.contains(VarFlags::ASSOC) => Container::Assoc,
            _ if is_bash => Container::Text,
            _ => return Ok(None),
        },
        None if is_bash => {
            let name = ctx.state.interner.resolve_small(sym).clone();
            if !matches!(resolve_bash_param(ctx, name.as_bytes()), ParamVal::Unset) {
                return Ok(None);
            }
            Container::Text
        }
        None => return Ok(None),
    };
    if container == Container::Assoc {
        let key = match sub {
            Subscript::Index(a) => eval_assoc_key(ctx, unit, *a)?,
            Subscript::IndexOrKey { key, .. } => expand_assoc_key_word(ctx, unit, *key)?,
            Subscript::Slice {
                raw_key: Some(key), ..
            } => expand_assoc_key_word(ctx, unit, *key)?,
            Subscript::Key(w) => {
                let (flags, k) = expand_subscript_key_word(ctx, unit, *w)?;
                if flags.as_ref().is_some_and(ParsedSubFlags::has_mode) {
                    return Ok(None);
                }
                k
            }
            Subscript::At
            | Subscript::Star
            | Subscript::Slice { raw_key: None, .. }
            | Subscript::Fish(_) => return Ok(None),
        };
        let mode = ctx.state.policy.scope_mode;
        let found = match ctx.state.scopes.try_get(sym, mode)? {
            Some(slot) => match slot.value.as_ref() {
                Some(Value::AssocArray(map)) => map.get(key.as_bytes()).cloned(),
                None => None,
                _ => return Ok(None),
            },
            None => return Ok(None),
        };
        return Ok(Some(found.map_or(ParamVal::Unset, ParamVal::Scalar)));
    }

    if ctx.state.hot_opt(HotOptions::KSH_ZERO_SUBSCRIPT) {
        return Ok(None);
    }
    let idx = match sub {
        Subscript::Index(a) | Subscript::IndexOrKey { arith: a, .. } => {
            eval_arith(ctx, unit, *a)?.to_int()
        }
        Subscript::Key(w) if container != Container::Dense => {
            let k = expand_word_scalar(ctx, unit, *w)?;
            coerce_scalar_to_arith(ctx, k.as_bytes(), 0)?.to_int()
        }
        _ => return Ok(None),
    };
    let mode = ctx.state.policy.scope_mode;
    let base = ctx.state.policy.array_base;
    let value = ctx.state.scopes.try_get(sym, mode)?;
    let (is_valid, found) = match value.and_then(|slot| slot.value.as_ref()) {
        Some(Value::DenseArray(elems)) => {
            let pos = resolve_pos(idx, elems.len(), base);
            (true, pos.and_then(|pos| elems.get(pos).cloned()))
        }
        Some(Value::SparseArray(map)) => {
            let key = osh_state::resolve_sparse_index(idx, map, base);
            (key.is_some(), key.and_then(|key| map.get(&key).cloned()))
        }
        Some(Value::AssocArray(_)) => return Ok(None),
        Some(text) => (idx >= 0, (idx == 0).then(|| text.to_scalar_bytes(b' '))),
        None => (idx >= 0, None),
    };
    if !is_valid {
        if matches!(param.op, ParamOp::Length) {
            let source = subscript_source(ctx.state, unit, sub);
            let source = String::from_utf8_lossy(source.as_bytes());
            return Err(VmError::Runtime(format!("[{source}]: bad array subscript")));
        }
        let name = ctx.state.interner.resolve_small(sym).clone();
        warn_bad_subscript(ctx.state, ctx.world, name.as_bytes());
    }
    Ok(Some(found.map_or(ParamVal::Unset, ParamVal::Scalar)))
}

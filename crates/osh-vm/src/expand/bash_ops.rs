//! Bash 5.x runtime parameter expansion operators, transformations (`@Q`/`@E`/`@P`/`@U`/`@u`/`@L`/`@a`/`@A`),
//! `${!prefix*}`/`${!prefix@}`, pattern-filtered case modification and subscripted indirect expansion.

pub(crate) mod transform;

pub(crate) use transform::apply_bash_transform;

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::{CaseMode, HirUnit, WordId};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::ScopeCell;
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::expand_word_pattern;
use crate::expand::param::slice_ops::{StrIndexing, active_str_indexing, lookup_assoc_pairs};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Returns the final nameref target string (`x` or `a[1]`) if `sym` is a Bash nameref.
/// Follows nameref chains (up to 64 hops) matching GNU bash 5.3 `${!r}` even when unset.
pub(crate) fn try_eval_bash_nameref_name<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> Option<ParamVal> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return None;
    }
    let mode = ctx.state.policy.scope_mode;
    let (mut target, mut sub, _) = ctx.state.scopes.lookup_nameref_direct(sym, mode)?;
    if ctx.state.scopes.is_empty_nameref_target(target) {
        return None;
    }
    for _ in 0..64 {
        if sub.is_some() {
            break;
        }
        let Some((next_target, next_sub, _)) = ctx.state.scopes.lookup_nameref_direct(target, mode)
        else {
            break;
        };
        if ctx.state.scopes.is_empty_nameref_target(next_target) {
            break;
        }
        target = next_target;
        sub = next_sub;
    }
    let name = ctx.state.interner.try_resolve(target)?;
    let out = match sub {
        Some(s) => {
            let mut buf = Vec::with_capacity(name.len() + s.len() + 2);
            buf.extend_from_slice(name);
            buf.push(b'[');
            buf.extend_from_slice(s.as_bytes());
            buf.push(b']');
            SmallBytes::from(buf)
        }
        None => SmallBytes::from_slice(name),
    };
    Some(ParamVal::Scalar(out))
}

/// Evaluates `${!a[@]}` / `${!a[*]}` keys, preserving real sparse keys for `Value::SparseArray`.
pub(crate) fn eval_param_keys<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: ParamVal,
    target_sym: Option<Symbol>,
) -> ParamVal {
    if let Some(sym) = target_sym
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(osh_state::Value::SparseArray(map)) = slot.value.as_ref()
    {
        return ParamVal::Array(
            map.keys()
                .map(|k| SmallBytes::from(k.to_string()))
                .collect(),
        );
    }
    match val {
        ParamVal::Assoc(pairs) => ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect()),
        ParamVal::Array(v) => {
            let start = usize::from(ctx.state.policy.array_base == ArrayBase::OneBased);
            ParamVal::Array(
                (start..start + v.len())
                    .map(|i| SmallBytes::from(i.to_string()))
                    .collect(),
            )
        }
        _ => ParamVal::Array(Vec::new()),
    }
}

/// Decays a bare reference to a zero-based array (`$a`, `${#a}`) to element 0. For an associative
/// array that is the value of the key `0` in Bash and the first value in Zsh.
pub(crate) fn decay_bare_zero_based_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    target_sym: Option<Symbol>,
    val: ParamVal,
) -> ParamVal {
    let is_bash = ctx.state.policy.dialect == DialectId::Bash;
    let elems = match val {
        ParamVal::Array(elems) => elems,
        ParamVal::Assoc(pairs) if is_bash => return lookup_assoc_pairs(pairs, b"0"),
        assoc @ ParamVal::Assoc(_) => assoc.into_elements(),
        other => return other,
    };
    if let Some(sym) = target_sym
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(osh_state::Value::SparseArray(map)) = slot.value.as_ref()
    {
        return map
            .get(&0)
            .cloned()
            .map_or(ParamVal::Unset, ParamVal::Scalar);
    }
    match elems.into_iter().next() {
        Some(first) => ParamVal::Scalar(first),
        None if is_bash => ParamVal::Unset,
        None => ParamVal::Scalar(SmallBytes::empty()),
    }
}

/// Resolves a subscripted nameref target (`declare -n r='a[1]'`) to its element value.
pub(crate) fn resolve_nameref_subscript_val<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    target_sym: Symbol,
    sub_raw: &[u8],
) -> Result<ParamVal, VmError> {
    let mode = ctx.state.policy.scope_mode;
    let base = ctx.state.policy.array_base;
    if matches!(sub_raw, b"@" | b"*") {
        let val = ctx
            .state
            .scopes
            .try_get(target_sym, mode)?
            .and_then(|s| s.value.clone());
        return Ok(match val {
            Some(osh_state::Value::AssocArray(map)) => {
                let mut pairs: Vec<(SmallBytes, SmallBytes)> =
                    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                osh_state::sort_assoc_pairs_bash(&mut pairs);
                ParamVal::Assoc(pairs)
            }
            Some(osh_state::Value::SparseArray(map)) => {
                ParamVal::Array(map.into_values().collect())
            }
            Some(osh_state::Value::DenseArray(elems)) => ParamVal::Array(elems),
            Some(other) => ParamVal::Array(vec![other.to_scalar_bytes(b' ')]),
            None => ParamVal::Array(Vec::new()),
        });
    }
    let kind = ctx
        .state
        .scopes
        .try_get(target_sym, mode)?
        .and_then(|s| s.value.as_ref())
        .map(|v| match v {
            osh_state::Value::AssocArray(_) => 0u8,
            osh_state::Value::SparseArray(_) => 1u8,
            _ => 2u8,
        });
    match kind {
        None => {
            let expanded;
            let eff_sub = if ctx.state.policy.dialect == DialectId::Bash
                && ctx.state.get_bash_shopt("array_expand_once") != Some(true)
                && (sub_raw.contains(&b'$') || sub_raw.contains(&b'`'))
            {
                expanded =
                    ctx.host
                        .expand_text(ctx.state, ctx.world, SmallBytes::from_slice(sub_raw))?;
                expanded.as_bytes()
            } else {
                sub_raw
            };
            let _ = if eff_sub.contains(&b'=') || eff_sub.contains(&b'+') || eff_sub.contains(&b'-')
            {
                ctx.host.eval_arith(ctx.state, ctx.world, eff_sub)?
            } else {
                coerce_scalar_to_arith(ctx, eff_sub, 0)?
            };
            Ok(ParamVal::Unset)
        }
        Some(0) => Ok(ctx
            .state
            .scopes
            .try_get(target_sym, mode)?
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(sub_raw))
            .map_or(ParamVal::Unset, ParamVal::Scalar)),
        Some(2) => {
            let expanded;
            let eff_sub = if ctx.state.policy.dialect == DialectId::Bash
                && ctx.state.get_bash_shopt("array_expand_once") != Some(true)
                && (sub_raw.contains(&b'$') || sub_raw.contains(&b'`'))
            {
                expanded =
                    ctx.host
                        .expand_text(ctx.state, ctx.world, SmallBytes::from_slice(sub_raw))?;
                expanded.as_bytes()
            } else {
                sub_raw
            };
            let idx =
                if eff_sub.contains(&b'=') || eff_sub.contains(&b'+') || eff_sub.contains(&b'-') {
                    ctx.host.eval_arith(ctx.state, ctx.world, eff_sub)?.to_int()
                } else {
                    coerce_scalar_to_arith(ctx, eff_sub, 0)?.to_int()
                };
            if idx != 0 {
                return Ok(ParamVal::Unset);
            }
            Ok(ctx
                .state
                .scopes
                .try_get(target_sym, mode)?
                .and_then(|s| s.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
                .map_or(ParamVal::Unset, ParamVal::Scalar))
        }
        Some(_) => {
            let expanded;
            let eff_sub = if ctx.state.policy.dialect == DialectId::Bash
                && ctx.state.get_bash_shopt("array_expand_once") != Some(true)
                && (sub_raw.contains(&b'$') || sub_raw.contains(&b'`'))
            {
                expanded =
                    ctx.host
                        .expand_text(ctx.state, ctx.world, SmallBytes::from_slice(sub_raw))?;
                expanded.as_bytes()
            } else {
                sub_raw
            };
            let idx =
                if eff_sub.contains(&b'=') || eff_sub.contains(&b'+') || eff_sub.contains(&b'-') {
                    ctx.host.eval_arith(ctx.state, ctx.world, eff_sub)?.to_int()
                } else {
                    coerce_scalar_to_arith(ctx, eff_sub, 0)?.to_int()
                };
            Ok(ctx
                .state
                .scopes
                .try_get(target_sym, mode)?
                .and_then(|s| s.value.as_ref())
                .and_then(|v| v.get_indexed(idx, base))
                .map_or(ParamVal::Unset, ParamVal::Scalar))
        }
    }
}

/// Returns `Some(sym)` when `target` is `${arr[@]}` / `${arr[*]}` backed by `Value::SparseArray`.
pub(crate) fn sparse_array_slice_target_sym<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    param: &osh_hir::ParamExpand,
) -> Option<Symbol> {
    if !matches!(
        param.subscript,
        Some(osh_hir::Subscript::At | osh_hir::Subscript::Star)
    ) {
        return None;
    }
    let osh_hir::ParamTarget::Named(sym) = param.target else {
        return None;
    };
    let slot = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)?;
    matches!(slot.value, Some(osh_state::Value::SparseArray(_))).then_some(sym)
}

/// Evaluates Bash sparse-array `${arr[@]:offset[:length]}` slicing by key threshold.
pub(crate) fn slice_sparse_offset_len<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
    offset: i64,
    length: Option<i64>,
) -> Result<ParamVal, VmError> {
    let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode) else {
        return Ok(ParamVal::Array(Vec::new()));
    };
    let Some(osh_state::Value::SparseArray(map)) = slot.value.as_ref() else {
        return Ok(ParamVal::Array(Vec::new()));
    };
    let start_key = if offset < 0 {
        let max_plus_1 = map.keys().next_back().map_or(0, |&k| k + 1) as i64;
        let resolved = max_plus_1 + offset;
        if resolved < 0 {
            return Ok(ParamVal::Array(Vec::new()));
        }
        resolved as usize
    } else {
        offset as usize
    };
    let iter = map.range(start_key..).map(|(_, v)| v.clone());
    let elems: Vec<SmallBytes> = match length {
        None => iter.collect(),
        Some(len) if len >= 0 => iter.take(len as usize).collect(),
        Some(neg) => {
            return Err(VmError::Runtime(format!("substring expression < 0: {neg}")));
        }
    };
    Ok(ParamVal::Array(elems))
}

/// Evaluates Bash `${!prefix*}` and `${!prefix@}` variable-name prefix expansion.
pub(crate) fn names_with_prefix<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    prefix: Symbol,
) -> ParamVal {
    let prefix = ctx.state.interner.try_resolve(prefix).unwrap_or(b"");
    let mut names: Vec<SmallBytes> = Vec::new();
    for frame in &ctx.state.scopes.frames {
        for (name, cell) in frame.cells() {
            let is_set = match cell {
                ScopeCell::Slot(slot) => slot.value.is_some(),
                ScopeCell::Nameref { .. } => true,
                ScopeCell::UnsetShadow => false,
            };
            if is_set
                && let Some(name) = ctx.state.interner.try_resolve(name)
                && name.starts_with(prefix)
            {
                names.push(SmallBytes::from_slice(name));
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    ParamVal::Array(names)
}

/// Applies Bash `${var^pat}`, `${var^^pat}`, `${var,pat}`, `${var,,pat}`, `${var~pat}`, `${var~~pat}`
/// with optional single-character glob pattern filtering.
pub(crate) fn apply_bash_case_mod<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    mode: CaseMode,
    pattern: Option<WordId>,
) -> Result<ParamVal, VmError> {
    let indexing = active_str_indexing(ctx);
    let compiled = if let Some(pat_id) = pattern {
        let pat_bytes = expand_word_pattern(ctx, unit, pat_id)?;
        Some(
            compile_pattern_bytes(
                pat_bytes.as_bytes(),
                PatternOpts::of(&ctx.state.syntax, false),
            )
            .with_multibyte(indexing.is_utf8()),
        )
    } else {
        None
    };

    let first_only = matches!(
        mode,
        CaseMode::UpperFirst | CaseMode::LowerFirst | CaseMode::ToggleFirst
    );
    Ok(
        val.map_strings(|s| {
            transform_case_string(s, mode, first_only, compiled.as_ref(), indexing)
        }),
    )
}

pub(super) fn transform_case_string(
    s: SmallBytes,
    mode: CaseMode,
    first_only: bool,
    pat: Option<&osh_pattern::CompiledPattern>,
    indexing: StrIndexing,
) -> SmallBytes {
    if s.is_empty() {
        return s;
    }
    if pat.is_none() && !indexing.is_utf8() {
        return crate::expand::modifiers::apply_case_mod(s, mode);
    }
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        let mut out = String::with_capacity(text.len());
        let mut char_buf = [0u8; 4];
        for (idx, ch) in text.chars().enumerate() {
            let should_check = !first_only || idx == 0;
            let matches = should_check
                && pat.is_none_or(|p| {
                    let encoded = ch.encode_utf8(&mut char_buf);
                    p.is_match(encoded.as_bytes())
                });
            if matches {
                match mode {
                    CaseMode::UpperFirst | CaseMode::UpperAll => {
                        for uc in ch.to_uppercase() {
                            out.push(uc);
                        }
                    }
                    CaseMode::LowerFirst | CaseMode::LowerAll => {
                        for lc in ch.to_lowercase() {
                            out.push(lc);
                        }
                    }
                    CaseMode::ToggleFirst | CaseMode::ToggleAll => {
                        if ch.is_lowercase() {
                            for uc in ch.to_uppercase() {
                                out.push(uc);
                            }
                        } else if ch.is_uppercase() {
                            for lc in ch.to_lowercase() {
                                out.push(lc);
                            }
                        } else {
                            out.push(ch);
                        }
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return SmallBytes::from(out);
    }

    let mut bytes = s.as_bytes().to_vec();
    for (idx, b) in bytes.iter_mut().enumerate() {
        if first_only && idx > 0 {
            break;
        }
        let matches = pat.is_none_or(|p| p.is_match(&[*b]));
        if matches {
            match mode {
                CaseMode::UpperFirst | CaseMode::UpperAll => b.make_ascii_uppercase(),
                CaseMode::LowerFirst | CaseMode::LowerAll => b.make_ascii_lowercase(),
                CaseMode::ToggleFirst | CaseMode::ToggleAll => {
                    if b.is_ascii_lowercase() {
                        b.make_ascii_uppercase();
                    } else if b.is_ascii_uppercase() {
                        b.make_ascii_lowercase();
                    }
                }
            }
        }
    }
    SmallBytes::from(bytes)
}

/// Normalizes Zsh `#`, `%`, and `#%` anchor prefixes in `${var//pat/rep}` and `${var/#%pat/rep}`.
pub(crate) fn normalize_replace_anchors(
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

/// Expands a scalar word in Bash assignment / fallback contexts, joining `$@` / `${arr[@]}`
/// with spaces while joining `$*` / `${arr[*]}` with the first byte of `$IFS`.
pub(crate) fn expand_bash_word_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return crate::expand::expand_word_scalar(ctx, unit, word_id);
    }
    let Some((word, _)) = unit.word(word_id) else {
        return crate::expand::expand_word_scalar(ctx, unit, word_id);
    };
    let parts = word.parts.clone();
    if parts.len() == 1
        && let osh_hir::WordPart::Param(p) = &parts[0]
    {
        return crate::expand::expand_param_scalar(ctx, unit, p);
    }
    let has_param = parts.iter().any(part_has_param);
    if !has_param {
        return crate::expand::expand_word_scalar(ctx, unit, word_id);
    }
    let sep = crate::expand::param::slice_ops::first_ifs_sep(ctx);
    let mut qualifiers = Vec::new();
    let mut buf = Vec::new();
    for part in &parts {
        match part {
            osh_hir::WordPart::DoubleQuoted(inner) => {
                for sub in inner {
                    let frag = crate::expand::expand_part(ctx, unit, sub, true, &mut qualifiers)?;
                    let elem_sep = if matches!(
                        sub,
                        osh_hir::WordPart::Param(p)
                            if crate::expand::param::keeps_elements_in_dquotes(unit, p)
                    ) {
                        b" ".as_slice()
                    } else {
                        sep.as_bytes()
                    };
                    crate::expand::append_fragment_scalar(&frag, elem_sep, &mut buf);
                }
            }
            other => {
                let frag = crate::expand::expand_part(ctx, unit, other, true, &mut qualifiers)?;
                let elem_sep = if matches!(
                    other,
                    osh_hir::WordPart::Param(p)
                        if crate::expand::param::keeps_elements_in_dquotes(unit, p)
                ) {
                    b" ".as_slice()
                } else {
                    sep.as_bytes()
                };
                crate::expand::append_fragment_scalar(&frag, elem_sep, &mut buf);
            }
        }
    }
    Ok(SmallBytes::from(buf))
}

fn part_has_param(part: &osh_hir::WordPart) -> bool {
    match part {
        osh_hir::WordPart::Param(_) => true,
        osh_hir::WordPart::DoubleQuoted(inner) => inner.iter().any(part_has_param),
        _ => false,
    }
}

/// Expands a Bash trim/replace pattern word, joining unquoted `$*` / `${arr[*]}` with `first_ifs_sep`.
pub(crate) fn expand_bash_trim_pattern<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return expand_word_pattern(ctx, unit, word_id);
    }
    let Some((word, _)) = unit.word(word_id) else {
        return expand_word_pattern(ctx, unit, word_id);
    };
    let word = word.clone();
    let mut qualifiers = Vec::new();
    let mut out = Vec::new();
    for part in &word.parts {
        let frag = crate::expand::expand_part(ctx, unit, part, false, &mut qualifiers)?;
        if let osh_hir::WordPart::Param(p) = part
            && !crate::expand::param::preserves_array_in_dquotes(unit, p)
            && let crate::expand::WordFragment::Splice(items) = &frag
        {
            let sep = crate::expand::param::slice_ops::first_ifs_sep(ctx);
            for (idx, segs) in items.iter().enumerate() {
                if idx > 0 {
                    out.extend_from_slice(sep.as_bytes());
                }
                for s in segs {
                    if !s.glob_eligible {
                        osh_pattern::escape_pattern_bytes(s.bytes.as_bytes(), &mut out);
                    } else {
                        out.extend_from_slice(s.bytes.as_bytes());
                    }
                }
            }
            continue;
        }
        crate::expand::append_fragment_pattern(&frag, &mut out);
    }
    Ok(SmallBytes::from(out))
}

pub(crate) fn eval_colon_slice_args<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &osh_hir::ParamExpand,
) -> Result<(i64, Option<i64>, Option<String>), VmError> {
    match &param.op {
        osh_hir::ParamOp::Slice { offset, length } => {
            let mut eval = |id| match crate::arith::eval_arith(ctx, unit, id) {
                Ok(val) => Ok(val.to_int()),
                Err(VmError::Arith(msg)) if ctx.state.policy.dialect != DialectId::Zsh => {
                    let label =
                        crate::expand::param::label::param_label(ctx.state, unit, None, param)
                            .unwrap_or_default();
                    Err(VmError::Arith(format!("{label}: {msg}")))
                }
                Err(err) => Err(err),
            };
            let off = eval(*offset)?;
            Ok((off, length.map(eval).transpose()?, None))
        }
        osh_hir::ParamOp::SliceText(wid) => {
            let raw = crate::expand::expand_word_scalar(ctx, unit, *wid)?;
            let bytes = raw.as_bytes();
            let (off_bytes, len_opt) = split_slice_colon(bytes);
            let raw_len = split_slice_colon(unit.written_text(*wid))
                .1
                .map(|b| String::from_utf8_lossy(b.trim_ascii()).into_owned());
            let off_trim = off_bytes.trim_ascii();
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
                    let lt = lb.trim_ascii();
                    if lt.is_empty() {
                        Some(0)
                    } else {
                        Some(coerce_scalar_to_arith(ctx, lt, 0)?.to_int())
                    }
                }
            };
            Ok((off, len, raw_len))
        }
        _ => Ok((0, None, None)),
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

/// Formats a Bash negative substring slice length error (`expr: substring expression < 0`).
pub(crate) fn neg_slice_len_error(
    unit: &HirUnit,
    param: &osh_hir::ParamExpand,
    neg: i64,
    raw_len_src: Option<&str>,
) -> VmError {
    let expr = raw_len_src
        .map(str::to_owned)
        .unwrap_or_else(|| match &param.op {
            osh_hir::ParamOp::Slice {
                length: Some(len_id),
                ..
            } => unit
                .arith_text(*len_id)
                .map(|src| {
                    String::from_utf8_lossy(src.text.as_bytes())
                        .trim()
                        .to_owned()
                })
                .unwrap_or_else(|| neg.to_string()),
            _ => neg.to_string(),
        });
    VmError::Runtime(format!("{expr}: substring expression < 0"))
}

/// Emits Bash's circular/max-depth nameref warning and returns global fallback (or `Unset`).
pub(crate) fn resolve_bash_nameref_cycle_expand<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: Symbol,
) -> ParamVal {
    let (is_circular, fallback) = ctx
        .state
        .scopes
        .resolve_bash_nameref_cycle_fallback(name, ctx.state.policy.scope_mode);
    let vname = ctx
        .state
        .interner
        .try_resolve(name)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let msg = if is_circular {
        format!("warning: {vname}: circular name reference")
    } else {
        format!(
            "warning: {vname}: maximum nameref depth ({}) exceeded",
            osh_state::MAX_NAMEREF_HOPS
        )
    };
    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
    let Some(slot) = fallback else {
        return ParamVal::Unset;
    };
    match slot.value.as_ref() {
        None => ParamVal::Unset,
        Some(osh_state::Value::Scalar(s)) => ParamVal::Scalar(s.clone()),
        Some(osh_state::Value::Integer(n)) => ParamVal::Scalar(SmallBytes::from(n.to_string())),
        Some(osh_state::Value::Float(f)) => ParamVal::Scalar(SmallBytes::from(f.to_string())),
        Some(osh_state::Value::DenseArray(elems)) => ParamVal::Array(elems.clone()),
        Some(osh_state::Value::SparseArray(map)) => {
            ParamVal::Array(map.values().cloned().collect())
        }
        Some(osh_state::Value::AssocArray(map)) => {
            ParamVal::Assoc(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        }
    }
}

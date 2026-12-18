//! Bash 5.x runtime parameter expansion operators, transformations (`@Q`/`@E`/`@P`/`@U`/`@u`/`@L`/`@a`/`@A`),
//! `${!prefix*}`/`${!prefix@}`, pattern-filtered case modification, subscripted indirect expansion,
//! and Bash special variables (`BASH_VERSION`, `PIPESTATUS`, `FUNCNAME`, `BASH_SOURCE`).

mod transform;

pub(crate) use transform::try_apply_bash_at_transform;

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::{CaseMode, HirUnit, WordId, ZshParamFlag};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ScopeKind};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::expand_word_pattern;
use crate::expand::lazy_params::resolve_named;
use crate::expand::param::slice_ops::{StrIndexing, active_str_indexing};
use crate::expand::subscript::index_param_val;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Resolves Bash-specific dynamic variables when not shadowed in `ScopeStack`.
pub(crate) fn try_resolve_bash_special<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> Option<ParamVal> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return None;
    }
    let name = ctx.state.interner.try_resolve(sym)?;
    match name {
        b"BASH_VERSION" => Some(ParamVal::Scalar(SmallBytes::from("5.2.0(1)-osh"))),
        b"BASH_VERSINFO" => Some(ParamVal::Array(vec![
            SmallBytes::from("5"),
            SmallBytes::from("2"),
            SmallBytes::from("0"),
            SmallBytes::from("1"),
            SmallBytes::from("osh"),
            SmallBytes::from(std::env::consts::ARCH),
        ])),
        b"BASH_SUBSHELL" => Some(ParamVal::Scalar(SmallBytes::from(
            ctx.state.subshell_depth.to_string(),
        ))),
        b"PIPESTATUS" => {
            let elems: Vec<SmallBytes> = if ctx.state.pipestatus.is_empty() {
                vec![SmallBytes::from(ctx.state.last_status.code().to_string())]
            } else {
                ctx.state
                    .pipestatus
                    .iter()
                    .map(|st| SmallBytes::from(st.code().to_string()))
                    .collect()
            };
            Some(ParamVal::Array(elems))
        }
        b"FUNCNAME" => {
            let mut names = Vec::new();
            for frame in ctx.state.scopes.frames.iter().rev() {
                if let ScopeKind::Function { name, .. } = frame.kind
                    && let Some(bytes) = ctx.state.interner.try_resolve(name)
                {
                    names.push(SmallBytes::from_slice(bytes));
                }
            }
            if names.is_empty() {
                Some(ParamVal::Unset)
            } else {
                Some(ParamVal::Array(names))
            }
        }
        b"BASH_LINENO" => {
            if ctx.state.call_trace.is_empty() {
                Some(ParamVal::Unset)
            } else {
                let lines: Vec<SmallBytes> = ctx
                    .state
                    .call_trace
                    .iter()
                    .rev()
                    .map(|(_, ln)| SmallBytes::from(ln.to_string()))
                    .collect();
                Some(ParamVal::Array(lines))
            }
        }
        b"BASH_SOURCE" => {
            let mut sources = Vec::new();
            for frame in ctx.state.scopes.frames.iter().rev() {
                if let ScopeKind::Function { name, .. } = frame.kind {
                    let src = ctx
                        .state
                        .functions
                        .get(name)
                        .and_then(|entry| entry.source_file.clone())
                        .or_else(|| ctx.state.current_source_file.clone())
                        .unwrap_or_default();
                    sources.push(src);
                }
            }
            if let Some(ref cur) = ctx.state.current_source_file {
                sources.push(cur.clone());
            }
            if sources.is_empty() {
                Some(ParamVal::Unset)
            } else {
                Some(ParamVal::Array(sources))
            }
        }
        _ => None,
    }
}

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
    for _ in 0..64 {
        if sub.is_some() {
            break;
        }
        let Some((next_target, next_sub, _)) = ctx.state.scopes.lookup_nameref_direct(target, mode)
        else {
            break;
        };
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

/// Decays a bare zero-based array reference (`$a` / `${#a}`) to element 0, returning
/// `ParamVal::Unset` when key 0 is absent in a Bash `Value::SparseArray`.
pub(crate) fn decay_bare_zero_based_array<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    target_sym: Option<Symbol>,
    elems: Vec<SmallBytes>,
) -> ParamVal {
    if let Some(sym) = target_sym
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(osh_state::Value::SparseArray(map)) = slot.value.as_ref()
    {
        return map
            .get(&0)
            .cloned()
            .map_or(ParamVal::Unset, ParamVal::Scalar);
    }
    ParamVal::Scalar(elems.into_iter().next().unwrap_or_default())
}

/// Resolves a subscripted nameref target (`declare -n r='a[1]'`) to its element value.
pub(crate) fn resolve_nameref_subscript_val<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    target_sym: Symbol,
    sub_raw: &[u8],
) -> Result<ParamVal, VmError> {
    let mode = ctx.state.policy.scope_mode;
    let base = ctx.state.policy.array_base;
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
        None => Ok(ParamVal::Unset),
        Some(0) => Ok(ctx
            .state
            .scopes
            .try_get(target_sym, mode)?
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(sub_raw))
            .map_or(ParamVal::Unset, ParamVal::Scalar)),
        Some(_) => {
            let idx = coerce_scalar_to_arith(ctx, sub_raw, 0)?.to_int();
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
    target: &osh_hir::ParamTarget,
) -> Option<Symbol> {
    let osh_hir::ParamTarget::Nested(inner) = target else {
        return None;
    };
    if !matches!(
        inner.subscript,
        Some(osh_hir::Subscript::At | osh_hir::Subscript::Star)
    ) {
        return None;
    }
    let osh_hir::ParamTarget::Named(sym) = inner.target else {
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
pub(crate) fn try_eval_bash_prefix_names<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    target: &osh_hir::ParamTarget,
    flags: &[ZshParamFlag],
) -> Option<ParamVal> {
    let is_prefix_expand = flags.iter().any(|f| {
        matches!(
            f,
            ZshParamFlag::Raw(r) if matches!(r.as_bytes(), b"bash:!prefix*" | b"bash:!prefix@")
        )
    });
    if !is_prefix_expand {
        return None;
    }
    let osh_hir::ParamTarget::Named(prefix_sym) = target else {
        return Some(ParamVal::Array(Vec::new()));
    };
    let prefix = ctx.state.interner.try_resolve(*prefix_sym)?;
    let mut names: Vec<SmallBytes> = Vec::new();
    for frame in &ctx.state.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell
                && slot.value.is_some()
                && let Some(bytes) = ctx.state.interner.try_resolve(slot.name)
                && bytes.starts_with(prefix)
            {
                names.push(SmallBytes::from_slice(bytes));
            }
        }
        if let Some(ref map) = frame.index {
            for (&sym, &idx) in map {
                if matches!(
                    frame.slots.get(idx as usize),
                    Some(ScopeCell::Nameref { .. })
                ) && let Some(bytes) = ctx.state.interner.try_resolve(sym)
                    && bytes.starts_with(prefix)
                {
                    names.push(SmallBytes::from_slice(bytes));
                }
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    Some(ParamVal::Array(names))
}

/// Evaluates Bash `${!ref}` indirect expansion, including subscripted names like
/// `ref='arr[1]'`, `ref='arr[@]'`, `ref='arr[*]'`, and Bash special variables.
///
/// Returns `(resolved_value, preserve_dquote_array)`.
pub(crate) fn eval_bash_indirect<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: &ParamVal,
    in_double_quotes: bool,
) -> Result<(ParamVal, bool), VmError> {
    let name = val.to_scalar(b" ");
    let raw = name.as_bytes();
    if raw.is_empty() {
        return Ok((ParamVal::Unset, false));
    }
    if let Some(open) = raw.iter().position(|&b| b == b'[')
        && raw.ends_with(b"]")
    {
        let base_name = &raw[..open];
        let sub_raw = &raw[open + 1..raw.len() - 1];
        let Some(sym) = ctx.state.interner.lookup(base_name) else {
            return Ok((ParamVal::Unset, false));
        };
        let mut target_val = resolve_named(ctx, sym)?.val;
        if matches!(target_val, ParamVal::Unset)
            && let Some(sp) = try_resolve_bash_special(ctx, sym)
        {
            target_val = sp;
        }
        if sub_raw == b"@" {
            return Ok((target_val, true));
        }
        if sub_raw == b"*" {
            let out = if in_double_quotes {
                ParamVal::Scalar(crate::expand::param::slice_ops::join_with_ifs(
                    ctx,
                    &target_val,
                ))
            } else {
                target_val
            };
            return Ok((out, false));
        }
        let indexed = match target_val {
            ParamVal::Assoc(pairs) => {
                let key = SmallBytes::from_slice(sub_raw);
                pairs
                    .into_iter()
                    .find(|(k, _)| *k == key)
                    .map_or(ParamVal::Unset, |(_, v)| ParamVal::Scalar(v))
            }
            other => {
                let idx = coerce_scalar_to_arith(ctx, sub_raw, 0)?.to_int();
                if let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
                    && let Some(osh_state::Value::SparseArray(map)) = slot.value.as_ref()
                {
                    osh_state::resolve_sparse_index(idx, map, ctx.state.policy.array_base)
                        .and_then(|k| map.get(&k).cloned())
                        .map_or(ParamVal::Unset, ParamVal::Scalar)
                } else {
                    index_param_val(
                        other,
                        idx,
                        ctx.state.policy.array_base,
                        active_str_indexing(ctx),
                    )
                }
            }
        };
        return Ok((indexed, false));
    }
    let Some(sym) = ctx.state.interner.lookup(raw) else {
        return Ok((ParamVal::Unset, false));
    };
    let mut resolved = resolve_named(ctx, sym)?.val;
    if matches!(resolved, ParamVal::Unset)
        && let Some(sp) = try_resolve_bash_special(ctx, sym)
    {
        resolved = sp;
    }
    if ctx.state.policy.array_base == ArrayBase::ZeroBased
        && let ParamVal::Array(elems) = resolved
    {
        resolved = decay_bare_zero_based_array(ctx, Some(sym), elems);
    }
    Ok((resolved, false))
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
                PatternOpts {
                    extended_glob: ctx.state.syntax.extended_glob,
                    ksh_glob: ctx.state.syntax.ksh_glob,
                    nocase: false,
                },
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

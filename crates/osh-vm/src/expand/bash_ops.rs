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
                index_param_val(
                    other,
                    idx,
                    ctx.state.policy.array_base,
                    active_str_indexing(ctx),
                )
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
        resolved = ParamVal::Scalar(elems.into_iter().next().unwrap_or_default());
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

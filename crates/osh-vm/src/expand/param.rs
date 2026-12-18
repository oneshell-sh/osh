//! Parameter expansion engine (`$x`, `${x#pat}`, subscripts, defaults, trim/replace, flags).

pub(crate) mod backref;
mod fast;
pub(crate) mod ops;
pub(crate) mod quote_ops;
pub(crate) mod slice_ops;

use osh_core::{ArrayBase, ConcatMode, DialectId, SmallBytes, Symbol};
use osh_hir::{HirUnit, ParamExpand, ParamOp, Subscript, TrimSide, ZshParamFlag};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::bash_ops;
pub(crate) use crate::expand::lazy_params::eval_lazy_exists;
use crate::expand::lazy_params::{
    eval_target_exists, resolve_named, resolve_target, try_resolve_lazy_subscript,
};
use crate::expand::modifiers::apply_zsh_modifiers;
use crate::expand::param::slice_ops::{
    active_str_indexing, apply_colon_slice, apply_subscript, join_with_ifs,
    normalize_replace_anchors, resolve_indirect_p,
};
use crate::expand::subscript::{apply_array_filter, param_val_len};
use crate::expand::zsh_flags::{
    ConsumedZshFlags, ParamVal, ZshFlagContext, apply_dquote_join_before_op, apply_zsh_flags,
};
use crate::expand::{
    GlobMode, Segment, WordFragment, expand_word_fields_with_glob, expand_word_pattern,
    expand_word_scalar,
};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Expands a [`ParamExpand`] into a [`WordFragment`] carrying quoting, split, and glob attributes.
pub(crate) fn expand_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    in_double_quotes: bool,
) -> Result<WordFragment, VmError> {
    if let ParamOp::BadSubst(ref msg) = param.op {
        let text = if msg.is_empty() {
            "bad substitution".to_owned()
        } else {
            String::from_utf8_lossy(msg.as_bytes()).into_owned()
        };
        return Err(VmError::Runtime(text));
    }
    let assign_array_consumed_split = matches!(param.op, ParamOp::AssignDefault { .. })
        && ops::has_raw_flag(&param.zsh_flags, b"A")
        && param.split_override == Some(true);
    let split_eligible = if assign_array_consumed_split {
        false
    } else {
        match param.split_override {
            Some(v) => v,
            None => !in_double_quotes && ctx.state.policy.word_split_default,
        }
    };
    let glob_eligible = match param.glob_override {
        Some(v) => v && !in_double_quotes,
        None => !in_double_quotes && ctx.state.policy.glob_on_expansion,
    };

    // Preserve per-part quoting, tilde, glob, and split attributes when a `${var:-word}` or
    // `${var:+word}` fallback word is selected with no post-op flags or modifiers.
    if param.zsh_flags.is_empty()
        && param.modifiers.is_empty()
        && !param.exists_test
        && matches!(
            param.op,
            ParamOp::Default { .. } | ParamOp::Alternate { .. }
        )
        && let Some(fallback_frag) =
            ops::try_expand_fallback_op(ctx, unit, param, in_double_quotes)?
    {
        return Ok(fallback_frag);
    }

    let (raw_value, mixed_glob_segments, preserve_dquote_arr) = eval_param_value_full(
        ctx,
        unit,
        param,
        in_double_quotes,
        glob_eligible,
        split_eligible,
    )?;
    if let Some(segs) = mixed_glob_segments {
        return Ok(WordFragment::Single(segs));
    }
    let make_seg = |bytes: SmallBytes| {
        vec![Segment {
            bytes,
            quoted: in_double_quotes,
            split_eligible,
            glob_eligible,
        }]
    };

    let concat_mode = match param.rc_expand_override {
        Some(true) => ConcatMode::Cartesian {
            empty_annihilates: true,
        },
        Some(false) => ConcatMode::Splice,
        None => match ctx.state.policy.concat_mode {
            ConcatMode::Cartesian { .. } => ConcatMode::Cartesian {
                empty_annihilates: true,
            },
            other => other,
        },
    };

    match raw_value {
        ParamVal::Unset => {
            if in_double_quotes {
                Ok(WordFragment::Single(make_seg(SmallBytes::empty())))
            } else {
                Ok(WordFragment::Splice(Vec::new()))
            }
        }
        ParamVal::Scalar(s) => {
            if !in_double_quotes
                && s.is_empty()
                && !matches!(param.op, ParamOp::Length)
                && !param.exists_test
            {
                Ok(WordFragment::Splice(Vec::new()))
            } else {
                Ok(WordFragment::Single(make_seg(s)))
            }
        }
        ParamVal::Array(elems) => {
            if in_double_quotes && !preserve_dquote_arr && !preserves_array_in_dquotes(unit, param)
            {
                let joined = join_with_ifs(ctx, &ParamVal::Array(elems));
                return Ok(WordFragment::Single(make_seg(joined)));
            }
            let items: Vec<Vec<Segment>> = if in_double_quotes {
                elems.into_iter().map(make_seg).collect()
            } else {
                elems
                    .into_iter()
                    .filter(|e| !e.is_empty())
                    .map(make_seg)
                    .collect()
            };
            match concat_mode {
                ConcatMode::Splice => Ok(WordFragment::Splice(items)),
                ConcatMode::Cartesian { empty_annihilates } => Ok(WordFragment::Cartesian {
                    items,
                    empty_annihilates,
                }),
            }
        }
        ParamVal::Assoc(pairs) => {
            if in_double_quotes && !preserves_array_in_dquotes(unit, param) {
                let joined = join_with_ifs(ctx, &ParamVal::Assoc(pairs));
                return Ok(WordFragment::Single(make_seg(joined)));
            }
            let items: Vec<Vec<Segment>> = pairs.into_iter().map(|(_, v)| make_seg(v)).collect();
            match concat_mode {
                ConcatMode::Splice => Ok(WordFragment::Splice(items)),
                ConcatMode::Cartesian { empty_annihilates } => Ok(WordFragment::Cartesian {
                    items,
                    empty_annihilates,
                }),
            }
        }
    }
}

pub(super) fn preserves_array_in_dquotes(unit: &HirUnit, param: &ParamExpand) -> bool {
    if matches!(
        param.target,
        osh_hir::ParamTarget::Special(osh_hir::SpecialParam::AllAt)
    ) || matches!(param.subscript, Some(Subscript::At))
        || param.split_override == Some(true)
        || param.zsh_flags.iter().any(|f| {
            matches!(
                f,
                ZshParamFlag::SplitLines
                    | ZshParamFlag::SplitOn(_)
                    | ZshParamFlag::SplitWords
                    | ZshParamFlag::SplitWordsZ(_)
            ) || matches!(
                f,
                ZshParamFlag::Raw(r) if matches!(r.as_bytes(), b"@" | b":^" | b":^^" | b"Z")
            )
        })
    {
        return true;
    }
    if let ParamOp::Default { word, .. } | ParamOp::Alternate { word, .. } = &param.op
        && ops::word_preserves_array_fields(unit, *word)
    {
        return true;
    }
    if let osh_hir::ParamTarget::Nested(ref inner) = param.target {
        return preserves_array_in_dquotes(unit, inner);
    }
    false
}

/// Evaluates a [`ParamExpand`] directly into scalar bytes without building [`Segment`] vectors.
pub(crate) fn expand_param_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
) -> Result<SmallBytes, VmError> {
    let val = eval_param_value(ctx, unit, param, true)?;
    Ok(join_with_ifs(ctx, &val))
}

pub(super) fn eval_param_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    in_double_quotes: bool,
) -> Result<ParamVal, VmError> {
    let (val, _, _) = eval_param_value_full(ctx, unit, param, in_double_quotes, false, false)?;
    Ok(val)
}

fn eval_param_value_full<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    in_double_quotes: bool,
    base_glob_eligible: bool,
    base_split_eligible: bool,
) -> Result<(ParamVal, Option<Vec<Segment>>, bool), VmError> {
    if let Some(prefix_val) =
        bash_ops::try_eval_bash_prefix_names(ctx, &param.target, &param.zsh_flags)
    {
        return Ok((prefix_val, None, false));
    }
    let has_indirect_p = param.zsh_flags.iter().any(|f| {
        matches!(f, ZshParamFlag::EvalParam)
            || matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"P")
    });

    if param.exists_test {
        let exists = if has_indirect_p {
            let resolved = resolve_target(ctx, unit, &param.target, in_double_quotes, false)?;
            let name = resolved.val.to_scalar(b" ");
            if name.is_empty() {
                false
            } else if let Some(sym) = ctx.state.interner.lookup(name.as_bytes()) {
                eval_target_exists(
                    ctx,
                    unit,
                    &osh_hir::ParamTarget::Named(sym),
                    param.subscript.as_ref(),
                )?
            } else {
                eval_lazy_exists(ctx, name.as_bytes(), None)
            }
        } else if let Some(Subscript::Key(kw)) = param.subscript.as_ref()
            && matches!(
                param.target,
                osh_hir::ParamTarget::Named(sym)
                    if matches!(
                        ctx.state
                            .scopes
                            .get(sym, ctx.state.policy.scope_mode)
                            .and_then(|s| s.value.as_ref()),
                        Some(osh_state::Value::DenseArray(_))
                    )
            )
        {
            let resolved = resolve_target(ctx, unit, &param.target, in_double_quotes, false)?;
            if let Some(pat_exists) = ops::pattern_subscript_exists(ctx, unit, &resolved.val, *kw)?
            {
                pat_exists
            } else {
                eval_target_exists(ctx, unit, &param.target, param.subscript.as_ref())?
            }
        } else {
            eval_target_exists(ctx, unit, &param.target, param.subscript.as_ref())?
        };
        return Ok((
            ParamVal::Scalar(SmallBytes::from(if exists { "1" } else { "0" })),
            None,
            false,
        ));
    }

    if !(ctx.state.policy.dialect == DialectId::Bash && matches!(param.op, ParamOp::Length))
        && let Some(fast_val) = fast::try_eval_zero_clone_named(ctx, param)?
    {
        return Ok((fast_val, None, false));
    }

    let wants_keys_flag = param
        .zsh_flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::Keys));
    let wants_values_flag = param
        .zsh_flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::Values));
    let skip_sub_for_op_keys = matches!(param.op, ParamOp::Keys { .. });

    let is_colon_slice = ops::has_raw_flag(&param.zsh_flags, b":slice");
    let resolve_dquotes = if is_colon_slice {
        false
    } else {
        in_double_quotes
    };

    let need_meta = has_indirect_p
        || param
            .zsh_flags
            .iter()
            .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"t"));

    // O(1) fast path for direct subscript reads on ScopeStack AssocArray/DenseArray values
    // (`$_comps[$k]`, `$ZSH_HIGHLIGHT_STYLES[$k]`, `$arr[$i]`) and lazy Zsh special tables
    // (`$commands[(e)ls]`, `$builtins[cd]`, `$functions[f]`, `$aliases[ll]`, `$options[x]`, ...).
    let (mut val, type_meta, target_sym) = if !need_meta
        && !has_indirect_p
        && !is_colon_slice
        && !skip_sub_for_op_keys
        && !wants_keys_flag
        && !wants_values_flag
        && let (osh_hir::ParamTarget::Named(sym), Some(sub)) = (&param.target, &param.subscript)
        && let Some(direct) =
            match slice_ops::try_resolve_direct_scope_subscript(ctx, unit, *sym, sub)? {
                Some(v) => Some(v),
                None => try_resolve_lazy_subscript(ctx, unit, *sym, sub)?,
            } {
        (direct, None, Some(*sym))
    } else {
        let resolved = resolve_target(ctx, unit, &param.target, resolve_dquotes, need_meta)?;
        let mut val = resolved.val;
        let mut type_meta = resolved.type_meta;
        let mut target_sym = resolved.sym;
        if matches!(val, ParamVal::Unset)
            && let Some(sym) = target_sym
            && let Some(sp) = bash_ops::try_resolve_bash_special(ctx, sym)
        {
            val = sp;
        }

        // Zsh `(P)` flag: indirect variable lookup uses raw stored value (pre `-u`/`-l`).
        if has_indirect_p {
            let (ind_val, ind_meta, ind_sym) =
                resolve_indirect_p(ctx, &val, type_meta.as_ref(), need_meta)?;
            val = ind_val;
            type_meta = ind_meta;
            target_sym = ind_sym;
        }

        if is_colon_slice && let Some(ref sub) = param.subscript {
            val = apply_colon_slice(ctx, unit, param, val, sub)?;
        } else if !skip_sub_for_op_keys && let Some(ref sub) = param.subscript {
            val = apply_subscript(
                ctx,
                unit,
                val,
                sub,
                in_double_quotes,
                wants_keys_flag,
                wants_values_flag,
            )?;
        } else if !skip_sub_for_op_keys
            && (!matches!(param.op, ParamOp::Length | ParamOp::Keys { .. })
                || (ctx.state.policy.dialect == DialectId::Bash
                    && matches!(param.op, ParamOp::Length)))
            && matches!(param.target, osh_hir::ParamTarget::Named(_))
            && ctx.state.policy.array_base == ArrayBase::ZeroBased
            && let ParamVal::Array(elems) = val
        {
            val = ParamVal::Scalar(elems.into_iter().next().unwrap_or_default());
        }
        (val, type_meta, target_sym)
    };

    let mut consumed = ConsumedZshFlags::default();
    if in_double_quotes
        && !preserves_array_in_dquotes(unit, param)
        && matches!(param.op, ParamOp::Trim { .. } | ParamOp::Replace { .. })
        && !ops::has_raw_flag(&param.zsh_flags, b"#")
        && matches!(val, ParamVal::Array(_) | ParamVal::Assoc(_))
    {
        val = apply_dquote_join_before_op(
            ctx,
            val,
            &param.zsh_flags,
            wants_keys_flag,
            wants_values_flag,
            &mut consumed,
        )?;
    }

    let mut preserve_dquote_arr = false;
    val = apply_param_op(
        ctx,
        unit,
        val,
        &param.op,
        &param.zsh_flags,
        param.split_override,
        target_sym,
        &param.target,
        param.subscript.as_ref(),
        in_double_quotes,
        &mut consumed,
        &mut preserve_dquote_arr,
    )?;

    let mut mixed_glob_segments = None;
    if !param.zsh_flags.is_empty() {
        let has_arr_sub = matches!(param.subscript, Some(Subscript::At | Subscript::Star));
        if let Some(tval) = bash_ops::try_apply_bash_at_transform(
            ctx,
            val.clone(),
            &param.zsh_flags,
            target_sym,
            has_arr_sub,
        ) {
            val = tval;
        } else {
            let meta_ref = type_meta.as_ref().map(|(v, f, t)| (v, *f, *t));
            let outcome = apply_zsh_flags(
                ctx,
                val,
                &param.zsh_flags,
                meta_ref,
                consumed,
                ZshFlagContext {
                    in_double_quotes,
                    base_glob_eligible,
                    base_split_eligible,
                },
            )?;
            val = outcome.val;
            mixed_glob_segments = outcome.mixed_glob_segments;
        }
    }

    if !param.modifiers.is_empty() {
        val = apply_zsh_modifiers(ctx, unit, val, &param.modifiers)?;
        mixed_glob_segments = None;
    }

    if matches!(val, ParamVal::Unset)
        && ctx.state.policy.nounset
        && matches!(
            param.op,
            ParamOp::None | ParamOp::Trim { .. } | ParamOp::Replace { .. }
        )
    {
        let msg = match ops::resolve_param_label(ctx.state, target_sym, &param.target) {
            Some(name) => format!("{name}: parameter not set"),
            None => "parameter not set".to_owned(),
        };
        return Err(VmError::Runtime(msg));
    }

    Ok((val, mixed_glob_segments, preserve_dquote_arr))
}

#[expect(
    clippy::too_many_arguments,
    reason = "operator evaluation threads quoting context alongside target metadata and consumed flags"
)]
fn apply_param_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    op: &ParamOp,
    zsh_flags: &[ZshParamFlag],
    split_override: Option<bool>,
    target_sym: Option<Symbol>,
    target: &osh_hir::ParamTarget,
    subscript: Option<&Subscript>,
    in_double_quotes: bool,
    consumed: &mut ConsumedZshFlags,
    preserve_dquote_arr: &mut bool,
) -> Result<ParamVal, VmError> {
    match op {
        ParamOp::None => Ok(val),
        ParamOp::Length => {
            let has_w = ops::has_raw_flag(zsh_flags, b"w");
            let has_big_w = ops::has_raw_flag(zsh_flags, b"W");
            if has_w || has_big_w {
                consumed.word_count = true;
                let sep = zsh_flags.iter().find_map(|f| match f {
                    ZshParamFlag::SplitOn(s) => Some(s.as_bytes()),
                    _ => None,
                });
                let count = ops::count_words_zsh(&val, sep, has_big_w);
                return Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())));
            }
            let indexing = active_str_indexing(ctx);
            if zsh_flags
                .iter()
                .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"c"))
            {
                consumed.char_count = true;
                let s = val.to_scalar(b" ");
                let count = if indexing.is_utf8() {
                    s.as_str().map_or_else(|_| s.len(), |t| t.chars().count())
                } else {
                    s.len()
                };
                return Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())));
            }
            Ok(ParamVal::Scalar(SmallBytes::from(
                param_val_len(&val, indexing).to_string(),
            )))
        }
        ParamOp::Keys { .. } => Ok(match val {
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
        }),
        ParamOp::Indirect => {
            if ctx.state.policy.dialect == DialectId::Bash {
                let (res, preserve) = bash_ops::eval_bash_indirect(ctx, &val, in_double_quotes)?;
                *preserve_dquote_arr = preserve;
                Ok(res)
            } else {
                let name = val.to_scalar(b" ");
                if let Some(sym) = ctx.state.interner.lookup(name.as_bytes()) {
                    Ok(resolve_named(ctx, sym)?.val)
                } else {
                    Ok(ParamVal::Unset)
                }
            }
        }
        ParamOp::Default { colon_null, word } => {
            if ops::is_missing(&val, *colon_null) {
                let is_unquoted_cmdsubst = !in_double_quotes
                    && unit.word(*word).is_some_and(|(w, _)| {
                        matches!(w.parts.as_slice(), [osh_hir::WordPart::CmdSubst { .. }])
                    });
                if is_unquoted_cmdsubst {
                    let fields =
                        expand_word_fields_with_glob(ctx, unit, *word, GlobMode::Disabled)?;
                    Ok(ParamVal::Array(fields))
                } else {
                    Ok(ParamVal::Scalar(expand_word_scalar(ctx, unit, *word)?))
                }
            } else {
                Ok(val)
            }
        }
        ParamOp::AssignDefault { colon_null, word } => ops::apply_assign_default_op(
            ctx,
            unit,
            val,
            *colon_null,
            *word,
            zsh_flags,
            split_override,
            target_sym,
            subscript,
        ),
        ParamOp::ErrorIfUnset { colon_null, msg } => {
            if ops::is_missing(&val, *colon_null) {
                let message = match msg {
                    Some(w) => expand_word_scalar(ctx, unit, *w)?,
                    None => SmallBytes::from("parameter null or not set"),
                };
                let text = String::from_utf8_lossy(message.as_bytes());
                let full = match ops::resolve_param_label(ctx.state, target_sym, target) {
                    Some(name) => format!("{name}: {text}"),
                    None => text.into_owned(),
                };
                Err(VmError::Runtime(full))
            } else {
                Ok(val)
            }
        }
        ParamOp::Alternate { colon_null, word } => {
            let lhs_label = ops::resolve_param_label(ctx.state, target_sym, target);
            if let Some(set_res) = ops::try_apply_array_set_op(
                ctx,
                unit,
                &val,
                *word,
                zsh_flags,
                in_double_quotes,
                lhs_label.as_deref(),
            )? {
                return Ok(set_res);
            }
            if ops::is_missing(&val, *colon_null) {
                Ok(ParamVal::Scalar(SmallBytes::empty()))
            } else if ops::word_preserves_array_fields(unit, *word) {
                let fields = expand_word_fields_with_glob(ctx, unit, *word, GlobMode::Disabled)?;
                Ok(ParamVal::Array(fields))
            } else {
                Ok(ParamVal::Scalar(expand_word_scalar(ctx, unit, *word)?))
            }
        }
        ParamOp::Trim {
            side,
            longest,
            pattern,
        } => {
            let is_array_filter = matches!(side, TrimSide::Prefix)
                && zsh_flags
                    .iter()
                    .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b":#"));
            if is_array_filter {
                return apply_array_filter(ctx, unit, val, *pattern, zsh_flags, consumed);
            }
            let keep_matching = ops::has_raw_flag(zsh_flags, b"M");
            let special_trim = ops::has_raw_flag(zsh_flags, b"S")
                || ops::has_raw_flag(zsh_flags, b"B")
                || ops::has_raw_flag(zsh_flags, b"E")
                || ops::has_raw_flag(zsh_flags, b"N");
            if !special_trim
                && !ctx.state.policy.glob_nocase
                && let Some(lit) = ops::try_literal_trim_pattern(
                    unit,
                    *pattern,
                    ctx.state.syntax.extended_glob,
                    ctx.state.syntax.ksh_glob,
                )
            {
                return Ok(val.map_strings(|s| {
                    let trimmed = match side {
                        TrimSide::Prefix => s.strip_prefix_bytes(lit),
                        TrimSide::Suffix => s.strip_suffix_bytes(lit),
                    };
                    if keep_matching {
                        if trimmed.is_some() {
                            SmallBytes::from_slice(lit)
                        } else {
                            SmallBytes::empty()
                        }
                    } else {
                        trimmed.unwrap_or(s)
                    }
                }));
            }
            let pat_bytes = expand_word_pattern(ctx, unit, *pattern)?;
            let indexing = active_str_indexing(ctx);
            let pat = compile_pattern_bytes(
                pat_bytes.as_bytes(),
                PatternOpts {
                    extended_glob: ctx.state.syntax.extended_glob,
                    ksh_glob: ctx.state.syntax.ksh_glob,
                    nocase: ctx.state.policy.glob_nocase,
                },
            )
            .with_multibyte(indexing.is_utf8());
            if special_trim {
                return Ok(ops::apply_substring_trim_op(
                    val, &pat, *side, *longest, zsh_flags, indexing,
                ));
            }
            Ok(val.map_strings(|s| {
                let trimmed = match side {
                    TrimSide::Prefix => pat.trim_prefix(&s, *longest),
                    TrimSide::Suffix => pat.trim_suffix(&s, *longest),
                };
                if keep_matching {
                    match side {
                        TrimSide::Prefix => s.slice(0..s.len() - trimmed.len()),
                        TrimSide::Suffix => s.slice(trimmed.len()..s.len()),
                    }
                } else {
                    trimmed
                }
            }))
        }
        ParamOp::Replace {
            mode,
            pattern,
            replacement,
        } => {
            let ext_glob = ctx.state.syntax.extended_glob || ops::has_raw_flag(zsh_flags, b"*");
            let raw_pat_bytes = expand_word_pattern(ctx, unit, *pattern)?;
            let (eff_mode, pat_slice) = normalize_replace_anchors(*mode, raw_pat_bytes.as_bytes());
            if ext_glob && pat_slice.windows(4).any(|w| w == b"(#b)") {
                return ops::replace_with_backrefs(
                    ctx,
                    unit,
                    val,
                    pat_slice,
                    *replacement,
                    eff_mode,
                    ctx.state.policy.glob_nocase,
                );
            }
            let rep_bytes = expand_word_scalar(ctx, unit, *replacement)?;
            let pat = compile_pattern_bytes(
                pat_slice,
                PatternOpts {
                    extended_glob: ext_glob,
                    ksh_glob: ctx.state.syntax.ksh_glob,
                    nocase: ctx.state.policy.glob_nocase,
                },
            )
            .with_multibyte(active_str_indexing(ctx).is_utf8());
            if matches!(eff_mode, osh_hir::ReplaceMode::Whole)
                && rep_bytes.is_empty()
                && let ParamVal::Array(elems) = val
            {
                return Ok(ParamVal::Array(
                    elems
                        .into_iter()
                        .filter(|s| !pat.is_match(s.as_bytes()))
                        .collect(),
                ));
            }
            if ops::has_raw_flag(zsh_flags, b"S") {
                return Ok(val.map_strings(|s| {
                    ops::replace_shortest(s.as_bytes(), &pat, rep_bytes.as_bytes(), eff_mode)
                }));
            }
            Ok(val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), eff_mode)))
        }
        ParamOp::CaseMod { mode, pattern } => {
            bash_ops::apply_bash_case_mod(ctx, unit, val, *mode, *pattern)
        }
        ParamOp::BadSubst(msg) => {
            let text = if msg.is_empty() {
                "bad substitution".to_owned()
            } else {
                String::from_utf8_lossy(msg.as_bytes()).into_owned()
            };
            Err(VmError::Runtime(text))
        }
    }
}

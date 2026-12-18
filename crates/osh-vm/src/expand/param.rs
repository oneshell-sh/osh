//! Parameter expansion engine (`$x`, `${x#pat}`, subscripts, defaults, trim/replace, flags).

pub(crate) mod backref;
mod fast;
pub(crate) mod ops;
pub(crate) mod quote_ops;
pub(crate) mod slice_ops;
mod trim_ops;

use osh_core::{ArrayBase, ConcatMode, DialectId, SmallBytes, Symbol};
use osh_hir::{ArithExpr, HirUnit, ParamExpand, ParamOp, ParamTarget, Subscript, ZshParamFlag};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::bash_ops;
pub(crate) use crate::expand::lazy_params::eval_lazy_exists;
use crate::expand::lazy_params::{
    eval_target_exists, resolve_named, resolve_target, try_resolve_lazy_subscript,
};
use crate::expand::modifiers::apply_zsh_modifiers;
use crate::expand::param::slice_ops::{
    active_str_indexing, apply_colon_slice, apply_subscript, join_with_ifs, resolve_indirect_p,
};
use crate::expand::subscript::param_val_len;
use crate::expand::zsh_flags::{
    ConsumedZshFlags, ParamVal, ZshFlagContext, apply_dquote_join_before_op, apply_zsh_flags,
};
use crate::expand::{
    GlobMode, Segment, WordFragment, expand_word_fields_with_glob, expand_word_scalar,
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
        return Err(bad_subst_error(msg));
    }
    if ctx.state.policy.array_base == ArrayBase::ZeroBased && has_unbraced_subscript(param) {
        let (base, suffix) = split_unbraced_ksh_subscripts(ctx, unit, param)?;
        let suf = Segment {
            bytes: suffix,
            quoted: in_double_quotes,
            split_eligible: false,
            glob_eligible: !in_double_quotes,
        };
        return Ok(append_ksh_suffix(
            expand_param(ctx, unit, &base, in_double_quotes)?,
            suf,
        ));
    }
    let assign_array_consumed_split = matches!(param.op, ParamOp::AssignDefault { .. })
        && ops::has_raw_flag(&param.zsh_flags, b"A")
        && param.split_override == Some(true);
    let split_eligible = !assign_array_consumed_split
        && param
            .split_override
            .unwrap_or(!in_double_quotes && ctx.state.policy.word_split_default);
    let glob_eligible = !in_double_quotes
        && param
            .glob_override
            .unwrap_or(ctx.state.policy.glob_on_expansion);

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

    let eval = eval_param_value_full(
        ctx,
        unit,
        param,
        in_double_quotes,
        glob_eligible,
        split_eligible,
    )?;
    if let Some(segs) = eval.mixed_glob_segments {
        return Ok(WordFragment::Single(segs));
    }
    let eff_glob = glob_eligible || (eval.force_glob && !in_double_quotes);
    let make_seg = |bytes: SmallBytes| {
        vec![Segment {
            bytes,
            quoted: in_double_quotes,
            split_eligible,
            glob_eligible: eff_glob,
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

    match eval.val {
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
            if in_double_quotes
                && !eval.preserve_dquote_arr
                && !preserves_array_in_dquotes(unit, param)
            {
                return Ok(WordFragment::Single(make_seg(join_with_ifs(
                    ctx,
                    &ParamVal::Array(elems),
                ))));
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
            Ok(wrap_concat_items(items, concat_mode))
        }
        ParamVal::Assoc(pairs) => {
            if in_double_quotes && !preserves_array_in_dquotes(unit, param) {
                return Ok(WordFragment::Single(make_seg(join_with_ifs(
                    ctx,
                    &ParamVal::Assoc(pairs),
                ))));
            }
            let items = pairs.into_iter().map(|(_, v)| make_seg(v)).collect();
            Ok(wrap_concat_items(items, concat_mode))
        }
    }
}

fn wrap_concat_items(items: Vec<Vec<Segment>>, mode: ConcatMode) -> WordFragment {
    match mode {
        ConcatMode::Splice => WordFragment::Splice(items),
        ConcatMode::Cartesian { empty_annihilates } => WordFragment::Cartesian {
            items,
            empty_annihilates,
        },
    }
}

pub(super) fn preserves_array_in_dquotes(unit: &HirUnit, param: &ParamExpand) -> bool {
    if matches!(
        param.target,
        ParamTarget::Special(osh_hir::SpecialParam::AllAt)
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
    if ops::has_raw_flag(&param.zsh_flags, b":slice")
        && let ParamTarget::Nested(ref inner) = param.target
    {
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
    eval_param_value_full(ctx, unit, param, in_double_quotes, false, false).map(|e| e.val)
}

struct ParamEvalFull {
    val: ParamVal,
    mixed_glob_segments: Option<Vec<Segment>>,
    preserve_dquote_arr: bool,
    force_glob: bool,
}

impl ParamEvalFull {
    const fn plain(val: ParamVal) -> Self {
        Self {
            val,
            mixed_glob_segments: None,
            preserve_dquote_arr: false,
            force_glob: false,
        }
    }
}

fn eval_param_value_full<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    in_double_quotes: bool,
    base_glob_eligible: bool,
    base_split_eligible: bool,
) -> Result<ParamEvalFull, VmError> {
    if ctx.state.policy.array_base == ArrayBase::ZeroBased && has_unbraced_subscript(param) {
        let (base, suffix) = split_unbraced_ksh_subscripts(ctx, unit, param)?;
        let ev = eval_param_value_full(
            ctx,
            unit,
            &base,
            in_double_quotes,
            base_glob_eligible,
            base_split_eligible,
        )?;
        let mut out = ev.val.to_scalar(b" ").as_bytes().to_vec();
        out.extend_from_slice(suffix.as_bytes());
        return Ok(ParamEvalFull::plain(ParamVal::Scalar(SmallBytes::from(
            out,
        ))));
    }
    if let Some(prefix_val) =
        bash_ops::try_eval_bash_prefix_names(ctx, &param.target, &param.zsh_flags)
    {
        return Ok(ParamEvalFull::plain(prefix_val));
    }
    let has_indirect_p = param.zsh_flags.contains(&ZshParamFlag::EvalParam)
        || ops::has_raw_flag(&param.zsh_flags, b"P");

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
                    &ParamTarget::Named(sym),
                    param.subscript.as_ref(),
                )?
            } else {
                eval_lazy_exists(ctx, name.as_bytes(), None)
            }
        } else if let Some(Subscript::Key(kw)) = param.subscript.as_ref()
            && matches!(
                param.target,
                ParamTarget::Named(sym)
                    if matches!(
                        ctx.state.scopes.get(sym, ctx.state.policy.scope_mode).and_then(|s| s.value.as_ref()),
                        Some(osh_state::Value::DenseArray(_))
                    )
            )
        {
            let resolved = resolve_target(ctx, unit, &param.target, in_double_quotes, false)?;
            match ops::pattern_subscript_exists(ctx, unit, &resolved.val, *kw)? {
                Some(pat_exists) => pat_exists,
                None => eval_target_exists(ctx, unit, &param.target, param.subscript.as_ref())?,
            }
        } else {
            eval_target_exists(ctx, unit, &param.target, param.subscript.as_ref())?
        };
        return Ok(ParamEvalFull::plain(ParamVal::Scalar(SmallBytes::from(
            if exists { "1" } else { "0" },
        ))));
    }

    if !(ctx.state.policy.dialect == DialectId::Bash && matches!(param.op, ParamOp::Length))
        && let Some(fast_val) = fast::try_eval_zero_clone_named(ctx, param)?
    {
        return Ok(ParamEvalFull::plain(fast_val));
    }

    let wants_keys_flag = param.zsh_flags.contains(&ZshParamFlag::Keys);
    let wants_values_flag = param.zsh_flags.contains(&ZshParamFlag::Values);
    let skip_sub_for_op_keys = matches!(param.op, ParamOp::Keys { .. });
    let is_colon_slice = ops::has_raw_flag(&param.zsh_flags, b":slice");
    let resolve_dquotes = !is_colon_slice && in_double_quotes;
    let need_meta = has_indirect_p || ops::has_raw_flag(&param.zsh_flags, b"t");

    // O(1) fast path for direct subscript reads on ScopeStack AssocArray/DenseArray values
    // (`$_comps[$k]`, `$ZSH_HIGHLIGHT_STYLES[$k]`, `$arr[$i]`) and lazy Zsh special tables
    // (`$commands[(e)ls]`, `$builtins[cd]`, `$functions[f]`, `$aliases[ll]`, `$options[x]`, ...).
    let (mut val, type_meta, target_sym) = if !need_meta
        && !has_indirect_p
        && !is_colon_slice
        && !skip_sub_for_op_keys
        && !wants_keys_flag
        && !wants_values_flag
        && let (ParamTarget::Named(sym), Some(sub)) = (&param.target, &param.subscript)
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

        // Zsh Rule 3: regular `[sub]` applies to the parameter BEFORE `(P)` indirect name lookup
        // (`${(P)A[k]}`, `${${(P)foo[1,6]}[1,3]}`); `:offset:len` slices apply AFTER `(P)`.
        if !is_colon_slice
            && !skip_sub_for_op_keys
            && let Some(ref sub) = param.subscript
        {
            val = apply_subscript(
                ctx,
                unit,
                val,
                sub,
                in_double_quotes,
                wants_keys_flag,
                wants_values_flag,
            )?;
            type_meta = None;
        }

        if has_indirect_p {
            let (ind_val, ind_meta, ind_sym) =
                resolve_indirect_p(ctx, &val, type_meta.as_ref(), need_meta)?;
            val = ind_val;
            type_meta = ind_meta;
            target_sym = ind_sym;
        }

        if is_colon_slice && let Some(ref sub) = param.subscript {
            val = apply_colon_slice(ctx, unit, param, val, sub)?;
        } else if !skip_sub_for_op_keys
            && param.subscript.is_none()
            && (!matches!(param.op, ParamOp::Length | ParamOp::Keys { .. })
                || (ctx.state.policy.dialect == DialectId::Bash
                    && matches!(param.op, ParamOp::Length)))
            && matches!(param.target, ParamTarget::Named(_))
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
    let mut default_glob_token = false;
    val = apply_param_op(
        ctx,
        unit,
        val,
        param,
        target_sym,
        in_double_quotes,
        &mut consumed,
        &mut preserve_dquote_arr,
        &mut default_glob_token,
    )?;

    let mut mixed_glob_segments = None;
    let mut force_glob = false;
    let has_effective_flags = param
        .zsh_flags
        .iter()
        .any(|f| !matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b":unbraced"));
    if has_effective_flags {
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
            let keep_glob_for_q = default_glob_token
                && !in_double_quotes
                && param
                    .zsh_flags
                    .iter()
                    .any(|f| matches!(f, ZshParamFlag::Quote));
            let outcome = apply_zsh_flags(
                ctx,
                val,
                &param.zsh_flags,
                meta_ref,
                consumed,
                ZshFlagContext {
                    in_double_quotes,
                    base_glob_eligible: base_glob_eligible || keep_glob_for_q,
                    base_split_eligible,
                },
            )?;
            val = outcome.val;
            mixed_glob_segments = outcome.mixed_glob_segments;
            force_glob = keep_glob_for_q;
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

    Ok(ParamEvalFull {
        val,
        mixed_glob_segments,
        preserve_dquote_arr,
        force_glob,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "operator evaluation threads quoting context alongside target metadata and consumed flags"
)]
fn apply_param_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    param: &ParamExpand,
    target_sym: Option<Symbol>,
    in_double_quotes: bool,
    consumed: &mut ConsumedZshFlags,
    preserve_dquote_arr: &mut bool,
    default_glob_token: &mut bool,
) -> Result<ParamVal, VmError> {
    let zsh_flags = param.zsh_flags.as_slice();
    match &param.op {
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
            if ops::has_raw_flag(zsh_flags, b"c") {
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
            if !ops::is_missing(&val, *colon_null) {
                return Ok(val);
            }
            if !in_double_quotes && ops::word_has_unquoted_glob_token(unit, *word) {
                *default_glob_token = true;
            }
            let equals_opt = ctx.state.hot_opt(osh_state::HotOptions::EQUALS);
            if !in_double_quotes && ops::default_word_needs_field_expand(unit, *word, equals_opt) {
                let fields = expand_word_fields_with_glob(ctx, unit, *word, GlobMode::Disabled)?;
                return Ok(if fields.len() == 1 {
                    ParamVal::Scalar(fields.into_iter().next().unwrap_or_default())
                } else {
                    ParamVal::Array(fields)
                });
            }
            Ok(ParamVal::Scalar(expand_word_scalar(ctx, unit, *word)?))
        }
        ParamOp::AssignDefault { colon_null, word } => ops::apply_assign_default_op(
            ctx,
            unit,
            val,
            *colon_null,
            *word,
            zsh_flags,
            param.split_override,
            target_sym,
            param.subscript.as_ref(),
        ),
        ParamOp::ErrorIfUnset { colon_null, msg } => {
            if !ops::is_missing(&val, *colon_null) {
                return Ok(val);
            }
            let message = match msg {
                Some(w) => expand_word_scalar(ctx, unit, *w)?,
                None => SmallBytes::from("parameter null or not set"),
            };
            let text = String::from_utf8_lossy(message.as_bytes());
            let full = match ops::resolve_param_label(ctx.state, target_sym, &param.target) {
                Some(name) => format!("{name}: {text}"),
                None => text.into_owned(),
            };
            Err(VmError::Runtime(full))
        }
        ParamOp::Alternate { colon_null, word } => {
            let lhs_label = ops::resolve_param_label(ctx.state, target_sym, &param.target);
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
        } => trim_ops::apply_trim_op(
            ctx, unit, val, *side, *longest, *pattern, zsh_flags, consumed,
        ),
        ParamOp::Replace {
            mode,
            pattern,
            replacement,
        } => trim_ops::apply_replace_op(ctx, unit, val, *mode, *pattern, *replacement, zsh_flags),
        ParamOp::CaseMod { mode, pattern } => {
            bash_ops::apply_bash_case_mod(ctx, unit, val, *mode, *pattern)
        }
        ParamOp::BadSubst(msg) => Err(bad_subst_error(msg)),
    }
}

fn bad_subst_error(msg: &SmallBytes) -> VmError {
    VmError::Runtime(if msg.is_empty() {
        "bad substitution".to_owned()
    } else {
        String::from_utf8_lossy(msg.as_bytes()).into_owned()
    })
}

fn has_unbraced_subscript(param: &ParamExpand) -> bool {
    param.subscript.is_some() && ops::has_raw_flag(&param.zsh_flags, b":unbraced")
}

fn split_unbraced_ksh_subscripts<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
) -> Result<(ParamExpand, SmallBytes), VmError> {
    let mut subs = Vec::new();
    let mut cur = param;
    while let Some(ref sub) = cur.subscript
        && ops::has_raw_flag(&cur.zsh_flags, b":unbraced")
    {
        subs.push(sub);
        match &cur.target {
            ParamTarget::Nested(inner) if has_unbraced_subscript(inner) => cur = inner,
            _ => break,
        }
    }
    subs.reverse();
    let mut base = cur.clone();
    base.subscript = None;
    base.zsh_flags
        .retain(|f| !matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b":unbraced"));
    let mut out = Vec::new();
    for sub in subs {
        out.push(b'[');
        match sub {
            Subscript::At => out.push(b'@'),
            Subscript::Star => out.push(b'*'),
            Subscript::Index(aid) => match unit.arith(*aid).map(|(e, _)| e) {
                Some(ArithExpr::Int(n)) => out.extend_from_slice(n.to_string().as_bytes()),
                Some(ArithExpr::Var(sym)) => {
                    out.extend_from_slice(ctx.state.interner.try_resolve(*sym).unwrap_or(b""));
                }
                Some(ArithExpr::LeadingZeroInt(r)) => out.extend_from_slice(r.as_bytes()),
                _ => {}
            },
            Subscript::IndexOrKey { key, .. }
            | Subscript::Key(key)
            | Subscript::Slice {
                raw_key: Some(key), ..
            } => out.extend_from_slice(expand_word_scalar(ctx, unit, *key)?.as_bytes()),
            Subscript::Slice { raw_key: None, .. } | Subscript::Fish(_) => {}
        }
        out.push(b']');
    }
    Ok((base, SmallBytes::from(out)))
}

fn append_ksh_suffix(base: WordFragment, suf: Segment) -> WordFragment {
    match base {
        WordFragment::Single(mut segs) => {
            segs.push(suf);
            WordFragment::Single(segs)
        }
        WordFragment::Splice(mut items) => match items.last_mut() {
            Some(last) => {
                last.push(suf);
                WordFragment::Splice(items)
            }
            None => WordFragment::Single(vec![suf]),
        },
        WordFragment::Cartesian {
            items,
            empty_annihilates,
        } if items.is_empty() && !empty_annihilates => WordFragment::Single(vec![suf]),
        WordFragment::Cartesian {
            mut items,
            empty_annihilates,
        } => {
            items.iter_mut().for_each(|item| item.push(suf.clone()));
            WordFragment::Cartesian {
                items,
                empty_annihilates,
            }
        }
    }
}

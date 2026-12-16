//! Parameter expansion engine (`$x`, `${x#pat}`, subscripts, defaults, trim/replace, flags).

pub(crate) mod ops;
pub(crate) mod quote_ops;

use osh_core::{ArrayBase, ConcatMode, SmallBytes, Symbol};
use osh_hir::{FishIndex, HirUnit, ParamExpand, ParamOp, Subscript, TrimSide, ZshParamFlag};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::arith::{eval_arith, eval_assoc_key};
use crate::error::VmError;
pub(crate) use crate::expand::lazy_params::eval_lazy_exists;
use crate::expand::lazy_params::{
    eval_target_exists, resolve_named, resolve_target, try_resolve_lazy_subscript,
};
use crate::expand::modifiers::{apply_case_mod, apply_zsh_modifiers};
use crate::expand::subscript::{
    apply_array_filter, expand_assoc_key_word, param_val_len, resolve_pos,
    resolve_slice_end_inclusive, resolve_slice_start, try_apply_pattern_subscript,
};
use crate::expand::zsh_flags::{ConsumedZshFlags, ParamVal, apply_zsh_flags};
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
    let raw_value = eval_param_value(ctx, unit, param, in_double_quotes)?;

    let split_eligible = match param.split_override {
        Some(v) => v,
        None => {
            !in_double_quotes
                && (ctx.state.policy.word_split_default
                    || ops::has_raw_flag(&param.zsh_flags, b"e"))
        }
    };
    let has_tilde_flag = param
        .zsh_flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"~"));
    let glob_eligible = match param.glob_override {
        Some(v) => v && !in_double_quotes,
        None => !in_double_quotes && (has_tilde_flag || ctx.state.policy.glob_on_expansion),
    };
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
            empty_annihilates: false,
        },
        Some(false) => ConcatMode::Splice,
        None => ctx.state.policy.concat_mode,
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
            if in_double_quotes && !preserves_array_in_dquotes(unit, param) {
                let sep = first_ifs_byte(ctx);
                let joined = ParamVal::Array(elems).to_scalar(&[sep]);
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
                let sep = first_ifs_byte(ctx);
                let joined = ParamVal::Assoc(pairs).to_scalar(&[sep]);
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

fn preserves_array_in_dquotes(unit: &HirUnit, param: &ParamExpand) -> bool {
    if matches!(
        param.target,
        osh_hir::ParamTarget::Special(osh_hir::SpecialParam::AllAt)
    ) || matches!(param.subscript, Some(Subscript::At))
        || param.split_override == Some(true)
        || param.zsh_flags.iter().any(|f| {
            matches!(
                f,
                ZshParamFlag::SplitLines | ZshParamFlag::SplitOn(_) | ZshParamFlag::SplitWords
            ) || matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"@")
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
    let ifs_byte = first_ifs_byte(ctx);
    Ok(val.to_scalar(&[ifs_byte]))
}

pub(super) fn eval_param_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
    in_double_quotes: bool,
) -> Result<ParamVal, VmError> {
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
                        Some(osh_state::Value::DenseArray(_) | osh_state::Value::SparseArray(_))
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
        return Ok(ParamVal::Scalar(SmallBytes::from(if exists {
            "1"
        } else {
            "0"
        })));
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

    // O(1) fast path for direct subscript reads on lazy Zsh special associative tables
    // (`$commands[(e)ls]`, `$builtins[cd]`, `$functions[f]`, `$aliases[ll]`, `$options[x]`, ...).
    let (mut val, type_meta, target_sym) = if !has_indirect_p
        && !skip_sub_for_op_keys
        && !wants_keys_flag
        && let (osh_hir::ParamTarget::Named(sym), Some(sub)) = (&param.target, &param.subscript)
        && let Some(direct) = try_resolve_lazy_subscript(ctx, unit, *sym, sub)?
    {
        (direct, None, Some(*sym))
    } else {
        let need_meta = has_indirect_p
            || param
                .zsh_flags
                .iter()
                .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"t"));
        let resolved = resolve_target(ctx, unit, &param.target, in_double_quotes, need_meta)?;
        let mut val = resolved.val;
        let type_meta = resolved.type_meta;
        let target_sym = resolved.sym;

        // Zsh `(P)` flag: indirect variable lookup uses raw stored value (pre `-u`/`-l`).
        if has_indirect_p {
            let name = match &type_meta {
                Some((raw_v, _)) => raw_v.to_scalar_bytes(b' '),
                None => val.to_scalar(b" "),
            };
            if let Some(sym) = ctx.state.interner.lookup(name.as_bytes()) {
                val = resolve_named(ctx, sym)?.val;
            } else {
                val = ParamVal::Unset;
            }
        }

        if !skip_sub_for_op_keys && let Some(ref sub) = param.subscript {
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
            && !matches!(param.op, ParamOp::Length | ParamOp::Keys { .. })
            && matches!(param.target, osh_hir::ParamTarget::Named(_))
            && ctx.state.policy.array_base == ArrayBase::ZeroBased
            && let ParamVal::Array(elems) = val
        {
            val = ParamVal::Scalar(elems.into_iter().next().unwrap_or_default());
        }
        (val, type_meta, target_sym)
    };

    let mut consumed = ConsumedZshFlags::default();
    val = apply_param_op(
        ctx,
        unit,
        val,
        &param.op,
        &param.zsh_flags,
        param.split_override,
        target_sym,
        in_double_quotes,
        &mut consumed,
    )?;

    if !param.zsh_flags.is_empty() {
        let meta_ref = type_meta.as_ref().map(|(v, f)| (v, *f));
        val = apply_zsh_flags(ctx, val, &param.zsh_flags, meta_ref, consumed)?;
    }

    if !param.modifiers.is_empty() {
        val = apply_zsh_modifiers(ctx, unit, val, &param.modifiers)?;
    }

    if matches!(val, ParamVal::Unset)
        && ctx.state.policy.nounset
        && matches!(
            param.op,
            ParamOp::None | ParamOp::Trim { .. } | ParamOp::Replace { .. }
        )
    {
        return Err(VmError::Runtime("parameter not set".to_owned()));
    }

    Ok(val)
}

fn apply_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    sub: &Subscript,
    in_double_quotes: bool,
    wants_keys: bool,
    wants_values: bool,
) -> Result<ParamVal, VmError> {
    let base = ctx.state.policy.array_base;
    match sub {
        Subscript::At => Ok(val),
        Subscript::Star => {
            if in_double_quotes {
                let sep = first_ifs_byte(ctx);
                Ok(ParamVal::Scalar(val.to_scalar(&[sep])))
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
                ParamVal::Assoc(pairs) => Ok(lookup_assoc_pairs(pairs, &key)),
                other => {
                    let idx =
                        crate::arith::coerce_scalar_to_arith(ctx, key.as_bytes(), 0)?.to_int();
                    Ok(index_param_val(other, idx, base))
                }
            }
        }
        Subscript::Index(a) => match val {
            ParamVal::Assoc(pairs) => {
                let key = eval_assoc_key(ctx, unit, *a)?;
                Ok(lookup_assoc_pairs(pairs, &key))
            }
            other => {
                let idx = eval_arith(ctx, unit, *a)?.to_int();
                Ok(index_param_val(other, idx, base))
            }
        },
        Subscript::IndexOrKey { arith, key } => match val {
            ParamVal::Assoc(pairs) => {
                let k = expand_assoc_key_word(ctx, unit, *key)?;
                Ok(lookup_assoc_pairs(pairs, &k))
            }
            other => {
                let idx = eval_arith(ctx, unit, *arith)?.to_int();
                Ok(index_param_val(other, idx, base))
            }
        },
        Subscript::Slice {
            start,
            end,
            raw_key,
        } => {
            if let Some(key_w) = raw_key
                && let ParamVal::Assoc(pairs) = val
            {
                let k = expand_assoc_key_word(ctx, unit, *key_w)?;
                return Ok(lookup_assoc_pairs(pairs, &k));
            }
            let s_idx = eval_arith(ctx, unit, *start)?.to_int();
            let e_idx = match end {
                Some(e) => Some(eval_arith(ctx, unit, *e)?.to_int()),
                None => None,
            };
            Ok(slice_param_val(val, s_idx, e_idx, base))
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

fn lookup_assoc_pairs(pairs: Vec<(SmallBytes, SmallBytes)>, key: &SmallBytes) -> ParamVal {
    for (k, v) in pairs {
        if k == *key {
            return ParamVal::Scalar(v);
        }
    }
    ParamVal::Unset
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
    in_double_quotes: bool,
    consumed: &mut ConsumedZshFlags,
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
            if zsh_flags
                .iter()
                .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"c"))
            {
                consumed.char_count = true;
                let s = val.to_scalar(b" ");
                let count = match s.as_str() {
                    Ok(t) => t.chars().count(),
                    Err(_) => s.len(),
                };
                return Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())));
            }
            Ok(ParamVal::Scalar(SmallBytes::from(
                param_val_len(&val).to_string(),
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
            let name = val.to_scalar(b" ");
            if let Some(sym) = ctx.state.interner.lookup(name.as_bytes()) {
                Ok(resolve_named(ctx, sym)?.val)
            } else {
                Ok(ParamVal::Unset)
            }
        }
        ParamOp::Default { colon_null, word } => {
            if is_missing(&val, *colon_null) {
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
        ),
        ParamOp::ErrorIfUnset { colon_null, msg } => {
            if is_missing(&val, *colon_null) {
                let message = match msg {
                    Some(w) => expand_word_scalar(ctx, unit, *w)?,
                    None => SmallBytes::from("parameter null or not set"),
                };
                Err(VmError::Runtime(
                    String::from_utf8_lossy(message.as_bytes()).into_owned(),
                ))
            } else {
                Ok(val)
            }
        }
        ParamOp::Alternate { colon_null, word } => {
            if let Some(set_res) =
                ops::try_apply_array_set_op(ctx, unit, &val, *word, zsh_flags, in_double_quotes)?
            {
                return Ok(set_res);
            }
            if is_missing(&val, *colon_null) {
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
            let pat = compile_pattern_bytes(
                pat_bytes.as_bytes(),
                PatternOpts {
                    extended_glob: ctx.state.syntax.extended_glob,
                    ksh_glob: ctx.state.syntax.ksh_glob,
                    nocase: ctx.state.policy.glob_nocase,
                },
            );
            if special_trim {
                return Ok(ops::apply_substring_trim_op(
                    val, &pat, *side, *longest, zsh_flags,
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
            let pat_bytes = expand_word_pattern(ctx, unit, *pattern)?;
            let rep_bytes = expand_word_scalar(ctx, unit, *replacement)?;
            let pat = compile_pattern_bytes(
                pat_bytes.as_bytes(),
                PatternOpts {
                    extended_glob: ctx.state.syntax.extended_glob,
                    ksh_glob: ctx.state.syntax.ksh_glob,
                    nocase: ctx.state.policy.glob_nocase,
                },
            );
            if matches!(mode, osh_hir::ReplaceMode::Whole)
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
                    ops::replace_shortest(s.as_bytes(), &pat, rep_bytes.as_bytes(), *mode)
                }));
            }
            Ok(val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), *mode)))
        }
        ParamOp::CaseMod { mode, .. } => Ok(val.map_strings(|s| apply_case_mod(s, *mode))),
    }
}

fn is_missing(val: &ParamVal, colon_null: bool) -> bool {
    match val {
        ParamVal::Unset => true,
        ParamVal::Scalar(s) => colon_null && s.is_empty(),
        ParamVal::Array(v) => colon_null && v.is_empty(),
        ParamVal::Assoc(p) => colon_null && p.is_empty(),
    }
}

fn index_param_val(val: ParamVal, idx: i64, base: ArrayBase) -> ParamVal {
    match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => resolve_pos(idx, s.len(), base)
            .and_then(|pos| s.try_slice(pos..pos + 1))
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        ParamVal::Array(v) => resolve_pos(idx, v.len(), base)
            .and_then(|pos| v.get(pos).cloned())
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        ParamVal::Assoc(pairs) => {
            let key = SmallBytes::from(idx.to_string());
            pairs
                .into_iter()
                .find(|(k, _)| *k == key)
                .map_or(ParamVal::Unset, |(_, v)| ParamVal::Scalar(v))
        }
    }
}

fn slice_param_val(val: ParamVal, start: i64, end: Option<i64>, base: ArrayBase) -> ParamVal {
    match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => {
            let len = s.len();
            if len == 0 {
                return ParamVal::Scalar(SmallBytes::empty());
            }
            let sp = resolve_slice_start(start, len, base);
            let ep = match end {
                Some(e) => resolve_slice_end_inclusive(e, len, base),
                None => len,
            };
            if sp < ep && ep <= len {
                ParamVal::Scalar(s.slice(sp..ep))
            } else {
                ParamVal::Scalar(SmallBytes::empty())
            }
        }
        ParamVal::Array(v) => {
            let len = v.len();
            if len == 0 {
                return ParamVal::Array(Vec::new());
            }
            let sp = resolve_slice_start(start, len, base);
            let ep = match end {
                Some(e) => resolve_slice_end_inclusive(e, len, base),
                None => len,
            };
            if sp < ep && ep <= len {
                ParamVal::Array(v[sp..ep].to_vec())
            } else {
                ParamVal::Array(Vec::new())
            }
        }
        ParamVal::Assoc(_) => ParamVal::Array(Vec::new()),
    }
}

pub(super) fn first_ifs_byte<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>) -> u8 {
    ctx.state
        .interner
        .lookup(b"IFS")
        .and_then(|sym| ctx.state.scopes.get(sym, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .and_then(|val| val.to_scalar_bytes(b' ').as_bytes().first().copied())
        .unwrap_or(b' ')
}

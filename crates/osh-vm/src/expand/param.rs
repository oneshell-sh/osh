//! Parameter expansion engine (`$x`, `${x#pat}`, subscripts, defaults, trim/replace, flags).

pub(crate) mod backref;
mod fast;
pub(crate) mod label;
pub(crate) mod ops;
pub(crate) mod quote_ops;
pub(crate) mod slice_ops;
mod trim_ops;
mod unbraced;

use osh_core::{ArrayBase, ConcatMode, DialectId, SmallBytes, Symbol};
use osh_hir::{
    ArrayOp, BashTransform, HirUnit, LengthUnit, ParamExpand, ParamOp, ParamTarget, QuoteFlag,
    SpecialParam, Subscript,
};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::bash_ops;
use crate::expand::exists::eval_target_exists;
use crate::expand::lazy_params::{resolve_target, try_resolve_lazy_subscript};
use crate::expand::modifiers::apply_zsh_modifiers;
use crate::expand::param::slice_ops::{
    ParamTypeMeta, active_str_indexing, apply_colon_slice, apply_subscript,
    expand_fallback_word_fragment, join_with_ifs,
};
use crate::expand::param::unbraced::{
    append_ksh_suffix, has_unbraced_subscript, split_unbraced_ksh_subscripts,
};
use crate::expand::subscript::{apply_array_filter, param_val_len};
use crate::expand::var_ref;
use crate::expand::zsh_flags::{
    ParamVal, ZshFlagContext, apply_zsh_flags, describe_param_type, eval_flag_text,
    extract_assoc_kv, join_before_op,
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
    let assign_array_consumed_split = matches!(
        param.op,
        ParamOp::AssignDefault { .. } | ParamOp::AssignAlways { .. }
    ) && param.flags().assign_array
        && param.split_override == Some(true);
    let split_eligible = !assign_array_consumed_split
        && param
            .split_override
            .unwrap_or(!in_double_quotes && ctx.state.policy.word_split_default);
    let glob_eligible = !in_double_quotes
        && param
            .glob_override
            .unwrap_or(ctx.state.policy.glob_on_expansion);

    let mut eval = eval_param_value_full(
        ctx,
        unit,
        param,
        in_double_quotes,
        glob_eligible,
        split_eligible,
        true,
    )?;
    if let Some(word) = eval.fallback_word.take() {
        return Ok(word);
    }
    if let Some(segs) = eval.mixed_glob_segments {
        return Ok(WordFragment::Single(segs));
    }
    // Flags include `IFS` splitting among their steps.
    let split_eligible = split_eligible && param.zsh_flags.is_none();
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
    param.split_override == Some(true)
        || param.flags().splits()
        || keeps_elements_in_dquotes(unit, param)
}

/// Returns `true` for `"$@"`, `"${name[@]}"`, `"${(@)name}"` and operators that yield such words:
/// their elements stay separate even inside double quotes.
fn keeps_elements_in_dquotes(unit: &HirUnit, param: &ParamExpand) -> bool {
    matches!(param.target, ParamTarget::Special(SpecialParam::AllAt))
        || matches!(param.subscript, Some(Subscript::At))
        || param.flags().keep_array
        || match &param.op {
            ParamOp::Default { word, .. } | ParamOp::Alternate { word, .. } => {
                ops::word_preserves_array_fields(unit, *word)
            }
            ParamOp::Combine { op, .. } => matches!(op, ArrayOp::Zip | ArrayOp::ZipLongest),
            ParamOp::NamesWithPrefix { separate } => *separate,
            ParamOp::Slice { .. } | ParamOp::SliceText(_) => matches!(
                &param.target,
                ParamTarget::Nested(inner) if preserves_array_in_dquotes(unit, inner)
            ),
            _ => false,
        }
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
    eval_param_value_full(ctx, unit, param, in_double_quotes, false, false, false).map(|e| e.val)
}

struct ParamEvalFull {
    val: ParamVal,
    /// The word of `${name:-word}` or `${name:+word}`, expanded in place of a value.
    fallback_word: Option<WordFragment>,
    mixed_glob_segments: Option<Vec<Segment>>,
    preserve_dquote_arr: bool,
    force_glob: bool,
}

impl ParamEvalFull {
    const fn plain(val: ParamVal) -> Self {
        Self {
            val,
            fallback_word: None,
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
    keep_word_quoting: bool,
) -> Result<ParamEvalFull, VmError> {
    let eval = ParamEval {
        unit,
        place_unit: unit,
        param,
        written: param,
        known: None,
        in_double_quotes,
        base_glob_eligible,
        base_split_eligible,
        keep_word_quoting,
    };
    let ParamTarget::Indirect(inner) = &param.target else {
        return eval.run(ctx);
    };
    let var_ref::Followed {
        unit: place_unit,
        param: followed,
        value,
    } = var_ref::follow(ctx, unit, param, inner)?;
    let mut out = ParamEval {
        place_unit: &place_unit,
        param: &followed,
        known: value,
        ..eval
    }
    .run(ctx)?;
    out.preserve_dquote_arr |= preserves_array_in_dquotes(unit, &followed);
    Ok(out)
}

/// One parameter expansion with its target already known.
struct ParamEval<'a> {
    unit: &'a HirUnit,
    /// Owns the subscript of `param`; differs from `unit` if the target came from a reference.
    place_unit: &'a HirUnit,
    param: &'a ParamExpand,
    /// Replaces the value of the target.
    known: Option<ParamVal>,
    /// The expansion in `unit` that `param` stands for, which differs if it follows a reference.
    written: &'a ParamExpand,
    in_double_quotes: bool,
    base_glob_eligible: bool,
    base_split_eligible: bool,
    /// The caller builds a word: a fallback word keeps the quoting, globbing and splitting of its
    /// parts.
    keep_word_quoting: bool,
}

impl ParamEval<'_> {
    fn run<W: OsWorld, B: BuiltinDispatcher<W>>(
        self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ParamEvalFull, VmError> {
        let Self {
            unit,
            place_unit,
            param,
            known,
            written,
            in_double_quotes,
            base_glob_eligible,
            base_split_eligible,
            keep_word_quoting,
        } = self;
        if ctx.state.policy.array_base == ArrayBase::ZeroBased && has_unbraced_subscript(param) {
            let (base, suffix) = split_unbraced_ksh_subscripts(ctx, unit, param)?;
            let ev = eval_param_value_full(
                ctx,
                unit,
                &base,
                in_double_quotes,
                base_glob_eligible,
                base_split_eligible,
                false,
            )?;
            let mut out = ev.val.to_scalar(b" ").as_bytes().to_vec();
            out.extend_from_slice(suffix.as_bytes());
            return Ok(ParamEvalFull::plain(ParamVal::Scalar(SmallBytes::from(
                out,
            ))));
        }
        if let (ParamOp::NamesWithPrefix { .. }, ParamTarget::Named(prefix)) =
            (&param.op, &param.target)
        {
            return Ok(ParamEvalFull::plain(bash_ops::names_with_prefix(
                ctx, *prefix,
            )));
        }
        let flags = param.flags();

        if param.exists_test {
            let exists = if let Some(Subscript::Key(kw)) = param.subscript.as_ref()
                && matches!(
                    param.target,
                    ParamTarget::Named(sym)
                        if matches!(
                            ctx.state.scopes.get(sym, ctx.state.policy.scope_mode).and_then(|s| s.value.as_ref()),
                            Some(osh_state::Value::DenseArray(_))
                        )
                ) {
                let resolved =
                    resolve_target(ctx, place_unit, &param.target, in_double_quotes, false)?;
                match ops::pattern_subscript_exists(ctx, place_unit, &resolved.val, *kw)? {
                    Some(pat_exists) => pat_exists,
                    None => eval_target_exists(
                        ctx,
                        place_unit,
                        &param.target,
                        param.subscript.as_ref(),
                    )?,
                }
            } else {
                eval_target_exists(ctx, place_unit, &param.target, param.subscript.as_ref())?
            };
            return Ok(ParamEvalFull::plain(ParamVal::Scalar(SmallBytes::from(
                if exists { "1" } else { "0" },
            ))));
        }

        if known.is_none()
            && !(ctx.state.policy.dialect == DialectId::Bash && matches!(param.op, ParamOp::Length))
            && let Some(fast_val) = fast::try_eval_zero_clone_named(ctx, param)?
        {
            return Ok(ParamEvalFull::plain(fast_val));
        }

        let wants_keys_flag = flags.keys;
        let wants_values_flag = flags.values;
        let skip_sub_for_op_keys = matches!(param.op, ParamOp::Keys { .. });
        let is_slice = matches!(param.op, ParamOp::Slice { .. } | ParamOp::SliceText(_));
        // A slice and the flags see the elements; they are joined afterwards if the quotes demand it.
        // Bash applies any operator to each element of `${a[*]}` before joining.
        let is_zsh = ctx.state.policy.dialect == DialectId::Zsh;
        let join_at_subscript = in_double_quotes
            && !is_slice
            && param.zsh_flags.is_none()
            && (is_zsh
                || matches!(
                    param.op,
                    ParamOp::None | ParamOp::Default { .. } | ParamOp::Alternate { .. }
                ));

        // O(1) fast path for direct subscript reads on ScopeStack AssocArray/DenseArray values
        // (`$_comps[$k]`, `$ZSH_HIGHLIGHT_STYLES[$k]`, `$arr[$i]`) and lazy Zsh special tables
        // (`$commands[(e)ls]`, `$builtins[cd]`, `$functions[f]`, `$aliases[ll]`, `$options[x]`, ...).
        let (mut val, target_sym) = if let Some(val) = known {
            (val, None)
        } else if !flags.type_name
            && !skip_sub_for_op_keys
            && !wants_keys_flag
            && !wants_values_flag
            && let (ParamTarget::Named(sym), Some(sub)) = (&param.target, &param.subscript)
            && let Some(direct) =
                match slice_ops::try_resolve_direct_scope_subscript(ctx, place_unit, *sym, param)? {
                    Some(v) => Some(v),
                    None => try_resolve_lazy_subscript(ctx, place_unit, *sym, sub)?,
                }
        {
            (direct, Some(*sym))
        } else {
            let resolved = resolve_target(
                ctx,
                place_unit,
                &param.target,
                in_double_quotes && !is_slice,
                flags.type_name,
            )?;
            let mut val = resolved.val;
            let target_sym = resolved.sym;
            if matches!(val, ParamVal::Unset)
                && let Some(sym) = target_sym
                && let Some(sp) = bash_ops::try_resolve_bash_special(ctx, sym)
            {
                val = sp;
            }

            if flags.type_name {
                val = describe_type(resolved.type_meta);
            }
            if !skip_sub_for_op_keys && let Some(ref sub) = param.subscript {
                val = apply_subscript(
                    ctx,
                    place_unit,
                    val,
                    sub,
                    join_at_subscript,
                    wants_keys_flag,
                    wants_values_flag,
                )?;
            }

            if !skip_sub_for_op_keys
                && param.subscript.is_none()
                && (!matches!(param.op, ParamOp::Length | ParamOp::Keys { .. })
                    || (ctx.state.policy.dialect == DialectId::Bash
                        && matches!(param.op, ParamOp::Length)))
                && matches!(param.target, ParamTarget::Named(_))
                && ctx.state.policy.array_base == ArrayBase::ZeroBased
            {
                val = bash_ops::decay_bare_zero_based_array(ctx, target_sym, val);
            }
            (val, target_sym)
        };

        // In Bash `[@]` selects a list of elements, which is empty if there is no such array.
        let reads_elements = !matches!(
            param.op,
            ParamOp::Length
                | ParamOp::Transform(BashTransform::Assignment | BashTransform::Attributes)
        );
        if matches!(val, ParamVal::Unset)
            && ctx.state.policy.dialect == DialectId::Bash
            && param.subscript == Some(Subscript::At)
            && reads_elements
        {
            val = ParamVal::Array(Vec::new());
        }

        // Operators and the other flags see the selected keys and values as a plain list.
        if flags.keys || flags.values {
            val = extract_assoc_kv(val, flags.keys, flags.values);
        }

        let join_first = in_double_quotes && !keeps_elements_in_dquotes(unit, param);
        if join_first
            && is_zsh
            && matches!(
                param.op,
                ParamOp::Trim { .. } | ParamOp::Replace { .. } | ParamOp::Filter { .. }
            )
            && matches!(val, ParamVal::Array(_) | ParamVal::Assoc(_))
        {
            val = join_before_op(ctx, val, flags)?;
        }

        if matches!(
            param.op,
            ParamOp::Default { .. }
                | ParamOp::Alternate { .. }
                | ParamOp::AssignDefault { .. }
                | ParamOp::ErrorIfUnset { .. }
        ) {
            val = ops::as_tested_value(ctx, val, join_first);
        }
        if keep_word_quoting
            && param.zsh_flags.is_none()
            && param.modifiers.is_empty()
            && let Some(word) = ops::selected_fallback_word(&param.op, &val)
        {
            let fragment = expand_fallback_word_fragment(ctx, unit, param, word, in_double_quotes)?;
            return Ok(ParamEvalFull {
                fallback_word: Some(fragment),
                ..ParamEvalFull::plain(ParamVal::Unset)
            });
        }

        let is_missing = ops::is_missing_under_nounset(ctx, param, target_sym, &val)?;

        let mut default_glob_token = false;
        val = apply_param_op(
            ctx,
            unit,
            place_unit,
            val,
            param,
            written,
            target_sym,
            in_double_quotes,
            &mut default_glob_token,
        )?;

        if is_missing
            && matches!(
                param.op,
                ParamOp::None
                    | ParamOp::Length
                    | ParamOp::Trim { .. }
                    | ParamOp::Replace { .. }
                    | ParamOp::Filter { .. }
                    | ParamOp::Slice { .. }
                    | ParamOp::SliceText(_)
                    | ParamOp::Transform(_)
            )
        {
            let label =
                label::evaluated_label(ctx.state, (unit, written), (place_unit, param), target_sym);
            return Err(ops::unset_error(ctx.state, label.as_deref()));
        }

        let mut mixed_glob_segments = None;
        let mut force_glob = false;
        if let Some(flags) = &param.zsh_flags {
            force_glob = default_glob_token
                && !in_double_quotes
                && flags.quote == Some(QuoteFlag::Backslash);
            let outcome = apply_zsh_flags(
                ctx,
                unit,
                val,
                flags,
                ZshFlagContext {
                    in_double_quotes,
                    join_first,
                    base_glob_eligible: base_glob_eligible || force_glob,
                    split_on_ifs: base_split_eligible,
                },
            )?;
            val = outcome.val;
            mixed_glob_segments = outcome.mixed_glob_segments;
        }

        if !param.modifiers.is_empty() {
            val = apply_zsh_modifiers(ctx, unit, val, &param.modifiers)?;
            mixed_glob_segments = None;
        }

        Ok(ParamEvalFull {
            val,
            fallback_word: None,
            mixed_glob_segments,
            preserve_dquote_arr: false,
            force_glob,
        })
    }
}

/// `(t)`: the parameter's type, or nothing if it is unset.
fn describe_type(meta: Option<ParamTypeMeta>) -> ParamVal {
    meta.map_or(ParamVal::Unset, |(value, flags, tied)| {
        ParamVal::Scalar(describe_param_type(&value, flags, tied))
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "operator evaluation threads quoting context alongside target metadata"
)]
fn apply_param_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    place_unit: &HirUnit,
    val: ParamVal,
    param: &ParamExpand,
    written: &ParamExpand,
    target_sym: Option<Symbol>,
    in_double_quotes: bool,
    default_glob_token: &mut bool,
) -> Result<ParamVal, VmError> {
    let flags = param.flags();
    match &param.op {
        ParamOp::None => Ok(val),
        ParamOp::Length => {
            let indexing = active_str_indexing(ctx);
            let count = match flags.length_unit {
                None => param_val_len(&val, indexing),
                Some(LengthUnit::Chars) => {
                    param_val_len(&ParamVal::Scalar(val.to_scalar(b" ")), indexing)
                }
                Some(unit) => {
                    let sep = match &flags.split {
                        Some(text) => Some(eval_flag_text(ctx, text)?),
                        None => None,
                    };
                    let sep = sep.as_ref().map(SmallBytes::as_bytes);
                    ops::count_words_zsh(&val, sep, unit == LengthUnit::AllWords)
                }
            };
            Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())))
        }
        ParamOp::Keys { .. } => Ok(bash_ops::eval_param_keys(ctx, val, target_sym)),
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
        ParamOp::AssignDefault { colon_null, word } => {
            let place = ops::Place {
                unit: place_unit,
                sym: target_sym,
            };
            ops::apply_assign_default_op(ctx, unit, place, val, Some(*colon_null), *word, param)
        }
        ParamOp::AssignAlways { word } => {
            let place = ops::Place {
                unit: place_unit,
                sym: target_sym,
            };
            ops::apply_assign_default_op(ctx, unit, place, val, None, *word, param)
        }
        ParamOp::ErrorIfUnset { colon_null, msg } => {
            if !ops::is_missing(&val, *colon_null) {
                return Ok(val);
            }
            let message = match msg {
                Some(w) => expand_word_scalar(ctx, unit, *w)?,
                None if *colon_null && ctx.state.policy.dialect != DialectId::Zsh => {
                    SmallBytes::from("parameter null or not set")
                }
                None => SmallBytes::from("parameter not set"),
            };
            let text = String::from_utf8_lossy(message.as_bytes());
            let full = match label::evaluated_label(
                ctx.state,
                (unit, written),
                (place_unit, param),
                target_sym,
            ) {
                Some(name) => format!("{name}: {text}"),
                None => text.into_owned(),
            };
            Err(ops::missing_value_error(ctx.state, full))
        }
        ParamOp::Alternate { colon_null, word } => {
            if ops::is_missing(&val, *colon_null) {
                // `"${@+word}"` without parameters is no word at all in Bash.
                let is_list = matches!(val, ParamVal::Unset)
                    && ctx.state.policy.dialect == DialectId::Bash
                    && keeps_elements_in_dquotes(unit, param);
                Ok(if is_list {
                    ParamVal::Array(Vec::new())
                } else {
                    ParamVal::Scalar(SmallBytes::empty())
                })
            } else if ops::word_preserves_array_fields(unit, *word) {
                let fields = expand_word_fields_with_glob(ctx, unit, *word, GlobMode::Disabled)?;
                Ok(ParamVal::Array(fields))
            } else {
                Ok(ParamVal::Scalar(expand_word_scalar(ctx, unit, *word)?))
            }
        }
        ParamOp::Combine { op, word } => {
            let lhs_label = label::param_label(ctx.state, place_unit, target_sym, param);
            ops::combine_arrays(
                ctx,
                unit,
                &val,
                *op,
                *word,
                in_double_quotes && !flags.keep_array,
                lhs_label.as_deref(),
            )
        }
        ParamOp::Slice { .. } | ParamOp::SliceText(_) => apply_colon_slice(ctx, unit, param, val),
        ParamOp::Filter { pattern } => apply_array_filter(ctx, unit, val, *pattern, flags),
        ParamOp::Trim {
            side,
            longest,
            pattern,
        } => trim_ops::apply_trim_op(ctx, unit, val, *side, *longest, *pattern, flags),
        ParamOp::Replace {
            mode,
            pattern,
            replacement,
        } => trim_ops::apply_replace_op(ctx, unit, val, *mode, *pattern, *replacement, flags),
        ParamOp::Transform(op) => {
            let whole_array = matches!(param.subscript, Some(Subscript::At | Subscript::Star));
            Ok(bash_ops::apply_bash_transform(
                ctx,
                val,
                *op,
                target_sym,
                whole_array,
            ))
        }
        ParamOp::NamesWithPrefix { .. } => Ok(val),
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

//! Parameter expansion operator dispatch (`${#x}`, `${x:-w}`, `${x#p}`, `${x/p/r}`, `${x@op}`, ...).

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{HirUnit, LengthUnit, ParamExpand, ParamOp, Subscript};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::bash_ops;
use crate::expand::param::keeps_elements_in_dquotes;
use crate::expand::param::label;
use crate::expand::param::ops;
use crate::expand::param::slice_ops::{ParamTypeMeta, active_str_indexing, apply_colon_slice};
use crate::expand::param::trim_ops;
use crate::expand::subscript::{apply_array_filter, param_val_len};
use crate::expand::zsh_flags::{ParamVal, describe_param_type, eval_flag_text};
use crate::expand::{GlobMode, expand_word_fields_with_glob, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// `(t)`: the parameter's type, or nothing if it is unset.
pub(super) fn describe_type(meta: Option<ParamTypeMeta>) -> ParamVal {
    meta.map_or(ParamVal::Unset, |(value, flags, tied)| {
        ParamVal::Scalar(describe_param_type(&value, flags, tied))
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "operator evaluation threads quoting context alongside target metadata"
)]
pub(super) fn apply_param_op<W: OsWorld, B: BuiltinDispatcher<W>>(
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
            let count = if ctx.state.core.options.dialect == DialectId::Bash
                && matches!(param.subscript, Some(Subscript::At | Subscript::Star))
                && matches!(val, ParamVal::Scalar(_))
            {
                1
            } else {
                match flags.length_unit {
                    None => param_val_len(&val, &indexing),
                    Some(LengthUnit::Chars) => {
                        param_val_len(&ParamVal::Scalar(val.to_scalar(b" ")), &indexing)
                    }
                    Some(unit) => {
                        let sep = match &flags.split {
                            Some(text) => Some(eval_flag_text(ctx, text)?),
                            None => None,
                        };
                        let sep = sep.as_ref().map(SmallBytes::as_bytes);
                        ops::count_words_zsh(&val, sep, unit == LengthUnit::AllWords)
                    }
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
            let equals_opt = ctx.state.core.options.get(osh_core::OptId::Equals);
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
            let is_sh_empty_all = ctx.state.core.options.emulation == osh_state::EmulationMode::Sh
                && matches!(
                    param.target,
                    osh_hir::ParamTarget::Special(
                        osh_hir::SpecialParam::AllAt | osh_hir::SpecialParam::AllStar
                    )
                )
                && matches!(&val, ParamVal::Array(v) if v.is_empty());
            if !is_sh_empty_all && !ops::is_missing(&val, *colon_null) {
                return Ok(val);
            }
            let message = match msg {
                Some(w) => expand_word_scalar(ctx, unit, *w)?,
                None if *colon_null
                    && ctx.state.core.options.dialect.caps().diag_style
                        == osh_core::DiagStyle::PosixBash =>
                {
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
                    && ctx.state.core.options.dialect == DialectId::Bash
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
        ParamOp::BadSubst(msg) => Err(bad_subst_error(ctx.state, msg)),
    }
}

pub(super) fn bad_subst_error(state: &osh_state::ShellState, msg: &SmallBytes) -> VmError {
    let text = if msg.is_empty() {
        "bad substitution".to_owned()
    } else {
        String::from_utf8_lossy(msg.as_bytes()).into_owned()
    };
    if state.core.options.dialect == DialectId::Bash
        && !state.core.interactive
        && state.core.eval_context.is_empty()
    {
        VmError::Fatal(text)
    } else {
        VmError::Runtime(text)
    }
}

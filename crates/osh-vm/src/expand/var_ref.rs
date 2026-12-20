//! Parameter references held in values: `${(P)ref}`, `${!ref}`, and the operand of `-v`.
//!
//! The text is parsed by the frontend, so a reference means the same as if it had been written in
//! `${...}`.

use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, is_valid_ident};
use osh_hir::{HirUnit, ParamExpand, ParamTarget, SpecialParam, Subscript, VarRef};
use osh_sys::OsWorld;

use crate::arith::eval_arith;
use crate::error::VmError;
use crate::expand::bash_ops::try_eval_bash_nameref_name;
use crate::expand::exists::eval_target_exists;
use crate::expand::lazy_params::{resolve_named_with_meta, resolve_target};
use crate::expand::lazy_tables::check_indexed_exists;
use crate::expand::param::label::param_label;
use crate::expand::param::ops::found_something;
use crate::expand::param::{eval_param_value, expand_param_scalar};
use crate::expand::subscript::{finds_first_index, try_apply_pattern_subscript};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Parses the reference at the start of `text`.
fn parse<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &[u8],
) -> Result<Option<VarRef>, VmError> {
    if !text.is_empty() && text.iter().all(u8::is_ascii_digit) {
        let n = std::str::from_utf8(text)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        return Ok(Some(VarRef {
            unit: HirUnit::new(ctx.state.policy.dialect),
            param: ParamExpand::of(ParamTarget::Positional(n)),
            len: text.len(),
        }));
    }
    if is_valid_ident(text) {
        return Ok(Some(VarRef {
            unit: HirUnit::new(ctx.state.policy.dialect),
            param: ParamExpand::named(ctx.state.intern(text)),
            len: text.len(),
        }));
    }
    let dialect = ctx.state.policy.dialect;
    let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) else {
        return Ok(None);
    };
    let opts = ctx.state.syntax;
    (parser.var_ref)(Arc::make_mut(&mut ctx.state.interner), &opts, text).map_err(VmError::Runtime)
}

/// What an indirect expansion refers to.
pub(super) struct Followed {
    /// Owns the subscript of `param`.
    pub(super) unit: HirUnit,
    /// The outer expansion, applied to the referenced parameter.
    pub(super) param: ParamExpand,
    /// The value, if it is not simply that of `param`.
    pub(super) value: Option<ParamVal>,
}

/// Resolves `outer`, whose target is the parameter named by the value of `inner`.
pub(super) fn follow<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    outer: &ParamExpand,
    inner: &ParamExpand,
) -> Result<Followed, VmError> {
    let is_bash = ctx.state.policy.dialect != DialectId::Zsh;
    // `${!ref}` on a nameref is the name it refers to.
    if let (ParamTarget::Named(sym), None) = (&inner.target, &inner.subscript)
        && let Some(name) = try_eval_bash_nameref_name(ctx, *sym)
    {
        return Ok(Followed {
            unit: HirUnit::new(ctx.state.policy.dialect),
            param: ParamExpand {
                target: inner.target.clone(),
                ..outer.clone()
            },
            value: Some(name),
        });
    }
    let name = if is_bash {
        let val = match eval_param_value(ctx, unit, inner, false) {
            // `set -u` does not change what the message says.
            Err(VmError::Fatal(_)) if ctx.state.policy.nounset => ParamVal::Unset,
            val => val?,
        };
        if matches!(val, ParamVal::Unset) {
            if !matches!(inner.target, ParamTarget::Named(_))
                && matches!(
                    outer.op,
                    osh_hir::ParamOp::Default { .. }
                        | osh_hir::ParamOp::Alternate { .. }
                        | osh_hir::ParamOp::AssignDefault { .. }
                        | osh_hir::ParamOp::ErrorIfUnset { .. }
                )
            {
                return Ok(Followed {
                    unit: HirUnit::new(ctx.state.policy.dialect),
                    param: outer.clone(),
                    value: Some(ParamVal::Unset),
                });
            }
            let sym = match inner.target {
                ParamTarget::Named(sym) => Some(sym),
                _ => None,
            };
            let label = param_label(ctx.state, unit, sym, inner).unwrap_or_default();
            return Err(VmError::Runtime(format!(
                "{label}: invalid indirect expansion"
            )));
        }
        if matches!(
            inner.target,
            ParamTarget::Special(SpecialParam::AllAt | SpecialParam::AllStar)
        ) && matches!(&val, ParamVal::Array(v) if v.is_empty())
        {
            return Ok(Followed {
                unit: HirUnit::new(ctx.state.policy.dialect),
                param: outer.clone(),
                value: Some(ParamVal::Scalar(osh_core::SmallBytes::empty())),
            });
        }
        val.to_scalar(b" ")
    } else {
        // `typeset -u` and the like change how a value is shown, not the name it holds.
        let stored = match (&inner.target, &inner.subscript) {
            (ParamTarget::Named(sym), None) => resolve_named_with_meta(ctx, *sym, true)?
                .type_meta
                .map(|(value, ..)| value.to_scalar_bytes(b' ')),
            _ => None,
        };
        match stored {
            Some(name) => name,
            None => expand_param_scalar(ctx, unit, inner)?,
        }
    };
    let found = parse(ctx, name.as_bytes())?;
    if is_bash && found.is_none() {
        return Err(VmError::Runtime(format!(
            "{}: invalid variable name",
            String::from_utf8_lossy(name.as_bytes())
        )));
    }
    let VarRef {
        unit,
        param: target,
        ..
    } = found.unwrap_or_else(|| VarRef {
        unit: HirUnit::new(ctx.state.policy.dialect),
        param: ParamExpand::named(ctx.state.intern(b"")),
        len: 0,
    });
    // `(t)` describes the whole parameter, not the element.
    let subscript = target.subscript.filter(|_| !outer.flags().type_name);
    Ok(Followed {
        unit,
        param: ParamExpand {
            target: target.target,
            subscript,
            ..outer.clone()
        },
        value: None,
    })
}

/// `-v text`: whether `text` names a parameter or an element that has a value (`test -v`).
pub(crate) fn is_set<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &[u8],
) -> Result<bool, VmError> {
    is_set_inner(ctx, text, true)
}

/// `-v text` inside `[[ -v ... ]]` where word expansion already evaluated the subscript once.
pub(crate) fn is_set_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &[u8],
) -> Result<bool, VmError> {
    is_set_inner(ctx, text, false)
}

fn is_set_inner<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &[u8],
    allow_assoc_reexpand: bool,
) -> Result<bool, VmError> {
    if ctx.state.policy.dialect == DialectId::Bash
        && let Some(open) = text.iter().position(|&b| b == b'[')
        && text.ends_with(b"]")
        && is_valid_ident(&text[..open])
        && let Some(sym) = ctx.state.interner.lookup(&text[..open])
    {
        let sub = &text[open + 1..text.len() - 1];
        let is_assoc = ctx
            .state
            .scopes
            .try_get(sym, ctx.state.policy.scope_mode)?
            .is_some_and(|slot| {
                matches!(slot.value, Some(osh_state::Value::AssocArray(_)))
                    || slot.flags.contains(osh_state::VarFlags::ASSOC)
            });
        if is_assoc {
            let expanded_sub;
            let eff_sub = if allow_assoc_reexpand
                && ctx.state.get_bash_shopt("assoc_expand_once") != Some(true)
                && (sub.contains(&b'$')
                    || sub.contains(&b'`')
                    || sub.contains(&b'\\')
                    || sub.contains(&b'"')
                    || sub.contains(&b'\''))
            {
                expanded_sub = ctx.host.expand_text(
                    ctx.state,
                    ctx.world,
                    osh_core::SmallBytes::from_slice(sub),
                )?;
                expanded_sub.as_bytes()
            } else {
                sub
            };
            return Ok(ctx
                .state
                .scopes
                .try_get(sym, ctx.state.policy.scope_mode)?
                .and_then(|slot| slot.value.as_ref())
                .and_then(|v| v.get_assoc(eff_sub))
                .is_some());
        }
        if ctx
            .state
            .scopes
            .try_get(sym, ctx.state.policy.scope_mode)?
            .is_some()
            && ctx.state.get_bash_shopt("array_expand_once") == Some(true)
            && (sub.windows(2).any(|w| w == b"$(") || sub.contains(&b'`'))
        {
            crate::arith::str_eval::eval_arith_str_strict_preprocessed(ctx, sub, 0)?;
            return Ok(false);
        }
    }
    let Some(VarRef { unit, param, len }) = parse(ctx, text)? else {
        return Ok(false);
    };
    if len != text.len() {
        return Ok(false);
    }
    if ctx.state.policy.dialect == DialectId::Zsh {
        is_set_zsh(ctx, &unit, &param)
    } else {
        is_set_bash(ctx, &unit, &param)
    }
}

fn is_set_zsh<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
) -> Result<bool, VmError> {
    let Some(subscript) = &param.subscript else {
        return Ok(!matches!(
            param.target,
            ParamTarget::Special(SpecialParam::AllAt | SpecialParam::AllStar)
        ) && eval_target_exists(ctx, unit, &param.target, None)?);
    };
    let val = resolve_target(ctx, unit, &param.target, false, false)?.val;
    if matches!(val, ParamVal::Unset | ParamVal::Scalar(_)) {
        return Ok(false);
    }
    match subscript {
        Subscript::At | Subscript::Star => Ok(false),
        Subscript::Slice {
            start,
            end: Some(end),
            ..
        } => {
            let ParamVal::Array(elems) = &val else {
                return Ok(false);
            };
            let len = elems.len() as i64;
            let mut position = |id| -> Result<Option<i64>, VmError> {
                let index = eval_arith(ctx, unit, id)?.to_int();
                let position = if index < 0 {
                    len + index
                } else if ctx.state.policy.array_base == ArrayBase::OneBased {
                    index - 1
                } else {
                    index
                };
                Ok((0..len).contains(&position).then_some(position))
            };
            let (first, last) = (position(*start)?, position(*end)?);
            Ok(first.is_some() && last.is_some() && first <= last)
        }
        _ => {
            if let Subscript::Key(word) = subscript
                && let Some(found) =
                    try_apply_pattern_subscript(ctx, unit, &val, *word, false, false)?
            {
                return Ok(match (&val, &found) {
                    // `(i)` gives an index past the end if nothing matched.
                    (ParamVal::Array(elems), ParamVal::Scalar(index))
                        if finds_first_index(unit, *word) =>
                    {
                        check_indexed_exists(
                            elems.len(),
                            index.as_bytes(),
                            ctx.state.policy.array_base,
                        )
                    }
                    _ => found_something(&found),
                });
            }
            eval_target_exists(ctx, unit, &param.target, param.subscript.as_ref())
        }
    }
}

fn is_set_bash<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
) -> Result<bool, VmError> {
    match (&param.target, &param.subscript) {
        (ParamTarget::Special(special), _) => return Ok(*special == SpecialParam::Arg0),
        // A reference to an element is never "set" itself.
        (ParamTarget::Named(sym), None)
            if ctx
                .state
                .scopes
                .resolve_nameref_subscript(*sym, ctx.state.policy.scope_mode)?
                .is_some() =>
        {
            return Ok(false);
        }
        _ => {}
    }
    let whole = matches!(param.subscript, Some(Subscript::At | Subscript::Star));
    // An index out of range is just not set.
    Ok(match eval_param_value(ctx, unit, param, false) {
        Ok(ParamVal::Unset) | Err(VmError::Runtime(_) | VmError::Arith(_)) => false,
        Ok(ParamVal::Scalar(_)) => true,
        Ok(ParamVal::Array(elems)) => !elems.is_empty(),
        // `h[@]` looks for the key `@`.
        Ok(ParamVal::Assoc(pairs)) => {
            let key: &[u8] = if whole { b"@" } else { b"0" };
            pairs.iter().any(|(k, _)| k.as_bytes() == key)
        }
        Err(err) => return Err(err),
    })
}

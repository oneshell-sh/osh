//! Whether a parameter or an element of it exists (`${+name[sub]}`, `-v`).

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{HirUnit, ParamTarget, Subscript};
use osh_state::{ScopeKind, Value};
use osh_sys::OsWorld;

use crate::arith::{eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::bash_params::resolve_bash_param;
use crate::expand::expand_word_scalar;
use crate::expand::lazy_params::{history, lookup_lazy_assoc_entry, resolve_target};
use crate::expand::lazy_tables::{
    LazyKind, ZSH_RESWORDS, build_colon_array, build_fpath_array, check_indexed_exists,
    is_lazy_assoc_table, lookup_lazy_spec, lookup_scope_scalar,
};
use crate::expand::subscript::{expand_assoc_key_word, expand_subscript_key_word};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates `${+name}` or `${+table[key]}` including all lazy Zsh special parameters.
pub(crate) fn eval_lazy_exists<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    key: Option<&[u8]>,
) -> bool {
    if let Some(sym) = ctx.state.core.interner.lookup(name)
        && let Some(slot) = ctx.state.core.scopes.get(sym)
        && let Some(ref val) = slot.value
    {
        return match key {
            None => true,
            Some(k) => match val {
                Value::AssocArray(_) => val.get_assoc(k).is_some(),
                _ => std::str::from_utf8(k)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .is_some_and(|idx| {
                        val.get_indexed(idx, ctx.state.core.options.array_base())
                            .is_some()
                    }),
            },
        };
    }

    if ctx.state.core.options.dialect != DialectId::Zsh {
        return match (resolve_bash_param(ctx, name), key) {
            (ParamVal::Unset, _) => false,
            (ParamVal::Array(elements), Some(key)) => {
                check_indexed_exists(elements.len(), key, ctx.state.core.options.array_base())
            }
            (ParamVal::Assoc(pairs), Some(key)) => pairs.iter().any(|(k, _)| k.as_bytes() == key),
            (ParamVal::Scalar(_), Some(key)) => key == b"0",
            (_, None) => true,
        };
    }
    let Some(spec) = lookup_lazy_spec(name) else {
        return false;
    };
    let Some(k) = key else {
        return if name == b"PATH" {
            lookup_scope_scalar(ctx, b"path").is_some()
        } else if ctx.state.session.modules.is_param_feature_enabled(name) {
            crate::expand::lazy_params::ensure_term_module_loaded(ctx.state, name);
            true
        } else {
            false
        };
    };
    if !ctx.state.session.modules.is_param_feature_enabled(name) {
        return false;
    }
    crate::expand::lazy_params::ensure_term_module_loaded(ctx.state, name);

    match spec.kind {
        LazyKind::Assoc => match name {
            b"functions" | b"functions_source" => {
                ctx.state.core.interner.lookup(k).is_some_and(|s| {
                    ctx.state.core.functions.contains(s) || ctx.state.session.autoloads.contains(s)
                })
            }
            b"mapfile" => crate::expand::lazy_params::mapfile_entry_exists(ctx.world, k),
            b"parameters" => k == b"parameters" || eval_lazy_exists(ctx, k, None),
            _ => !matches!(
                lookup_lazy_assoc_entry(ctx, name, k),
                Ok(None | Some(ParamVal::Unset)) | Err(_)
            ),
        },
        LazyKind::Array => {
            let Some(len) = lazy_array_len(ctx, name) else {
                return false;
            };
            check_indexed_exists(len, k, ctx.state.core.options.array_base())
        }
        LazyKind::Scalar | LazyKind::Integer => false,
    }
}

fn lazy_array_len<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
) -> Option<usize> {
    Some(match name {
        b"pipestatus" => ctx.state.core.pipestatus.len(),
        b"argv" => ctx.state.core.scopes.positional_params().len(),
        b"dirstack" => ctx.state.session.dir_stack.len(),
        b"zsh_scheduled_events" => ctx.state.session.sched_events.len(),
        b"reswords" => ZSH_RESWORDS
            .iter()
            .filter(|&&rw| !ctx.state.core.disabled_reswords.contains(rw.as_bytes()))
            .count(),
        b"dis_reswords" => ctx.state.core.disabled_reswords.len(),
        b"funcstack" | b"functrace" | b"funcfiletrace" | b"funcsourcetrace" => ctx
            .state
            .core
            .scopes
            .frames
            .iter()
            .filter(|f| matches!(f.kind, ScopeKind::Function { .. }))
            .count(),
        b"path" => build_colon_array(ctx, b"PATH").map_or(0, |v| v.len()),
        b"fpath" => match build_fpath_array(ctx) {
            ParamVal::Array(v) => v.len(),
            _ => 0,
        },
        b"zsh_eval_context" => ctx.state.core.eval_context.len(),
        b"historywords" => match history::build_historywords(ctx.state) {
            ParamVal::Array(v) => v.len(),
            _ => 0,
        },
        b"epochtime" => 2,
        _ => return None,
    })
}

pub(super) fn eval_target_exists<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: &ParamTarget,
    subscript: Option<&Subscript>,
) -> Result<bool, VmError> {
    match target {
        ParamTarget::Named(sym) => {
            let Some(name_bytes) = ctx
                .state
                .core
                .interner
                .try_resolve(*sym)
                .map(<[u8]>::to_vec)
            else {
                return Ok(false);
            };
            let is_assoc = ctx
                .state
                .core
                .scopes
                .get(*sym)
                .and_then(|s| s.value.as_ref())
                .is_some_and(|v| matches!(v, Value::AssocArray(_)))
                || is_lazy_assoc_table(&name_bytes);
            if ctx.state.core.options.dialect == DialectId::Zsh
                && let Some(sub) = subscript
                && selects_from_set_param(ctx, unit, *sym, sub, is_assoc)?
            {
                return Ok(eval_lazy_exists(ctx, &name_bytes, None));
            }
            let key = match subscript {
                None | Some(Subscript::At | Subscript::Star) => None,
                Some(Subscript::Key(w)) => Some(if is_assoc {
                    expand_assoc_key_word(ctx, unit, *w)?
                } else {
                    expand_word_scalar(ctx, unit, *w)?
                }),
                Some(Subscript::Index(a)) => Some(if is_assoc {
                    eval_assoc_key(ctx, unit, *a)?
                } else {
                    eval_arith(ctx, unit, *a)?.to_small_bytes()
                }),
                Some(Subscript::IndexOrKey { arith, key }) => Some(if is_assoc {
                    expand_assoc_key_word(ctx, unit, *key)?
                } else {
                    eval_arith(ctx, unit, *arith)?.to_small_bytes()
                }),
                Some(Subscript::Slice { start, raw_key, .. }) => {
                    Some(if is_assoc && let Some(kw) = raw_key {
                        expand_assoc_key_word(ctx, unit, *kw)?
                    } else {
                        eval_arith(ctx, unit, *start)?.to_small_bytes()
                    })
                }
            };
            Ok(eval_lazy_exists(
                ctx,
                &name_bytes,
                key.as_ref().map(SmallBytes::as_bytes),
            ))
        }
        ParamTarget::Positional(0) | ParamTarget::Special(_) => Ok(true),
        ParamTarget::Positional(n) => {
            Ok(ctx.state.core.scopes.positional_params().len() >= *n as usize)
        }
        ParamTarget::Nested(_) | ParamTarget::Indirect(_) => Ok(!matches!(
            resolve_target(ctx, unit, target, false, false)?.val,
            ParamVal::Unset
        )),
    }
}

/// Zsh only looks up single elements: `${+name[sub]}` with a range, a search in an associative
/// array, or characters of a scalar is 1 whenever `name` is set.
fn selects_from_set_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    sub: &Subscript,
    is_assoc: bool,
) -> Result<bool, VmError> {
    if is_assoc {
        let Subscript::Key(word) = sub else {
            return Ok(false);
        };
        let (flags, _) = expand_subscript_key_word(ctx, unit, *word)?;
        return Ok(flags.is_some_and(|flags| flags.has_mode()));
    }
    Ok(matches!(sub, Subscript::Slice { .. })
        || matches!(
            ctx.state
                .core
                .scopes
                .get(sym)
                .and_then(|slot| slot.value.as_ref()),
            Some(Value::Scalar(_) | Value::Integer(_) | Value::Float(_))
        ))
}

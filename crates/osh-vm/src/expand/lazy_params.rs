//! Lazy Zsh special parameters (`$commands`, `$functions`, `$builtins`, `$aliases`, `$options`, etc.).

use osh_core::{SmallBytes, Symbol};
use osh_hir::{HirUnit, ParamTarget, SpecialParam, Subscript};
use osh_state::{Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::{eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::param::{eval_param_value, first_ifs_byte};
use crate::expand::zsh_flags::{ParamVal, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates `${+name}` or `${+table[key]}` including lazy Zsh special tables.
pub(crate) fn eval_lazy_exists<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    key: Option<&[u8]>,
) -> bool {
    if let Some(sym) = ctx.state.interner.lookup(name)
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        return match key {
            None => true,
            Some(k) => match val {
                Value::AssocArray(_) => val.get_assoc(k).is_some(),
                _ => std::str::from_utf8(k)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .is_some_and(|idx| val.get_indexed(idx, ctx.state.policy.array_base).is_some()),
            },
        };
    }

    match (name, key) {
        (b"commands", None)
        | (b"functions", None)
        | (b"builtins", None)
        | (b"aliases", None)
        | (b"options", None)
        | (b"pipestatus", None)
        | (b"SECONDS", None)
        | (b"RANDOM", None)
        | (b"ZSH_SUBSHELL", None) => true,
        (b"commands", Some(cmd)) => ctx.resolve_command_path(cmd).is_some(),
        (b"functions", Some(f)) => ctx
            .state
            .interner
            .lookup(f)
            .is_some_and(|sym| ctx.state.functions.contains(sym)),
        (b"builtins", Some(b)) => ctx.builtins.is_builtin(b, ctx.state.policy.dialect),
        (b"aliases", Some(a)) => ctx.state.interner.lookup(a).is_some_and(|sym| {
            ctx.state.aliases.get_normal(sym).is_some()
                || ctx.state.aliases.get_global(sym).is_some()
        }),
        (b"options", Some(opt)) => std::str::from_utf8(opt)
            .ok()
            .and_then(|s| ctx.state.get_zsh_option(s))
            .is_some(),
        (b"pipestatus", Some(k)) => std::str::from_utf8(k)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|idx| {
                let arr = Value::DenseArray(
                    ctx.state
                        .pipestatus
                        .iter()
                        .map(|st| SmallBytes::from(st.code().to_string()))
                        .collect(),
                );
                arr.get_indexed(idx, ctx.state.policy.array_base).is_some()
            }),
        _ => false,
    }
}

pub(super) fn eval_target_exists<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: &ParamTarget,
    subscript: Option<&Subscript>,
) -> Result<bool, VmError> {
    match target {
        ParamTarget::Named(sym) => {
            let Some(name_bytes) = ctx.state.interner.try_resolve(*sym).map(<[u8]>::to_vec) else {
                return Ok(false);
            };
            let is_assoc_target = ctx
                .state
                .scopes
                .get(*sym, ctx.state.policy.scope_mode)
                .and_then(|s| s.value.as_ref())
                .is_some_and(|v| matches!(v, Value::AssocArray(_)))
                || matches!(
                    name_bytes.as_slice(),
                    b"commands" | b"functions" | b"builtins" | b"aliases" | b"options"
                );
            let key = match subscript {
                None | Some(Subscript::At | Subscript::Star) => None,
                Some(Subscript::Key(w)) => Some(expand_word_scalar(ctx, unit, *w)?),
                Some(Subscript::Index(a)) => {
                    if is_assoc_target {
                        Some(eval_assoc_key(ctx, unit, *a)?)
                    } else {
                        Some(eval_arith(ctx, unit, *a)?.to_small_bytes())
                    }
                }
                Some(Subscript::Slice { start, .. }) => {
                    Some(eval_arith(ctx, unit, *start)?.to_small_bytes())
                }
                Some(Subscript::Fish(_)) => None,
            };
            Ok(eval_lazy_exists(
                ctx,
                &name_bytes,
                key.as_ref().map(SmallBytes::as_bytes),
            ))
        }
        ParamTarget::Positional(n) => {
            if *n == 0 {
                Ok(true)
            } else {
                Ok(ctx.state.scopes.positional_params().len() >= *n as usize)
            }
        }
        ParamTarget::Special(_) => Ok(true),
        ParamTarget::Nested(inner) => {
            let v = eval_param_value(ctx, unit, inner, false)?;
            Ok(!matches!(v, ParamVal::Unset))
        }
    }
}

/// Resolved parameter target value paired with optional variable metadata and symbol.
pub(super) struct ResolvedTarget {
    pub(super) val: ParamVal,
    pub(super) type_meta: Option<(Value, VarFlags)>,
    pub(super) sym: Option<Symbol>,
}

pub(super) fn resolve_target<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: &ParamTarget,
    in_double_quotes: bool,
) -> Result<ResolvedTarget, VmError> {
    match target {
        ParamTarget::Named(sym) => resolve_named(ctx, *sym),
        ParamTarget::Positional(n) => {
            if *n == 0 {
                let arg0 = ctx
                    .state
                    .interner
                    .lookup(b"0")
                    .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
                    .and_then(|slot| slot.value.as_ref())
                    .map_or_else(|| SmallBytes::from("osh"), |v| v.to_scalar_bytes(b' '));
                return Ok(ResolvedTarget {
                    val: ParamVal::Scalar(arg0),
                    type_meta: None,
                    sym: None,
                });
            }
            let params = ctx.state.scopes.positional_params();
            let val = match params.get((*n as usize).saturating_sub(1)) {
                Some(v) => ParamVal::Scalar(v.clone()),
                None => ParamVal::Unset,
            };
            Ok(ResolvedTarget {
                val,
                type_meta: None,
                sym: None,
            })
        }
        ParamTarget::Special(sp) => Ok(ResolvedTarget {
            val: resolve_special(ctx, *sp, in_double_quotes),
            type_meta: None,
            sym: None,
        }),
        ParamTarget::Nested(inner) => {
            let val = eval_param_value(ctx, unit, inner, in_double_quotes)?;
            Ok(ResolvedTarget {
                val,
                type_meta: None,
                sym: None,
            })
        }
    }
}

pub(super) fn resolve_named<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
) -> Result<ResolvedTarget, VmError> {
    let mode = ctx.state.policy.scope_mode;
    if let Some(slot) = ctx.state.scopes.try_get(sym, mode)?.cloned() {
        let Some(val) = slot.value else {
            return Ok(ResolvedTarget {
                val: ParamVal::Unset,
                type_meta: None,
                sym: Some(sym),
            });
        };
        let meta = Some((val.clone(), slot.flags));
        return Ok(ResolvedTarget {
            val: value_to_param_val(val),
            type_meta: meta,
            sym: Some(sym),
        });
    }

    let Some(name) = ctx.state.interner.try_resolve(sym).map(<[u8]>::to_vec) else {
        return Ok(ResolvedTarget {
            val: ParamVal::Unset,
            type_meta: None,
            sym: Some(sym),
        });
    };
    let lazy = match name.as_slice() {
        b"pipestatus" => ParamVal::Array(
            ctx.state
                .pipestatus
                .iter()
                .map(|st| SmallBytes::from(st.code().to_string()))
                .collect(),
        ),
        b"SECONDS" => ParamVal::Scalar(SmallBytes::from(ctx.vm.elapsed_seconds().to_string())),
        b"RANDOM" => ParamVal::Scalar(SmallBytes::from(ctx.vm.next_random().to_string())),
        b"ZSH_SUBSHELL" => ParamVal::Scalar(SmallBytes::from(ctx.state.subshell_depth.to_string())),
        b"PWD" => {
            let cwd = ctx
                .world
                .getcwd()
                .map(|c| SmallBytes::from_slice(c.as_bytes()))
                .unwrap_or_else(|_| SmallBytes::from("/"));
            ParamVal::Scalar(cwd)
        }
        b"functions" => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
                .state
                .functions
                .iter()
                .filter_map(|(&k, entry)| {
                    let kname = ctx.state.interner.try_resolve(k)?;
                    let body = entry
                        .source_text
                        .as_deref()
                        .map_or_else(|| SmallBytes::from("builtin"), SmallBytes::from);
                    Some((SmallBytes::from_slice(kname), body))
                })
                .collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
        b"aliases" => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
                .state
                .aliases
                .normal
                .iter()
                .filter_map(|(&k, v)| {
                    let kname = ctx.state.interner.try_resolve(k)?;
                    Some((SmallBytes::from_slice(kname), v.clone()))
                })
                .collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
        b"commands" => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = ctx
                .state
                .path_cache
                .iter()
                .filter_map(|(&k, path)| {
                    let kname = ctx.state.interner.try_resolve(k)?;
                    Some((
                        SmallBytes::from_slice(kname),
                        SmallBytes::from_slice(path.as_bytes()),
                    ))
                })
                .collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
        b"options" => {
            const KNOWN: &[&str] = &[
                "shwordsplit",
                "globsubst",
                "nomatch",
                "nullglob",
                "globdots",
                "globstar",
                "caseglob",
                "ksharrays",
                "kshglob",
                "localoptions",
                "localtraps",
                "multios",
                "extendedglob",
                "rcquotes",
                "shortloops",
                "interactivecomments",
                "ignorebraces",
                "errexit",
                "unset",
                "pipefail",
                "clobber",
                "rcexpandparam",
                "promptsubst",
                "shnullcmd",
                "aliases",
            ];
            ParamVal::Assoc(
                KNOWN
                    .iter()
                    .map(|&opt| {
                        let on = ctx.state.get_zsh_option(opt).unwrap_or(false);
                        (
                            SmallBytes::from(opt),
                            SmallBytes::from(if on { "on" } else { "off" }),
                        )
                    })
                    .collect(),
            )
        }
        b"builtins" => ParamVal::Assoc(Vec::new()),
        _ => ParamVal::Unset,
    };
    Ok(ResolvedTarget {
        val: lazy,
        type_meta: None,
        sym: Some(sym),
    })
}

fn resolve_special<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sp: SpecialParam,
    in_double_quotes: bool,
) -> ParamVal {
    match sp {
        SpecialParam::AllAt => ParamVal::Array(ctx.state.scopes.positional_params().to_vec()),
        SpecialParam::AllStar => {
            let params = ctx.state.scopes.positional_params();
            if in_double_quotes {
                let sep = first_ifs_byte(ctx);
                ParamVal::Scalar(join_with_bytes(params, &[sep]))
            } else {
                ParamVal::Array(params.to_vec())
            }
        }
        SpecialParam::ArgCount => ParamVal::Scalar(SmallBytes::from(
            ctx.state.scopes.positional_params().len().to_string(),
        )),
        SpecialParam::Status => {
            ParamVal::Scalar(SmallBytes::from(ctx.state.last_status.code().to_string()))
        }
        SpecialParam::Pid => ParamVal::Scalar(SmallBytes::from(ctx.world.pid().0.to_string())),
        SpecialParam::LastBgPid => match ctx.state.last_bg_pid {
            Some(pid) => ParamVal::Scalar(SmallBytes::from(pid.0.to_string())),
            None => ParamVal::Scalar(SmallBytes::empty()),
        },
        SpecialParam::Flags => {
            let mut flags = String::new();
            if ctx.state.policy.errexit {
                flags.push('e');
            }
            if ctx.state.policy.nounset {
                flags.push('u');
            }
            if ctx.state.interactive {
                flags.push('i');
            }
            ParamVal::Scalar(SmallBytes::from(flags))
        }
        SpecialParam::Arg0 => {
            let arg0 = ctx
                .state
                .interner
                .lookup(b"0")
                .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
                .and_then(|slot| slot.value.as_ref())
                .map_or_else(|| SmallBytes::from("osh"), |v| v.to_scalar_bytes(b' '));
            ParamVal::Scalar(arg0)
        }
        SpecialParam::LastArg => {
            let last = ctx
                .state
                .interner
                .lookup(b"_")
                .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
                .and_then(|slot| slot.value.as_ref())
                .map_or_else(SmallBytes::empty, |v| v.to_scalar_bytes(b' '));
            ParamVal::Scalar(last)
        }
    }
}

fn value_to_param_val(val: Value) -> ParamVal {
    match val {
        Value::Scalar(s) => ParamVal::Scalar(s),
        Value::Integer(n) => ParamVal::Scalar(SmallBytes::from(n.to_string())),
        Value::Float(f) => ParamVal::Scalar(SmallBytes::from(format!("{f}"))),
        Value::DenseArray(v) => ParamVal::Array(v),
        Value::SparseArray(m) => ParamVal::Array(m.into_values().collect()),
        Value::AssocArray(m) => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = m.into_iter().collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
    }
}

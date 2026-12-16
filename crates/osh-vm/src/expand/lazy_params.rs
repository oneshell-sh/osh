//! Lazy Zsh special parameters (`$ZSH_VERSION`, `$EPOCHSECONDS`, `$modules`, `$widgets`,
//! `$options`, `$parameters`, `$commands`, `$functions`, `$funcstack`, `$fpath`, etc.).

use osh_core::{Fd, SmallBytes, Symbol};
use osh_hir::{HirUnit, ParamTarget, SpecialParam, Subscript};
use osh_state::{AutoloadSpec, ModuleState, ScopeKind, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::{eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::lazy_tables::{
    TraceMode, ZSH_RESWORDS, build_alias_assoc, build_disabled_builtins_assoc,
    build_disabled_reswords_array, build_fpath_array, build_fpath_scalar, build_funcstack,
    build_functions_source_assoc, build_functrace, build_modules_assoc, build_nameddirs_assoc,
    build_options_assoc, build_parameters_assoc, build_path_array, build_path_scalar,
    build_reswords_array, build_widgets_assoc, check_indexed_exists, default_arch, default_ostype,
    default_vendor, format_widget_kind, lookup_scope_scalar,
};
use crate::expand::param::{eval_param_value, first_ifs_byte};
use crate::expand::subscript::{expand_assoc_key_word, expand_subscript_key_word};
use crate::expand::zsh_flags::{ParamVal, describe_param_type, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates `${+name}` or `${+table[key]}` including all lazy Zsh special parameters.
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

    let base = ctx.state.policy.array_base;
    match (name, key) {
        (
            b"commands" | b"functions" | b"functions_source" | b"builtins" | b"dis_builtins"
            | b"aliases" | b"galiases" | b"saliases" | b"dis_aliases" | b"dis_galiases"
            | b"dis_saliases" | b"options" | b"modules" | b"widgets" | b"parameters" | b"nameddirs"
            | b"reswords" | b"dis_reswords" | b"dirstack" | b"argv" | b"funcstack" | b"functrace"
            | b"funcfiletrace" | b"funcsourcetrace" | b"pipestatus" | b"path" | b"fpath" | b"FPATH"
            | b"SECONDS" | b"RANDOM" | b"ZSH_SUBSHELL" | b"ZSH_VERSION" | b"ZSH_PATCHLEVEL"
            | b"ZSH_NAME" | b"ZSH_ARGZERO" | b"OSTYPE" | b"MACHTYPE" | b"VENDOR" | b"CPUTYPE"
            | b"HOST" | b"USERNAME" | b"UID" | b"EUID" | b"GID" | b"EGID" | b"PPID" | b"TTY"
            | b"LINENO" | b"EPOCHSECONDS" | b"EPOCHREALTIME" | b"IFS" | b"PWD" | b"OPTIND" | b"0",
            None,
        ) => true,
        (b"PATH", None) => lookup_scope_scalar(ctx, b"path").is_some(),
        (b"commands", Some(cmd)) => ctx.resolve_command_path(cmd).is_some(),
        (b"functions" | b"functions_source", Some(f)) => {
            ctx.state.interner.lookup(f).is_some_and(|sym| {
                ctx.state.functions.contains(sym) || ctx.state.autoloads.contains(sym)
            })
        }
        (b"builtins", Some(b)) => {
            !ctx.state.disabled_builtins.contains(b)
                && ctx.builtins.is_builtin(b, ctx.state.policy.dialect)
        }
        (b"dis_builtins", Some(b)) => ctx.state.disabled_builtins.contains(b),
        (b"aliases", Some(a)) => ctx
            .state
            .interner
            .lookup(a)
            .is_some_and(|sym| ctx.state.aliases.get_normal(sym).is_some()),
        (b"galiases", Some(a)) => ctx
            .state
            .interner
            .lookup(a)
            .is_some_and(|sym| ctx.state.aliases.get_global(sym).is_some()),
        (b"saliases", Some(a)) => ctx
            .state
            .interner
            .lookup(a)
            .is_some_and(|sym| ctx.state.aliases.get_suffix(sym).is_some()),
        (b"dis_aliases" | b"dis_galiases" | b"dis_saliases", Some(_)) => false,
        (b"options", Some(opt)) => std::str::from_utf8(opt)
            .ok()
            .and_then(|s| ctx.state.get_zsh_option(s))
            .is_some(),
        (b"modules", Some(m)) => ctx.state.modules.state(m).is_some(),
        (b"widgets", Some(w)) => ctx.state.widgets.get(w).is_some(),
        (b"nameddirs", Some(d)) => ctx.state.named_dirs.contains_key(d),
        (b"parameters", Some(p)) => {
            if p == b"parameters" {
                true
            } else {
                eval_lazy_exists(ctx, p, None)
            }
        }
        (b"pipestatus", Some(k)) => check_indexed_exists(ctx.state.pipestatus.len(), k, base),
        (b"argv", Some(k)) => {
            check_indexed_exists(ctx.state.scopes.positional_params().len(), k, base)
        }
        (b"dirstack", Some(k)) => check_indexed_exists(ctx.state.dir_stack.len(), k, base),
        (b"reswords", Some(k)) => {
            let len = ZSH_RESWORDS
                .iter()
                .filter(|&&rw| !ctx.state.disabled_reswords.contains(rw.as_bytes()))
                .count();
            check_indexed_exists(len, k, base)
        }
        (b"dis_reswords", Some(k)) => {
            check_indexed_exists(ctx.state.disabled_reswords.len(), k, base)
        }
        (b"funcstack" | b"functrace" | b"funcfiletrace" | b"funcsourcetrace", Some(k)) => {
            let depth = ctx
                .state
                .scopes
                .frames
                .iter()
                .filter(|f| matches!(f.kind, ScopeKind::Function { .. }))
                .count();
            check_indexed_exists(depth, k, base)
        }
        (b"path", Some(k)) => {
            let len = match build_path_array(ctx) {
                ParamVal::Array(v) => v.len(),
                _ => 0,
            };
            check_indexed_exists(len, k, base)
        }
        (b"fpath", Some(k)) => {
            let len = match build_fpath_array(ctx) {
                ParamVal::Array(v) => v.len(),
                _ => 0,
            };
            check_indexed_exists(len, k, base)
        }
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
                || is_lazy_assoc_table(&name_bytes);
            let key = match subscript {
                None | Some(Subscript::At | Subscript::Star) => None,
                Some(Subscript::Key(w)) => Some(if is_assoc_target {
                    expand_assoc_key_word(ctx, unit, *w)?
                } else {
                    expand_word_scalar(ctx, unit, *w)?
                }),
                Some(Subscript::Index(a)) => {
                    if is_assoc_target {
                        Some(eval_assoc_key(ctx, unit, *a)?)
                    } else {
                        Some(eval_arith(ctx, unit, *a)?.to_small_bytes())
                    }
                }
                Some(Subscript::IndexOrKey { arith, key }) => {
                    if is_assoc_target {
                        Some(expand_assoc_key_word(ctx, unit, *key)?)
                    } else {
                        Some(eval_arith(ctx, unit, *arith)?.to_small_bytes())
                    }
                }
                Some(Subscript::Slice { start, raw_key, .. }) => {
                    if is_assoc_target && let Some(kw) = raw_key {
                        Some(expand_assoc_key_word(ctx, unit, *kw)?)
                    } else {
                        Some(eval_arith(ctx, unit, *start)?.to_small_bytes())
                    }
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
                return Ok(ResolvedTarget {
                    val: ParamVal::Scalar(resolve_arg0(ctx)),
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
            val: value_to_param_val_with_flags(val, slot.flags),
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
        // Lazy Zsh scalar special parameters (zero startup allocation).
        b"0" => ParamVal::Scalar(resolve_arg0(ctx)),
        b"OPTIND" => ParamVal::Scalar(SmallBytes::from("1")),
        b"ZSH_VERSION" => ParamVal::Scalar(SmallBytes::from("5.9.2")),
        b"ZSH_PATCHLEVEL" => ParamVal::Scalar(SmallBytes::from("osh-0.1.0")),
        b"ZSH_NAME" => ParamVal::Scalar(SmallBytes::from("zsh")),
        b"ZSH_ARGZERO" => ParamVal::Scalar(if !ctx.state.zsh_argzero.is_empty() {
            ctx.state.zsh_argzero.clone()
        } else {
            SmallBytes::from("osh")
        }),
        b"OSTYPE" => ParamVal::Scalar(SmallBytes::from(default_ostype())),
        b"MACHTYPE" | b"CPUTYPE" => ParamVal::Scalar(SmallBytes::from(default_arch())),
        b"VENDOR" => ParamVal::Scalar(SmallBytes::from(default_vendor())),
        b"HOST" => ParamVal::Scalar(ctx.world.hostname()),
        b"USERNAME" => {
            let user = lookup_scope_scalar(ctx, b"USER")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| SmallBytes::from(ctx.world.uid().to_string()));
            ParamVal::Scalar(user)
        }
        b"UID" => ParamVal::Scalar(SmallBytes::from(ctx.world.uid().to_string())),
        b"EUID" => ParamVal::Scalar(SmallBytes::from(ctx.world.euid().to_string())),
        b"GID" => ParamVal::Scalar(SmallBytes::from(ctx.world.gid().to_string())),
        b"EGID" => ParamVal::Scalar(SmallBytes::from(ctx.world.egid().to_string())),
        b"PPID" => ParamVal::Scalar(SmallBytes::from(ctx.world.ppid().0.to_string())),
        b"TTY" => ParamVal::Scalar(ctx.world.ttyname(Fd::STDIN).unwrap_or_default()),
        b"LINENO" => ParamVal::Scalar(SmallBytes::from(ctx.state.current_lineno.to_string())),
        b"EPOCHSECONDS" => {
            let (sec, _) = ctx.world.realtime_now();
            ParamVal::Scalar(SmallBytes::from(sec.to_string()))
        }
        b"EPOCHREALTIME" => {
            let (sec, nsec) = ctx.world.realtime_now();
            ParamVal::Scalar(SmallBytes::from(format!("{sec}.{:06}", nsec / 1000)))
        }
        b"IFS" => ParamVal::Scalar(SmallBytes::from_slice(b" \t\n\0")),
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
        // Lazy Zsh array and associative virtual parameters.
        b"pipestatus" => ParamVal::Array(
            ctx.state
                .pipestatus
                .iter()
                .map(|st| SmallBytes::from(st.code().to_string()))
                .collect(),
        ),
        b"modules" => build_modules_assoc(ctx),
        b"widgets" => build_widgets_assoc(ctx),
        b"options" => build_options_assoc(ctx),
        b"functions_source" => build_functions_source_assoc(ctx),
        b"funcstack" => build_funcstack(ctx),
        b"functrace" => build_functrace(ctx, TraceMode::Call),
        b"funcfiletrace" => build_functrace(ctx, TraceMode::File),
        b"funcsourcetrace" => build_functrace(ctx, TraceMode::Source),
        b"parameters" => build_parameters_assoc(ctx),
        b"aliases" => build_alias_assoc(&ctx.state.interner, &ctx.state.aliases.normal),
        b"galiases" => build_alias_assoc(&ctx.state.interner, &ctx.state.aliases.global),
        b"saliases" => build_alias_assoc(&ctx.state.interner, &ctx.state.aliases.suffix),
        b"dis_aliases" | b"dis_galiases" | b"dis_saliases" => ParamVal::Assoc(Vec::new()),
        b"reswords" => build_reswords_array(ctx),
        b"dis_reswords" => build_disabled_reswords_array(ctx),
        b"dis_builtins" => build_disabled_builtins_assoc(ctx),
        b"nameddirs" => build_nameddirs_assoc(ctx),
        b"dirstack" => ParamVal::Array(ctx.state.dir_stack.clone()),
        b"argv" => ParamVal::Array(ctx.state.scopes.positional_params().to_vec()),
        b"path" => build_path_array(ctx),
        b"PATH" => build_path_scalar(ctx),
        b"fpath" => build_fpath_array(ctx),
        b"FPATH" => build_fpath_scalar(ctx),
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
            for (&k, spec) in ctx.state.autoloads.iter() {
                if ctx.state.functions.contains(k) {
                    continue;
                }
                if let Some(kname) = ctx.state.interner.try_resolve(k) {
                    pairs.push((SmallBytes::from_slice(kname), format_autoload_body(*spec)));
                }
            }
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
        b"builtins" => ParamVal::Assoc(Vec::new()),
        _ => ParamVal::Unset,
    };
    Ok(ResolvedTarget {
        val: lazy,
        type_meta: None,
        sym: Some(sym),
    })
}

/// Fast-path O(1) single-key lookup for lazy Zsh special associative tables (`$commands[ls]`,
/// `$builtins[(e)cd]`, `$functions[(e)f]`, `$aliases[(e)ll]`, `$options[(e)aliases]`, etc.)
/// without materializing the full table or scanning `$PATH`.
pub(super) fn try_resolve_lazy_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    sub: &Subscript,
) -> Result<Option<ParamVal>, VmError> {
    let mode = ctx.state.policy.scope_mode;
    if ctx.state.scopes.try_get(sym, mode)?.is_some() {
        return Ok(None);
    }
    let Some(name) = ctx.state.interner.try_resolve(sym).map(<[u8]>::to_vec) else {
        return Ok(None);
    };
    if !is_lazy_assoc_table(&name) {
        return Ok(None);
    }

    let key = match sub {
        Subscript::Index(a) => eval_assoc_key(ctx, unit, *a)?,
        Subscript::IndexOrKey { key, .. } => expand_assoc_key_word(ctx, unit, *key)?,
        Subscript::Slice {
            raw_key: Some(key), ..
        } => expand_assoc_key_word(ctx, unit, *key)?,
        Subscript::Key(w) => {
            let (flags, k) = expand_subscript_key_word(ctx, unit, *w)?;
            if flags.is_some_and(crate::expand::subscript::ParsedSubFlags::has_mode) {
                return Ok(None);
            }
            k
        }
        Subscript::At
        | Subscript::Star
        | Subscript::Slice { raw_key: None, .. }
        | Subscript::Fish(_) => {
            return Ok(None);
        }
    };
    let k = key.as_bytes();
    let val = match name.as_slice() {
        b"commands" => ctx.resolve_command_path(k).map_or(ParamVal::Unset, |p| {
            ParamVal::Scalar(SmallBytes::from_slice(p.as_bytes()))
        }),
        b"builtins" => {
            if !ctx.state.disabled_builtins.contains(k)
                && ctx.builtins.is_builtin(k, ctx.state.policy.dialect)
            {
                ParamVal::Scalar(SmallBytes::from("defined"))
            } else {
                ParamVal::Unset
            }
        }
        b"dis_builtins" => {
            if ctx.state.disabled_builtins.contains(k) {
                ParamVal::Scalar(SmallBytes::from("defined"))
            } else {
                ParamVal::Unset
            }
        }
        b"functions" => ctx
            .state
            .interner
            .lookup(k)
            .and_then(|s| {
                if let Some(entry) = ctx.state.functions.get(s) {
                    Some(
                        entry
                            .source_text
                            .as_deref()
                            .map_or_else(|| SmallBytes::from("builtin"), SmallBytes::from),
                    )
                } else {
                    ctx.state
                        .autoloads
                        .get(s)
                        .map(|spec| format_autoload_body(*spec))
                }
            })
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        b"functions_source" => ctx
            .state
            .interner
            .lookup(k)
            .and_then(|s| {
                if let Some(entry) = ctx.state.functions.get(s) {
                    Some(entry.source_file.clone().unwrap_or_default())
                } else if ctx.state.autoloads.contains(s) {
                    Some(SmallBytes::empty())
                } else {
                    None
                }
            })
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        b"aliases" => ctx
            .state
            .interner
            .lookup(k)
            .and_then(|s| ctx.state.aliases.get_normal(s))
            .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone())),
        b"galiases" => ctx
            .state
            .interner
            .lookup(k)
            .and_then(|s| ctx.state.aliases.get_global(s))
            .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone())),
        b"saliases" => ctx
            .state
            .interner
            .lookup(k)
            .and_then(|s| ctx.state.aliases.get_suffix(s))
            .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone())),
        b"dis_aliases" | b"dis_galiases" | b"dis_saliases" => ParamVal::Unset,
        b"options" => std::str::from_utf8(k)
            .ok()
            .and_then(|s| ctx.state.get_zsh_option(s))
            .map_or(ParamVal::Unset, |on| {
                ParamVal::Scalar(SmallBytes::from(if on { "on" } else { "off" }))
            }),
        b"modules" => ctx.state.modules.state(k).map_or(ParamVal::Unset, |st| {
            ParamVal::Scalar(SmallBytes::from(match st {
                ModuleState::Loaded => "loaded",
                ModuleState::Autoloaded => "autoloaded",
            }))
        }),
        b"widgets" => ctx
            .state
            .widgets
            .get(k)
            .map_or(ParamVal::Unset, |w| ParamVal::Scalar(format_widget_kind(w))),
        b"nameddirs" => ctx
            .state
            .named_dirs
            .get(k)
            .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone())),
        b"parameters" => resolve_single_parameter_type(ctx, k),
        _ => return Ok(None),
    };
    Ok(Some(val))
}

fn format_autoload_body(spec: AutoloadSpec) -> SmallBytes {
    if spec.unaliased {
        SmallBytes::from("builtin autoload -XU")
    } else {
        SmallBytes::from("builtin autoload -X")
    }
}

fn is_lazy_assoc_table(name: &[u8]) -> bool {
    matches!(
        name,
        b"commands"
            | b"functions"
            | b"functions_source"
            | b"builtins"
            | b"dis_builtins"
            | b"aliases"
            | b"galiases"
            | b"saliases"
            | b"dis_aliases"
            | b"dis_galiases"
            | b"dis_saliases"
            | b"options"
            | b"modules"
            | b"widgets"
            | b"parameters"
            | b"nameddirs"
    )
}

fn resolve_single_parameter_type<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
) -> ParamVal {
    if let Some(sym) = ctx.state.interner.lookup(name)
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        return ParamVal::Scalar(describe_param_type(Some((val, slot.flags))));
    }
    if is_lazy_assoc_table(name) {
        return ParamVal::Scalar(SmallBytes::from("association"));
    }
    match name {
        b"reswords" | b"dis_reswords" | b"dirstack" | b"argv" | b"funcstack" | b"functrace"
        | b"funcfiletrace" | b"funcsourcetrace" | b"pipestatus" | b"path" | b"fpath" => {
            ParamVal::Scalar(SmallBytes::from("array"))
        }
        b"UID" | b"EUID" | b"GID" | b"EGID" | b"PPID" | b"LINENO" | b"SECONDS" | b"RANDOM"
        | b"ZSH_SUBSHELL" | b"EPOCHSECONDS" | b"OPTIND" => {
            ParamVal::Scalar(SmallBytes::from("integer"))
        }
        b"ZSH_VERSION" | b"ZSH_PATCHLEVEL" | b"ZSH_NAME" | b"ZSH_ARGZERO" | b"OSTYPE"
        | b"MACHTYPE" | b"VENDOR" | b"CPUTYPE" | b"HOST" | b"USERNAME" | b"TTY"
        | b"EPOCHREALTIME" | b"IFS" | b"PWD" | b"FPATH" | b"0" => {
            ParamVal::Scalar(SmallBytes::from("scalar"))
        }
        b"PATH" if lookup_scope_scalar(ctx, b"path").is_some() => {
            ParamVal::Scalar(SmallBytes::from("scalar"))
        }
        _ => ParamVal::Unset,
    }
}

pub(super) fn resolve_arg0<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> SmallBytes {
    if !ctx.state.arg0.is_empty() {
        return ctx.state.arg0.clone();
    }
    SmallBytes::from("osh")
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
        SpecialParam::Arg0 => ParamVal::Scalar(resolve_arg0(ctx)),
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

/// Bit shift inside `VarFlags` storing Zsh integer output radix (`2..=36`, `0` = base 10).
const INT_BASE_SHIFT: u32 = 16;
const INT_BASE_MASK: u32 = 0x3f << INT_BASE_SHIFT;

fn decode_int_base(flags: VarFlags) -> Option<u8> {
    let base = ((flags.bits() & INT_BASE_MASK) >> INT_BASE_SHIFT) as u8;
    ((2..=36).contains(&base) && base != 10).then_some(base)
}

fn format_int_radix(n: i64, base: u8) -> SmallBytes {
    const DIGITS: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut mag = n.unsigned_abs();
    let b = u64::from(base);
    let mut rev = Vec::with_capacity(64);
    if mag == 0 {
        rev.push(b'0');
    } else {
        while mag > 0 {
            rev.push(DIGITS[(mag % b) as usize]);
            mag /= b;
        }
    }
    let mut out = Vec::with_capacity(rev.len() + 5);
    if n < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(base.to_string().as_bytes());
    out.push(b'#');
    for &ch in rev.iter().rev() {
        out.push(ch);
    }
    SmallBytes::from(out)
}

fn value_to_param_val_with_flags(val: Value, flags: VarFlags) -> ParamVal {
    match val {
        Value::Scalar(s) => ParamVal::Scalar(s),
        Value::Integer(n) => {
            if let Some(base) = decode_int_base(flags) {
                ParamVal::Scalar(format_int_radix(n, base))
            } else {
                ParamVal::Scalar(SmallBytes::from(n.to_string()))
            }
        }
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

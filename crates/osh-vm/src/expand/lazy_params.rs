//! Lazy Zsh special parameters (`$ZSH_VERSION`, `$EPOCHSECONDS`, `$modules`, `$widgets`,
//! `$options`, `$parameters`, `$commands`, `$functions`, `$funcstack`, `$fpath`, etc.).

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::{HirUnit, ParamTarget, Subscript};
use osh_state::zsh_ext::ModuleFeatureKind;
use osh_state::{ModuleState, ScopeKind, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::{eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::lazy_langinfo::{build_langinfo_assoc, lookup_langinfo_entry};
pub(super) use crate::expand::lazy_tables::resolve_arg0;
use crate::expand::lazy_tables::{
    TraceMode, ZSH_RESWORDS, build_alias_assoc, build_disabled_builtins_assoc,
    build_disabled_reswords_array, build_fpath_array, build_fpath_scalar, build_funcstack,
    build_functions_source_assoc, build_functrace, build_modules_assoc, build_nameddirs_assoc,
    build_options_assoc, build_parameters_assoc, build_path_array, build_path_scalar,
    build_reswords_array, build_widgets_assoc, check_indexed_exists, default_arch, default_ostype,
    default_vendor, format_autoload_body, format_widget_kind, is_lazy_assoc_table,
    is_locally_shadowed, lazy_special_type_meta, lookup_scope_scalar,
    resolve_single_parameter_type, resolve_special,
};
use crate::expand::param::slice_ops::{join_with_ifs, split_param_val_by_ifs};
use crate::expand::param::{eval_param_value, preserves_array_in_dquotes};
use crate::expand::subscript::{expand_assoc_key_word, expand_subscript_key_word};
use crate::expand::zsh_flags::{ParamVal, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::mod_autoload::{ModAutoloadOutcome, try_autoload_module_feature};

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
            | b"LINENO" | b"IFS" | b"PWD" | b"OPTIND" | b"0" | b"ZSH_EVAL_CONTEXT"
            | b"zsh_eval_context",
            None,
        ) => true,
        (b"EPOCHSECONDS" | b"EPOCHREALTIME" | b"epochtime" | b"langinfo", None) => {
            ctx.state.modules.is_param_feature_enabled(name)
        }
        (b"langinfo", Some(k)) => {
            ctx.state.modules.is_param_feature_enabled(b"langinfo")
                && lookup_langinfo_entry(ctx, k).is_some()
        }
        (b"PATH", None) => lookup_scope_scalar(ctx, b"path").is_some(),
        (b"commands", Some(cmd)) => ctx.resolve_command_path(cmd).is_some(),
        (b"functions" | b"functions_source", Some(f)) => {
            ctx.state.interner.lookup(f).is_some_and(|sym| {
                ctx.state.functions.contains(sym) || ctx.state.autoloads.contains(sym)
            })
        }
        (b"builtins", Some(b)) => {
            !ctx.state.disabled_builtins.contains(b)
                && ctx.state.modules.is_builtin_enabled(b)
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
        (b"zsh_eval_context", Some(k)) => {
            check_indexed_exists(ctx.state.eval_context.len(), k, base)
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
    pub(super) type_meta: Option<(Value, VarFlags, bool)>,
    pub(super) sym: Option<Symbol>,
}

pub(super) fn resolve_target<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: &ParamTarget,
    in_double_quotes: bool,
    need_meta: bool,
) -> Result<ResolvedTarget, VmError> {
    match target {
        ParamTarget::Named(sym) => resolve_named_with_meta(ctx, *sym, need_meta),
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
            val: resolve_special(ctx, *sp),
            type_meta: None,
            sym: None,
        }),
        ParamTarget::Nested(inner) => {
            let mut val = eval_param_value(ctx, unit, inner, in_double_quotes)?;
            if in_double_quotes && !preserves_array_in_dquotes(unit, inner) {
                if matches!(val, ParamVal::Array(_) | ParamVal::Assoc(_)) {
                    val = ParamVal::Scalar(join_with_ifs(ctx, &val));
                }
            } else if !in_double_quotes {
                let split_nested = match inner.split_override {
                    Some(v) => v,
                    None => ctx.state.policy.word_split_default,
                };
                if split_nested {
                    val = split_param_val_by_ifs(ctx, val);
                }
            }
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
    resolve_named_with_meta(ctx, sym, false)
}

pub(super) fn resolve_named_with_meta<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    need_meta: bool,
) -> Result<ResolvedTarget, VmError> {
    let mode = ctx.state.policy.scope_mode;
    if let Some(slot) = ctx.state.scopes.try_get(sym, mode)? {
        let Some(ref val) = slot.value else {
            return Ok(ResolvedTarget {
                val: ParamVal::Unset,
                type_meta: None,
                sym: Some(sym),
            });
        };
        let is_sysparams = matches!(val, Value::AssocArray(_))
            && ctx.state.interner.try_resolve(sym) == Some(b"sysparams")
            && !is_locally_shadowed(ctx.state, sym);
        let flags = slot.flags;
        let justify_width = slot.justify_width;
        let tied_peer_some = slot.tied_peer.is_some();
        let c_bases = ctx.state.hot_opt(osh_state::HotOptions::C_BASES);
        let octal_zeroes = ctx.state.hot_opt(osh_state::HotOptions::OCTAL_ZEROES);
        if !is_sysparams {
            let formatted = crate::expand::var_format::format_borrowed_slot_value(
                val,
                flags,
                justify_width,
                c_bases,
                octal_zeroes,
            );
            let meta = need_meta.then(|| {
                let mut mflags = flags;
                let mut is_tied = tied_peer_some;
                if !mflags.contains(VarFlags::LOCAL)
                    && let Some(name) = ctx.state.interner.try_resolve(sym)
                    && let Some((_, sf, st)) = lazy_special_type_meta(ctx.state, name)
                {
                    mflags |= sf & VarFlags::SPECIAL;
                    is_tied |= st;
                }
                (val.clone(), mflags, is_tied)
            });
            return Ok(ResolvedTarget {
                val: formatted,
                type_meta: meta,
                sym: Some(sym),
            });
        }
        let mut owned_val = val.clone();
        if let Value::AssocArray(ref mut map) = owned_val {
            map.insert(
                SmallBytes::from("pid"),
                SmallBytes::from(ctx.world.pid().0.to_string()),
            );
            map.insert(
                SmallBytes::from("ppid"),
                SmallBytes::from(ctx.world.ppid().0.to_string()),
            );
        }
        let meta = need_meta.then(|| {
            let mut mflags = flags;
            let mut is_tied = tied_peer_some;
            if !mflags.contains(VarFlags::LOCAL)
                && let Some(name) = ctx.state.interner.try_resolve(sym)
                && let Some((_, sf, st)) = lazy_special_type_meta(ctx.state, name)
            {
                mflags |= sf & VarFlags::SPECIAL;
                is_tied |= st;
            }
            (owned_val.clone(), mflags, is_tied)
        });
        let formatted = crate::expand::var_format::format_borrowed_slot_value(
            &owned_val,
            flags,
            justify_width,
            c_bases,
            octal_zeroes,
        );
        return Ok(ResolvedTarget {
            val: formatted,
            type_meta: meta,
            sym: Some(sym),
        });
    }

    let name = if (sym.0 as usize) < ctx.state.interner.len() {
        ctx.state.interner.resolve_small(sym).clone()
    } else {
        return Ok(ResolvedTarget {
            val: ParamVal::Unset,
            type_meta: None,
            sym: Some(sym),
        });
    };

    let name_bytes = name.as_bytes();
    match try_autoload_module_feature(ctx, ModuleFeatureKind::Param, name_bytes)? {
        ModAutoloadOutcome::Failed => return Err(VmError::Exit(ExitStatus::FAILURE)),
        ModAutoloadOutcome::Loaded => {
            if ctx.state.scopes.try_get(sym, mode)?.is_some() {
                return resolve_named_with_meta(ctx, sym, need_meta);
            }
        }
        ModAutoloadOutcome::NotRegistered => {}
    }

    if !ctx.state.modules.is_param_feature_enabled(name_bytes) {
        return Ok(ResolvedTarget {
            val: ParamVal::Unset,
            type_meta: None,
            sym: Some(sym),
        });
    }

    let lazy = match name_bytes {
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
        b"epochtime" => {
            let (sec, nsec) = ctx.world.realtime_now();
            ParamVal::Array(vec![
                SmallBytes::from(sec.to_string()),
                SmallBytes::from(nsec.to_string()),
            ])
        }
        b"ZSH_EVAL_CONTEXT" => ParamVal::Scalar(join_with_bytes(&ctx.state.eval_context, b":")),
        b"zsh_eval_context" => ParamVal::Array(ctx.state.eval_context.clone()),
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
        b"langinfo" => build_langinfo_assoc(ctx),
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
                    let body = SmallBytes::from(osh_hir::zsh_text::format_zsh_func_body(
                        &entry.hir,
                        entry.root,
                        &ctx.state.interner,
                        b"\t",
                    ));
                    Some((SmallBytes::from_slice(kname), body))
                })
                .collect();
            for (&k, spec) in ctx.state.autoloads.iter() {
                if ctx.state.functions.contains(k) {
                    continue;
                }
                if let Some(kname) = ctx.state.interner.try_resolve(k) {
                    pairs.push((SmallBytes::from_slice(kname), format_autoload_body(spec)));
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
    let lazy_meta = need_meta
        .then(|| lazy_special_type_meta(ctx.state, name_bytes))
        .flatten();
    Ok(ResolvedTarget {
        val: lazy,
        type_meta: lazy_meta,
        sym: Some(sym),
    })
}

/// Fast-path O(1) single-key lookup for lazy Zsh special associative tables (`$commands[ls]`,
/// `$builtins[(e)cd]`, `$functions[f]`, `$aliases[(e)ll]`, `$options[(e)aliases]`, etc.)
/// without materializing the full table or scanning `$PATH`.
pub(super) fn try_resolve_lazy_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    sub: &Subscript,
) -> Result<Option<ParamVal>, VmError> {
    let Some(name) = ctx.state.interner.try_resolve(sym).map(<[u8]>::to_vec) else {
        return Ok(None);
    };
    if name == b"sysparams"
        && !is_locally_shadowed(ctx.state, sym)
        && ctx.state.modules.is_param_feature_enabled(b"sysparams")
    {
        let key = match sub {
            Subscript::Index(a) => Some(eval_assoc_key(ctx, unit, *a)?),
            Subscript::IndexOrKey { key, .. } => Some(expand_assoc_key_word(ctx, unit, *key)?),
            Subscript::Key(w) => Some(expand_assoc_key_word(ctx, unit, *w)?),
            _ => None,
        };
        if let Some(k) = key {
            if k.as_bytes() == b"pid" {
                return Ok(Some(ParamVal::Scalar(SmallBytes::from(
                    ctx.world.pid().0.to_string(),
                ))));
            }
            if k.as_bytes() == b"ppid" {
                return Ok(Some(ParamVal::Scalar(SmallBytes::from(
                    ctx.world.ppid().0.to_string(),
                ))));
            }
        }
    }
    let mode = ctx.state.policy.scope_mode;
    if ctx.state.scopes.try_get(sym, mode)?.is_some() {
        return Ok(None);
    }
    if !is_lazy_assoc_table(&name) {
        return Ok(None);
    }
    if try_autoload_module_feature(ctx, ModuleFeatureKind::Param, &name)?
        == ModAutoloadOutcome::Failed
    {
        return Err(VmError::Exit(ExitStatus::FAILURE));
    }
    if !ctx.state.modules.is_param_feature_enabled(&name) {
        return Ok(Some(ParamVal::Unset));
    }

    let key = match sub {
        Subscript::Index(a) => eval_assoc_key(ctx, unit, *a)?,
        Subscript::IndexOrKey { key, .. } => expand_assoc_key_word(ctx, unit, *key)?,
        Subscript::Slice {
            raw_key: Some(key), ..
        } => expand_assoc_key_word(ctx, unit, *key)?,
        Subscript::Key(w) => {
            let (flags, k) = expand_subscript_key_word(ctx, unit, *w)?;
            if flags
                .as_ref()
                .is_some_and(crate::expand::subscript::ParsedSubFlags::has_mode)
            {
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
                && ctx.state.modules.is_builtin_enabled(k)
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
                    Some(SmallBytes::from(osh_hir::zsh_text::format_zsh_func_body(
                        &entry.hir,
                        entry.root,
                        &ctx.state.interner,
                        b"\t",
                    )))
                } else {
                    ctx.state.autoloads.get(s).map(format_autoload_body)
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
                } else {
                    ctx.state
                        .autoloads
                        .get(s)
                        .map(|spec| spec.explicit_path.clone().unwrap_or_default())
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
        b"langinfo" => lookup_langinfo_entry(ctx, k).map_or(ParamVal::Unset, ParamVal::Scalar),
        _ => return Ok(None),
    };
    Ok(Some(val))
}

//! Lazy Zsh special parameters (`$ZSH_VERSION`, `$EPOCHSECONDS`, `$modules`, `$widgets`,
//! `$options`, `$parameters`, `$commands`, `$functions`, `$funcstack`, `$fpath`, etc.).

use std::borrow::Cow;
use std::sync::Arc;

pub(super) mod history;
#[path = "lazy_mapfile.rs"]
mod lazy_mapfile;
pub(super) use lazy_mapfile::{ensure_term_module_loaded, mapfile_entry_exists};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::{HirUnit, ParamExpand, ParamTarget, Subscript};
use osh_state::bash_params::os_type;
use osh_state::zsh_ext::ModuleFeatureKind;
use osh_state::{CaseMap, ModuleState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::eval_assoc_key;
use crate::error::VmError;
use crate::expand::bash_params::resolve_bash_param;
use crate::expand::lazy_langinfo::{
    build_commands_assoc, build_langinfo_assoc, lookup_langinfo_entry,
};
pub(super) use crate::expand::lazy_tables::resolve_arg0;
use crate::expand::lazy_tables::{
    TraceMode, ZSH_RESWORDS, build_alias_assoc, build_colon_array, build_fpath_array,
    build_fpath_scalar, build_funcstack, build_functions_assoc, build_functrace,
    build_jobdirs_assoc, build_jobstates_assoc, build_jobtexts_assoc, build_modules_assoc,
    build_parameters_assoc, default_vendor, format_autoload_body, format_widget_kind,
    is_lazy_assoc_table, is_locally_shadowed, lazy_special_type_meta, lookup_job_assoc_entry,
    lookup_scope_scalar, lookup_scope_scalar_sep, resolve_single_parameter_type, resolve_special,
    sorted_assoc,
};
use crate::expand::param::slice_ops::{join_with_ifs, split_param_val_by_ifs};
use crate::expand::param::{eval_param_value, preserves_array_in_dquotes};
use crate::expand::subscript::{expand_assoc_key_word, expand_subscript_key_word};
use crate::expand::zsh_flags::{ParamVal, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::mod_autoload::{ModAutoloadOutcome, try_autoload_module_feature};

/// Resolved parameter target value paired with optional variable metadata and symbol.
pub(super) struct ResolvedTarget {
    pub(super) val: ParamVal,
    pub(super) type_meta: Option<(Value, VarFlags, bool)>,
    pub(super) sym: Option<Symbol>,
}

impl ResolvedTarget {
    const fn plain(val: ParamVal, sym: Option<Symbol>) -> Self {
        Self {
            val,
            type_meta: None,
            sym,
        }
    }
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
        ParamTarget::Positional(0) => Ok(ResolvedTarget::plain(
            ParamVal::Scalar(resolve_arg0(ctx)),
            None,
        )),
        ParamTarget::Positional(n) => {
            let val = ctx
                .state
                .core
                .scopes
                .positional_params()
                .get((*n as usize).saturating_sub(1))
                .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone()));
            Ok(ResolvedTarget::plain(val, None))
        }
        ParamTarget::Special(sp) => Ok(ResolvedTarget::plain(resolve_special(ctx, *sp), None)),
        ParamTarget::Nested(inner) => {
            if let ParamTarget::Indirect(reference) = &inner.target
                && let (ParamTarget::Named(sym), None) = (&reference.target, &reference.subscript)
                && let ParamVal::Array(names) = resolve_named(ctx, *sym)?.val
                && names.len() > 1
            {
                return Err(VmError::Runtime(
                    "parameter name reference used with array".to_owned(),
                ));
            }
            let inner_is_pure_indirect = matches!(inner.target, ParamTarget::Indirect(_))
                && inner.subscript.is_none()
                && matches!(inner.op, osh_hir::ParamOp::None)
                && inner.modifiers.is_empty();
            let mut val = eval_param_value(
                ctx,
                unit,
                inner,
                in_double_quotes && !inner_is_pure_indirect,
            )?;
            if in_double_quotes
                && !inner_is_pure_indirect
                && !preserves_array_in_dquotes(unit, inner)
            {
                if matches!(val, ParamVal::Array(_) | ParamVal::Assoc(_)) {
                    val = ParamVal::Scalar(join_with_ifs(ctx, &val));
                }
            } else if inner.split_override == Some(true)
                || (!in_double_quotes
                    && inner
                        .split_override
                        .unwrap_or(ctx.state.core.options.word_split_default()))
            {
                val = split_param_val_by_ifs(ctx, val);
            }
            Ok(ResolvedTarget::plain(val, None))
        }
        ParamTarget::Indirect(_) => {
            let param = ParamExpand::of(target.clone());
            let val = eval_param_value(ctx, unit, &param, in_double_quotes)?;
            Ok(ResolvedTarget::plain(val, None))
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
    if ctx.state.core.options.dialect != DialectId::Zsh && !need_meta {
        let bash_opt_name: Option<&[u8]> = match ctx.state.core.interner.try_resolve(sym) {
            Some(b"BASHOPTS") => Some(b"BASHOPTS"),
            Some(b"SHELLOPTS") => Some(b"SHELLOPTS"),
            _ => None,
        };
        if let Some(name) = bash_opt_name {
            let val = resolve_bash_param(ctx, name);
            return Ok(ResolvedTarget::plain(val, Some(sym)));
        }
    }
    if let Some((target_sym, sub)) = ctx.state.core.scopes.resolve_nameref_subscript(sym)? {
        let val = crate::expand::bash_ops::resolve_nameref_subscript_val(
            ctx,
            target_sym,
            sub.as_bytes(),
        )?;
        return Ok(ResolvedTarget {
            val,
            type_meta: None,
            sym: Some(target_sym),
        });
    }
    if let Some(slot) = ctx.state.core.scopes.try_get(sym)? {
        let Some(ref val) = slot.value else {
            let type_meta = need_meta.then(|| {
                (
                    Value::Scalar(SmallBytes::empty()),
                    slot.flags,
                    slot.tied_peer.is_some(),
                )
            });
            return Ok(ResolvedTarget {
                val: ParamVal::Unset,
                type_meta,
                sym: Some(sym),
            });
        };
        let is_float_seconds = slot.flags.contains(VarFlags::FLOAT)
            && !slot.flags.contains(VarFlags::HIDE_SPECIAL)
            && ctx.state.core.interner.try_resolve(sym) == Some(b"SECONDS");
        let is_sysparams = matches!(val, Value::AssocArray(_))
            && ctx.state.core.interner.try_resolve(sym) == Some(b"sysparams")
            && !is_locally_shadowed(ctx.state, sym);
        let (mut flags, justify_width, tied_peer_some) =
            (slot.flags, slot.justify_width, slot.tied_peer.is_some());
        if ctx.state.core.options.dialect != DialectId::Zsh {
            // The text was converted when it was stored.
            flags.remove(CaseMap::CAPITAL_FLAGS);
        }
        let c_bases = ctx.state.core.options.get(osh_core::OptId::CBases);
        let octal_zeroes = ctx.state.core.options.get(osh_core::OptId::OctalZeroes);
        let eff_val: Cow<'_, Value> = if is_float_seconds {
            Cow::Owned(Value::Float(
                val.to_float() + ctx.state.elapsed_seconds_f64(),
            ))
        } else if is_sysparams {
            let mut owned = val.clone();
            if let Value::AssocArray(ref mut map) = owned {
                Arc::make_mut(map).insert(
                    SmallBytes::from("pid"),
                    SmallBytes::from(ctx.world.pid().0.to_string()),
                );
                Arc::make_mut(map).insert(
                    SmallBytes::from("ppid"),
                    SmallBytes::from(ctx.world.ppid().0.to_string()),
                );
            }
            Cow::Owned(owned)
        } else {
            Cow::Borrowed(val)
        };
        let formatted = crate::expand::var_format::format_borrowed_slot_value(
            eff_val.as_ref(),
            flags,
            justify_width,
            c_bases,
            octal_zeroes,
        );
        let type_meta = need_meta.then(|| {
            let mut mflags = flags;
            let mut is_tied = tied_peer_some;
            if !mflags.contains(VarFlags::LOCAL)
                && let Some(name) = ctx.state.core.interner.try_resolve(sym)
                && let Some((_, sf, st)) = lazy_special_type_meta(ctx.state, name)
            {
                mflags |= sf & VarFlags::SPECIAL;
                is_tied |= st;
            }
            (eff_val.into_owned(), mflags, is_tied)
        });
        return Ok(ResolvedTarget {
            val: formatted,
            type_meta,
            sym: Some(sym),
        });
    }

    if (sym.0 as usize) >= ctx.state.core.interner.len() {
        return Ok(ResolvedTarget::plain(ParamVal::Unset, Some(sym)));
    }
    let name = ctx.state.core.interner.resolve_small(sym).clone();
    let name_bytes = name.as_bytes();
    if ctx.state.core.options.dialect != DialectId::Zsh {
        let val = resolve_bash_param(ctx, name_bytes);
        return Ok(ResolvedTarget::plain(val, Some(sym)));
    }
    match try_autoload_module_feature(ctx, ModuleFeatureKind::Param, name_bytes)? {
        ModAutoloadOutcome::Failed => return Err(VmError::Exit(ExitStatus::FAILURE)),
        ModAutoloadOutcome::Loaded if ctx.state.core.scopes.try_get(sym)?.is_some() => {
            return resolve_named_with_meta(ctx, sym, need_meta);
        }
        ModAutoloadOutcome::Loaded | ModAutoloadOutcome::NotRegistered => {}
    }
    if !ctx
        .state
        .session
        .modules
        .is_param_feature_enabled(name_bytes)
    {
        return Ok(ResolvedTarget::plain(ParamVal::Unset, Some(sym)));
    }

    let val = resolve_lazy_value(ctx, name_bytes)?;
    let type_meta = need_meta
        .then(|| {
            lazy_special_type_meta(ctx.state, name_bytes).or_else(|| {
                let hhs = VarFlags::HIDE | VarFlags::HIDE_SPECIAL | VarFlags::SPECIAL;
                let ro_hhs = VarFlags::READONLY | hhs;
                match name_bytes {
                    b"dis_aliases" | b"dis_galiases" | b"dis_saliases" | b"dis_functions" => {
                        Some((Value::AssocArray(Arc::default()), hhs, false))
                    }
                    b"widgets" | b"builtins" => {
                        Some((Value::AssocArray(Arc::default()), ro_hhs, false))
                    }
                    b"keymaps" => Some((Value::DenseArray(Vec::new()), ro_hhs, false)),
                    _ => None,
                }
            })
        })
        .flatten();
    Ok(ResolvedTarget {
        val,
        type_meta,
        sym: Some(sym),
    })
}

fn resolve_lazy_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name_bytes: &[u8],
) -> Result<ParamVal, VmError> {
    Ok(match name_bytes {
        b"0" => ParamVal::Scalar(resolve_arg0(ctx)),
        b"OPTIND" => ParamVal::Scalar(SmallBytes::from("1")),
        b"ZSH_VERSION" => ParamVal::Scalar(SmallBytes::from("5.9.2")),
        b"ZSH_PATCHLEVEL" => ParamVal::Scalar(SmallBytes::from("osh-0.1.0")),
        b"ZSH_NAME" => ParamVal::Scalar(if !ctx.state.core.zsh_name.is_empty() {
            ctx.state.core.zsh_name.clone()
        } else {
            SmallBytes::from("zsh")
        }),
        b"ZSH_ARGZERO" => ParamVal::Scalar(if !ctx.state.core.zsh_argzero.is_empty() {
            ctx.state.core.zsh_argzero.clone()
        } else {
            SmallBytes::from("osh")
        }),
        b"OSTYPE" => ParamVal::Scalar(SmallBytes::from(os_type())),
        b"MACHTYPE" | b"CPUTYPE" => ParamVal::Scalar(SmallBytes::from(std::env::consts::ARCH)),
        b"VENDOR" => ParamVal::Scalar(SmallBytes::from(default_vendor())),
        b"HOST" => ParamVal::Scalar(ctx.world.hostname()),
        b"HISTCMD" => ParamVal::Scalar(SmallBytes::from(
            history::current_event(ctx.state).to_string(),
        )),
        b"USERNAME" => ParamVal::Scalar(
            lookup_scope_scalar(ctx, b"USER")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| crate::expand::prompt::resolve_uid_username(ctx.world.euid())),
        ),
        b"UID" => ParamVal::Scalar(SmallBytes::from(ctx.world.uid().to_string())),
        b"EUID" => ParamVal::Scalar(SmallBytes::from(ctx.world.euid().to_string())),
        b"GID" => ParamVal::Scalar(SmallBytes::from(ctx.world.gid().to_string())),
        b"EGID" => ParamVal::Scalar(SmallBytes::from(ctx.world.egid().to_string())),
        b"PPID" => ParamVal::Scalar(SmallBytes::from(ctx.world.ppid().0.to_string())),
        b"TTY" => ParamVal::Scalar(ctx.world.ttyname(Fd::STDIN).unwrap_or_default()),
        b"LINENO" => ParamVal::Scalar(SmallBytes::from(ctx.state.core.current_lineno.to_string())),
        b"EPOCHSECONDS" => {
            ParamVal::Scalar(SmallBytes::from(ctx.world.realtime_now().0.to_string()))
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
        b"ZSH_EVAL_CONTEXT" => {
            ParamVal::Scalar(join_with_bytes(&ctx.state.core.eval_context, b":"))
        }
        b"zsh_eval_context" => ParamVal::Array(ctx.state.core.eval_context.clone()),
        b"IFS" => ParamVal::Scalar(SmallBytes::from_slice(b" \t\n\0")),
        b"SECONDS" => ParamVal::Scalar(SmallBytes::from(
            (ctx.state.elapsed_seconds_f64() as i64).to_string(),
        )),
        b"RANDOM" => ParamVal::Scalar(SmallBytes::from(
            ctx.state.core.rng.next_zsh_random().to_string(),
        )),
        b"ZSH_SUBSHELL" => {
            ParamVal::Scalar(SmallBytes::from(ctx.state.core.subshell_depth.to_string()))
        }
        b"PWD" => ParamVal::Scalar(
            ctx.world
                .getcwd()
                .map(|c| SmallBytes::from_slice(c.as_bytes()))
                .unwrap_or_else(|_| SmallBytes::from("/")),
        ),
        b"pipestatus" => ParamVal::Array(
            ctx.state
                .core
                .pipestatus
                .iter()
                .map(|st| SmallBytes::from(st.code().to_string()))
                .collect(),
        ),
        b"modules" => build_modules_assoc(ctx),
        b"keymaps" => ParamVal::Array(ctx.state.zle_ref().map_or_else(
            || osh_state::zsh_ext::KeymapTable::new().keymap_names(),
            |z| z.keymaps.keymap_names(),
        )),
        b"widgets" => {
            let default_widgets;
            let table = match ctx.state.zle_ref() {
                Some(z) => &z.widgets,
                None => {
                    default_widgets = osh_state::zsh_ext::WidgetTable::new();
                    &default_widgets
                }
            };
            sorted_assoc(
                table
                    .iter()
                    .map(|(k, kind)| (k.clone(), format_widget_kind(kind))),
            )
        }
        b"options" => ParamVal::Assoc(
            ctx.state
                .list_zsh_options()
                .into_iter()
                .map(|(n, on)| (n, SmallBytes::from(if on { "on" } else { "off" })))
                .collect(),
        ),
        b"functions" => build_functions_assoc(ctx, false)?,
        b"functions_source" => build_functions_assoc(ctx, true)?,
        b"funcstack" => build_funcstack(ctx),
        b"functrace" => build_functrace(ctx, TraceMode::Call),
        b"funcfiletrace" => build_functrace(ctx, TraceMode::File),
        b"funcsourcetrace" => build_functrace(ctx, TraceMode::Source),
        b"parameters" => build_parameters_assoc(ctx),
        b"aliases" => build_alias_assoc(&ctx.state.core.interner, &ctx.state.core.aliases.normal),
        b"galiases" => build_alias_assoc(&ctx.state.core.interner, &ctx.state.core.aliases.global),
        b"saliases" => build_alias_assoc(&ctx.state.core.interner, &ctx.state.core.aliases.suffix),
        b"dis_aliases" => {
            build_alias_assoc(&ctx.state.core.interner, &ctx.state.core.disabled_aliases)
        }
        b"dis_galiases" => {
            build_alias_assoc(&ctx.state.core.interner, &ctx.state.core.disabled_galiases)
        }
        b"dis_saliases" => {
            build_alias_assoc(&ctx.state.core.interner, &ctx.state.core.disabled_saliases)
        }
        b"dis_functions" => lazy_mapfile::build_dis_functions_assoc(ctx)?,
        b"builtins" => ParamVal::Assoc(
            ZSH_BUILTINS
                .iter()
                .copied()
                .filter(|&name| {
                    !ctx.state.core.disabled_builtins.contains(name)
                        && ctx.state.session.modules.is_builtin_enabled(name)
                        && ctx
                            .builtins
                            .is_builtin(name, ctx.state.core.options.dialect)
                })
                .map(|name| (SmallBytes::from_slice(name), SmallBytes::from("defined")))
                .collect(),
        ),
        b"reswords" => ParamVal::Array(
            ZSH_RESWORDS
                .iter()
                .filter(|&&rw| !ctx.state.core.disabled_reswords.contains(rw.as_bytes()))
                .map(|&rw| SmallBytes::from(rw))
                .collect(),
        ),
        b"dis_reswords" => {
            let mut items: Vec<SmallBytes> =
                ctx.state.core.disabled_reswords.iter().cloned().collect();
            items.sort_unstable();
            ParamVal::Array(items)
        }
        b"dis_builtins" => sorted_assoc(
            ctx.state
                .core
                .disabled_builtins
                .iter()
                .map(|k| (k.clone(), SmallBytes::from("defined"))),
        ),
        b"nameddirs" => sorted_assoc(
            ctx.state
                .session
                .named_dirs
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        ),
        b"jobdirs" => build_jobdirs_assoc(&ctx.state.session.jobs),
        b"jobstates" => build_jobstates_assoc(&ctx.state.session.jobs),
        b"jobtexts" => build_jobtexts_assoc(&ctx.state.session.jobs),
        b"langinfo" => build_langinfo_assoc(ctx),
        b"termcap" | b"terminfo" => lazy_mapfile::build_term_assoc(ctx, name_bytes == b"terminfo"),
        b"usergroups" => lazy_mapfile::build_usergroups_assoc(ctx.world),
        b"zsh_scheduled_events" => lazy_mapfile::build_sched_events_array(ctx.state),
        b"dirstack" => ParamVal::Array(ctx.state.session.dir_stack.clone()),
        b"argv" => ParamVal::Array(ctx.state.core.scopes.positional_params().to_vec()),
        b"path" => ParamVal::Array(build_colon_array(ctx, b"PATH").unwrap_or_default()),
        b"PATH" => {
            lookup_scope_scalar_sep(ctx, b"path", b':').map_or(ParamVal::Unset, ParamVal::Scalar)
        }
        b"fpath" => build_fpath_array(ctx),
        b"FPATH" => build_fpath_scalar(ctx),
        b"commands" => build_commands_assoc(ctx),
        b"history" => history::build_history_assoc(ctx.state),
        b"historywords" => history::build_historywords(ctx.state),
        _ => ParamVal::Unset,
    })
}

/// Fast-path O(1) single-key lookup for lazy Zsh special associative tables.
pub(super) fn try_resolve_lazy_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    sub: &Subscript,
) -> Result<Option<ParamVal>, VmError> {
    let Some(name) = ctx.state.core.interner.try_resolve(sym).map(<[u8]>::to_vec) else {
        return Ok(None);
    };
    if name == b"sysparams"
        && !is_locally_shadowed(ctx.state, sym)
        && ctx
            .state
            .session
            .modules
            .is_param_feature_enabled(b"sysparams")
    {
        let key = match sub {
            Subscript::Index(a) => Some(eval_assoc_key(ctx, unit, *a)?),
            Subscript::IndexOrKey { key, .. } | Subscript::Key(key) => {
                Some(expand_assoc_key_word(ctx, unit, *key)?)
            }
            _ => None,
        };
        if let Some(k) = key {
            match k.as_bytes() {
                b"pid" => {
                    return Ok(Some(ParamVal::Scalar(SmallBytes::from(
                        ctx.world.pid().0.to_string(),
                    ))));
                }
                b"ppid" => {
                    return Ok(Some(ParamVal::Scalar(SmallBytes::from(
                        ctx.world.ppid().0.to_string(),
                    ))));
                }
                _ => {}
            }
        }
    }
    let is_extra_lazy = matches!(name.as_slice(), b"mapfile" | b"dis_functions");
    if ctx.state.core.scopes.try_get(sym)?.is_some()
        || (!is_lazy_assoc_table(&name) && !is_extra_lazy)
    {
        return Ok(None);
    }
    if try_autoload_module_feature(ctx, ModuleFeatureKind::Param, &name)?
        == ModAutoloadOutcome::Failed
    {
        return Err(VmError::Exit(ExitStatus::FAILURE));
    }
    if !ctx.state.session.modules.is_param_feature_enabled(&name) {
        return Ok(Some(ParamVal::Unset));
    }
    let key = match sub {
        Subscript::Index(a) => eval_assoc_key(ctx, unit, *a)?,
        Subscript::IndexOrKey { key, .. }
        | Subscript::Slice {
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
        Subscript::At | Subscript::Star | Subscript::Slice { raw_key: None, .. } => {
            return Ok(None);
        }
    };
    lookup_lazy_assoc_entry(ctx, &name, key.as_bytes())
}

pub(super) fn lookup_lazy_assoc_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    table: &[u8],
    k: &[u8],
) -> Result<Option<ParamVal>, VmError> {
    let val = match table {
        b"commands" => lookup_commands_entry(ctx, k),
        b"builtins" => {
            if !ctx.state.core.disabled_builtins.contains(k)
                && ctx.state.session.modules.is_builtin_enabled(k)
                && ctx.builtins.is_builtin(k, ctx.state.core.options.dialect)
            {
                ParamVal::Scalar(SmallBytes::from("defined"))
            } else {
                ParamVal::Unset
            }
        }
        b"dis_builtins" => {
            if ctx.state.core.disabled_builtins.contains(k) {
                ParamVal::Scalar(SmallBytes::from("defined"))
            } else {
                ParamVal::Unset
            }
        }
        b"functions" | b"functions_source" => {
            let src_only = table == b"functions_source";
            let resolved = if let Some(s) = ctx.state.core.interner.lookup(k) {
                if let Some(e) = ctx.state.core.functions.get(s) {
                    Some(if src_only {
                        e.source_file.clone().unwrap_or_default()
                    } else {
                        let hir = e.try_hir().map_err(|err| {
                            VmError::Runtime(format!("corrupt lazy function bytecode: {err}"))
                        })?;
                        SmallBytes::from(osh_hir::zsh_text::format_zsh_func_body(
                            hir,
                            e.root,
                            &ctx.state.core.interner,
                            b"\t",
                        ))
                    })
                } else {
                    ctx.state.session.autoloads.get(s).map(|sp| {
                        if src_only {
                            sp.explicit_path.clone().unwrap_or_default()
                        } else {
                            format_autoload_body(sp)
                        }
                    })
                }
            } else {
                None
            };
            resolved.map_or(ParamVal::Unset, ParamVal::Scalar)
        }
        b"aliases" | b"galiases" | b"saliases" => ctx
            .state
            .core
            .interner
            .lookup(k)
            .and_then(|s| match table {
                b"aliases" => ctx.state.core.aliases.get_normal(s),
                b"galiases" => ctx.state.core.aliases.get_global(s),
                _ => ctx.state.core.aliases.get_suffix(s),
            })
            .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone())),
        b"mapfile" => lazy_mapfile::read_mapfile_entry(ctx.world, k),
        b"dis_aliases" | b"dis_galiases" | b"dis_saliases" => {
            lazy_mapfile::lookup_dis_alias_entry(ctx.state, table, k)
        }
        b"dis_functions" => lazy_mapfile::lookup_dis_function_entry(ctx, k)?,
        b"options" => std::str::from_utf8(k)
            .ok()
            .and_then(|s| ctx.state.get_zsh_option(s))
            .map_or(ParamVal::Unset, |on| {
                ParamVal::Scalar(SmallBytes::from(if on { "on" } else { "off" }))
            }),
        b"modules" => ctx
            .state
            .session
            .modules
            .state(k)
            .map_or(ParamVal::Unset, |st| {
                ParamVal::Scalar(SmallBytes::from(match st {
                    ModuleState::Loaded => "loaded",
                    ModuleState::Autoloaded => "autoloaded",
                }))
            }),
        b"widgets" => {
            let default_widgets;
            let table = match ctx.state.zle_ref() {
                Some(z) => &z.widgets,
                None => {
                    default_widgets = osh_state::zsh_ext::WidgetTable::new();
                    &default_widgets
                }
            };
            table
                .get(k)
                .map_or(ParamVal::Unset, |w| ParamVal::Scalar(format_widget_kind(w)))
        }
        b"nameddirs" => ctx
            .state
            .session
            .named_dirs
            .get(k)
            .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone())),
        b"parameters" => resolve_single_parameter_type(ctx, k),
        b"jobdirs" | b"jobstates" | b"jobtexts" => {
            lookup_job_assoc_entry(&ctx.state.session.jobs, table, k)
        }
        b"langinfo" => lookup_langinfo_entry(ctx, k).map_or(ParamVal::Unset, ParamVal::Scalar),
        b"termcap" | b"terminfo" => lazy_mapfile::lookup_term_entry(ctx, table == b"terminfo", k),
        b"history" => history::lookup_history_entry(ctx.state, k),
        _ => return Ok(None),
    };
    Ok(Some(val))
}

/// Resolves `$commands[k]` honoring `path_cache` and `HASH_CMDS` without re-statting cached entries.
fn lookup_commands_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    cmd: &[u8],
) -> ParamVal {
    if cmd.is_empty() || cmd.contains(&0) || cmd.contains(&b'/') {
        return ParamVal::Unset;
    }
    if let Some(sym) = ctx.state.core.interner.lookup(cmd)
        && let Some(cached) = ctx.state.core.path_table.get(&sym)
    {
        return ParamVal::Scalar(SmallBytes::from_slice(cached.path.as_bytes()));
    }
    let path_val = ctx
        .state
        .core
        .interner
        .lookup(b"PATH")
        .and_then(|s| ctx.state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b':'))
        .unwrap_or_else(|| SmallBytes::from("/usr/local/bin:/usr/bin:/bin"));
    for dir in path_val.as_bytes().split(|&b| b == b':') {
        let mut candidate = Vec::with_capacity(dir.len() + 1 + cmd.len());
        if dir.is_empty() {
            candidate.push(b'.');
        } else {
            candidate.extend_from_slice(dir);
        }
        if !candidate.ends_with(b"/") {
            candidate.push(b'/');
        }
        candidate.extend_from_slice(cmd);
        if let Ok(nfb) = NulFreeBytes::new(candidate)
            && ctx
                .world
                .stat(&nfb)
                .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
        {
            if ctx.state.get_zsh_option("hashcmds").unwrap_or(true) {
                let sym = ctx.state.intern(cmd);
                ctx.state
                    .core
                    .path_table
                    .insert(sym, osh_state::PathEntry::new(nfb.clone()));
            }
            return ParamVal::Scalar(SmallBytes::from_slice(nfb.as_bytes()));
        }
    }
    ParamVal::Unset
}

#[rustfmt::skip]
const ZSH_BUILTINS: &[&[u8]] = &[
    b"-", b".", b":", b"[", b"alias", b"autoload", b"bg", b"bindkey", b"break", b"builtin", b"bye",
    b"cd", b"chdir", b"chgrp", b"chmod", b"chown", b"command", b"compadd", b"comparguments",
    b"compcall", b"compctl", b"compdef", b"compdescribe", b"compfiles", b"compgroups", b"compinit", b"compquote", b"compset",
    b"comptags", b"comptry", b"compvalues", b"continue", b"declare", b"dirs", b"disable", b"disown",
    b"echo", b"echotc", b"echoti", b"emulate", b"enable", b"eval", b"example", b"exec", b"exit",
    b"export", b"false", b"fc", b"fg", b"float", b"functions", b"getln", b"getopts", b"hash",
    b"history", b"integer", b"jobs", b"kill", b"let", b"limit", b"ln", b"local", b"log", b"logout",
    b"mkdir", b"mv", b"noglob", b"pcre_compile", b"pcre_match", b"pcre_study", b"popd", b"print",
    b"printf", b"private", b"pushd", b"pushln", b"pwd", b"r", b"read", b"readonly", b"rehash",
    b"return", b"rm", b"rmdir", b"sched", b"set", b"setopt", b"shift", b"source", b"stat",
    b"strftime", b"suspend", b"sync", b"syserror", b"sysopen", b"sysread", b"sysseek", b"syswrite",
    b"test", b"times", b"trap", b"true", b"ttyctl", b"type", b"typeset", b"ulimit", b"umask",
    b"unalias", b"unfunction", b"unhash", b"unlimit", b"unset", b"unsetopt", b"vared", b"wait",
    b"whence", b"where", b"which", b"zcompile", b"zf_chgrp", b"zf_chmod", b"zf_chown", b"zf_ln",
    b"zf_mkdir", b"zf_mv", b"zf_rm", b"zf_rmdir", b"zf_sync", b"zformat", b"zle", b"zmodload",
    b"zparseopts", b"zprof", b"zpty", b"zregexparse", b"zselect", b"zstat", b"zstyle", b"zsystem",
];

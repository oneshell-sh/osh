//! Feature operations (`-F`, `-lF`, `-FlP`, `-Fe`, `-aF`, `-LaF`) and runtime
//! enable/disable side effects for `zmodload`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::zsh_tables::{ModuleFeature, ModuleFeatureKind};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;
use std::sync::Arc;

use crate::util::{is_valid_ident, write_all_fd, write_builtin_stderr, write_shell_stderr};
use crate::zmodload::{ZmodloadOpts, is_module_loaded, resolve_module_name};
use crate::zmodload_catalog::{
    MODULE_CATALOG, POSIX_ERRNOS, catalog_features, is_module_available, is_vm_lazy_param,
    lookup_module,
};

pub(crate) fn effective_autoloads_for_module(
    state: &ShellState,
    canon: &[u8],
) -> Vec<(ModuleFeature, bool)> {
    let reg = &state.session.modules.features;
    if reg.has_custom_autoloads(canon) {
        return reg
            .autoload_features(canon)
            .map(<[(ModuleFeature, bool)]>::to_vec)
            .unwrap_or_default();
    }
    if let Some(entry) = lookup_module(canon)
        && entry.default_autoload
        && let Some(feats) = catalog_features(entry)
    {
        return feats.into_iter().map(|f| (f, true)).collect();
    }
    Vec::new()
}

pub(crate) fn current_enabled_features(
    state: &ShellState,
    canon: &[u8],
) -> Option<Vec<ModuleFeature>> {
    if !is_module_loaded(state, canon) {
        return None;
    }
    let entry = lookup_module(canon)?;
    let all = catalog_features(entry)?;
    if let Some(explicit) = state.session.modules.features.enabled_features(canon) {
        Some(explicit.to_vec())
    } else {
        Some(all)
    }
}

fn parse_feature_spec_or_err<W: OsWorld>(
    raw_feat: &[u8],
    canon: &[u8],
    valid_list: Option<&[ModuleFeature]>,
    state: &ShellState,
    world: &mut W,
) -> Option<(Option<bool>, ModuleFeature)> {
    let Some((enable_opt, feat)) = ModuleFeature::parse_spec(raw_feat) else {
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!("bad feature: {}", String::from_utf8_lossy(raw_feat)),
        );
        return None;
    };
    if let Some(list) = valid_list
        && !list.contains(&feat)
    {
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!(
                "module `{}' has no such feature: `{}'",
                String::from_utf8_lossy(canon),
                String::from_utf8_lossy(feat.format_spec().as_bytes())
            ),
        );
        return None;
    }
    Some((enable_opt, feat))
}

pub(crate) fn handle_feature_autoloads<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if opts.list_features || opts.list_commands || rest.is_empty() {
        return list_feature_autoloads(opts, rest, state, world);
    }

    let canon = resolve_module_name(state, rest[0].as_bytes());
    let loaded = is_module_loaded(state, canon.as_bytes());
    let catalog = lookup_module(canon.as_bytes()).and_then(catalog_features);

    if !state
        .session
        .modules
        .features
        .has_custom_autoloads(canon.as_bytes())
        && let Some(entry) = lookup_module(canon.as_bytes())
        && entry.default_autoload
        && let Some(defaults) = catalog_features(entry)
    {
        for f in defaults {
            state
                .session
                .modules
                .features
                .set_autoload_feature(canon.clone(), f, true);
        }
    }

    let mut status = ExitStatus::SUCCESS;
    let valid_list = loaded.then_some(catalog.as_deref().unwrap_or(&[]));
    for raw_feat in &rest[1..] {
        let Some((enable_opt, feat)) = parse_feature_spec_or_err(
            raw_feat.as_bytes(),
            canon.as_bytes(),
            valid_list,
            state,
            world,
        ) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        let enable = !(opts.unload || enable_opt == Some(false));
        state
            .session
            .modules
            .features
            .set_autoload_feature(canon.clone(), feat, enable);
    }
    if !loaded {
        state.session.modules.autoload(canon);
    }
    Ok(status)
}

fn list_feature_autoloads<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut out = Vec::new();
    let mods: Vec<SmallBytes> = if let Some(raw_mod) = rest.first() {
        vec![resolve_module_name(state, raw_mod.as_bytes())]
    } else {
        let mut all: Vec<SmallBytes> = MODULE_CATALOG
            .iter()
            .filter(|e| e.default_autoload)
            .map(|e| SmallBytes::from(e.name))
            .collect();
        for (m, _) in state.session.modules.features.all_autoload_features() {
            if !all.contains(m) {
                all.push(m.clone());
            }
        }
        all.sort();
        all
    };

    for m in mods {
        let mut feats =
            if !rest.is_empty() && !opts.list_commands && is_module_loaded(state, m.as_bytes()) {
                current_enabled_features(state, m.as_bytes())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| (f, true))
                    .collect()
            } else {
                effective_autoloads_for_module(state, m.as_bytes())
            };
        if feats.is_empty() {
            continue;
        }
        if opts.list_commands {
            out.extend_from_slice(b"zmodload -Fa ");
            out.extend_from_slice(m.as_bytes());
            for (f, en) in &feats {
                out.push(b' ');
                if !*en {
                    out.push(b'-');
                }
                out.extend_from_slice(f.format_spec().as_bytes());
            }
            out.push(b'\n');
        } else {
            feats.sort_by(|a, b| a.0.cmp(&b.0));
            for (f, en) in &feats {
                if !*en {
                    out.push(b'-');
                }
                out.extend_from_slice(f.format_spec().as_bytes());
                out.push(b'\n');
            }
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

pub(crate) fn handle_feature_ops<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(raw_mod) = rest.first() else {
        write_builtin_stderr(state, world, "zmodload", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let canon = resolve_module_name(state, raw_mod.as_bytes());
    let Some(entry) = lookup_module(canon.as_bytes()) else {
        if !opts.silent {
            write_builtin_stderr(
                state,
                world,
                "zmodload",
                &format!(
                    "no such module: {}",
                    String::from_utf8_lossy(raw_mod.as_bytes())
                ),
            );
        }
        return Ok(ExitStatus::FAILURE);
    };

    if opts.query_loaded {
        if !is_module_loaded(state, canon.as_bytes()) {
            return Ok(ExitStatus::FAILURE);
        }
        let Some(all_feats) = catalog_features(entry) else {
            return Ok(ExitStatus::FAILURE);
        };
        let enabled = current_enabled_features(state, canon.as_bytes()).unwrap_or_default();
        for raw_feat in &rest[1..] {
            let Some((want_state, feat)) = ModuleFeature::parse_spec(raw_feat.as_bytes()) else {
                return Ok(ExitStatus::FAILURE);
            };
            if !all_feats.contains(&feat) {
                return Ok(ExitStatus::FAILURE);
            }
            if let Some(expected) = want_state
                && enabled.contains(&feat) != expected
            {
                return Ok(ExitStatus::FAILURE);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if opts.list_features || opts.array_param.is_some() {
        return list_module_features(
            opts,
            raw_mod.as_bytes(),
            canon.as_bytes(),
            entry,
            state,
            world,
        );
    }

    let Some(all_feats) = catalog_features(entry) else {
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!(
                "module `{}' does not support features",
                String::from_utf8_lossy(canon.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    };

    let mut enabled = if is_module_loaded(state, canon.as_bytes()) {
        current_enabled_features(state, canon.as_bytes()).unwrap_or_default()
    } else if !is_module_available(canon.as_bytes()) {
        if !opts.silent {
            write_builtin_stderr(
                state,
                world,
                "zmodload",
                &format!(
                    "no such module: {}",
                    String::from_utf8_lossy(raw_mod.as_bytes())
                ),
            );
        }
        return Ok(ExitStatus::FAILURE);
    } else {
        state.session.modules.load(canon.clone());
        if canon.as_bytes() == b"zsh/complist" {
            let _ = state.ensure_zle_mut().keymaps.new_keymap("menuselect");
        }
        if canon.as_bytes() == b"zsh/zprof" {
            state.session.zprof.get_or_insert_with(Default::default);
        }
        for f in &all_feats {
            apply_feature_disable(f, state);
        }
        Vec::new()
    };

    let mut status = ExitStatus::SUCCESS;
    for raw_feat in &rest[1..] {
        let Some((enable_opt, feat)) = parse_feature_spec_or_err(
            raw_feat.as_bytes(),
            canon.as_bytes(),
            Some(&all_feats),
            state,
            world,
        ) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if enable_opt.unwrap_or(true) {
            if !enabled.contains(&feat) {
                match apply_feature_enable(canon.as_bytes(), &feat, state, world)? {
                    Ok(()) => enabled.push(feat),
                    Err(code) => status = code,
                }
            }
        } else if let Some(pos) = enabled.iter().position(|f| f == &feat) {
            enabled.remove(pos);
            apply_feature_disable(&feat, state);
        }
    }

    state
        .session
        .modules
        .features
        .set_enabled_features(canon, enabled);
    Ok(status)
}

fn list_module_features<W: OsWorld>(
    opts: &ZmodloadOpts,
    raw_mod: &[u8],
    canon: &[u8],
    entry: &crate::zmodload_catalog::ModuleCatalogEntry,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if !is_module_loaded(state, canon) {
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!("no such module {}", String::from_utf8_lossy(raw_mod)),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let Some(all_feats) = catalog_features(entry) else {
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!(
                "module `{}' does not support features",
                String::from_utf8_lossy(canon)
            ),
        );
        return Ok(ExitStatus::FAILURE);
    };
    let enabled = current_enabled_features(state, canon).unwrap_or_default();
    let items: Vec<SmallBytes> = all_feats
        .iter()
        .map(|f| {
            let mut line = Vec::with_capacity(3 + f.name.len());
            line.push(if enabled.contains(f) { b'+' } else { b'-' });
            line.extend_from_slice(f.format_spec().as_bytes());
            SmallBytes::from(line)
        })
        .collect();

    if let Some(ref var_name) = opts.array_param {
        if !is_valid_ident(var_name.as_bytes()) {
            write_builtin_stderr(state, world, "zmodload", "invalid parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name.as_bytes());
        let policy = state.core.options;
        state
            .core
            .scopes
            .set_var(sym, Value::DenseArray(items), AssignScope::Default, &policy)?;
        return Ok(ExitStatus::SUCCESS);
    }
    let mut out = Vec::new();
    for item in &items {
        out.extend_from_slice(item.as_bytes());
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

pub(crate) fn apply_feature_enable<W: OsWorld>(
    module: &[u8],
    feat: &ModuleFeature,
    state: &mut ShellState,
    world: &mut W,
) -> Result<Result<(), ExitStatus>, VmError> {
    match feat.kind {
        ModuleFeatureKind::Builtin => {
            state.core.disabled_builtins.remove(feat.name.as_bytes());
            Ok(Ok(()))
        }
        ModuleFeatureKind::Param => enable_module_param(module, feat.name.as_bytes(), state, world),
        ModuleFeatureKind::Condition
        | ModuleFeatureKind::InfixCond
        | ModuleFeatureKind::MathFunc => Ok(Ok(())),
    }
}

pub(crate) fn apply_feature_disable(feat: &ModuleFeature, state: &mut ShellState) {
    match feat.kind {
        ModuleFeatureKind::Builtin => {
            state.core.disabled_builtins.insert(feat.name.clone());
        }
        ModuleFeatureKind::Param => {
            if let Some(sym) = state.core.interner.lookup(feat.name.as_bytes()) {
                let only_special = is_vm_lazy_param(feat.name.as_bytes());
                remove_global_slot(state, sym, only_special);
            }
        }
        ModuleFeatureKind::Condition
        | ModuleFeatureKind::InfixCond
        | ModuleFeatureKind::MathFunc => {}
    }
}

fn enable_module_param<W: OsWorld>(
    module: &[u8],
    name: &[u8],
    state: &mut ShellState,
    world: &mut W,
) -> Result<Result<(), ExitStatus>, VmError> {
    let mod_s = String::from_utf8_lossy(module);
    let name_s = String::from_utf8_lossy(name);
    if let Some(sym) = state.core.interner.lookup(name) {
        let reason = if has_local_slot(state, sym) {
            Some("local parameter exists")
        } else if has_global_slot(state, sym) {
            Some("parameter already exists")
        } else {
            None
        };
        if let Some(reason) = reason {
            write_shell_stderr(
                state,
                world,
                &format!("Can't add module parameter `{name_s}': {reason}"),
            );
            write_builtin_stderr(
                state,
                world,
                &mod_s,
                &format!("error when adding parameter `{name_s}'"),
            );
            return Ok(Err(ExitStatus(2)));
        }
    }

    if is_vm_lazy_param(name) {
        return Ok(Ok(()));
    }

    let val = match name {
        b"errnos" => Value::DenseArray(POSIX_ERRNOS.iter().map(|&s| SmallBytes::from(s)).collect()),
        b"sysparams" => {
            let mut map = FxHashMap::default();
            map.insert(
                SmallBytes::from("pid"),
                SmallBytes::from(world.pid().0.to_string()),
            );
            map.insert(
                SmallBytes::from("ppid"),
                SmallBytes::from(world.ppid().0.to_string()),
            );
            Value::AssocArray(Arc::new(map))
        }
        b"terminfo" => {
            Value::AssocArray(Arc::new(crate::modules::build_terminfo_assoc(state, world)))
        }
        b"termcap" => {
            Value::AssocArray(Arc::new(crate::modules::build_termcap_assoc(state, world)))
        }
        b"exint" => Value::Integer(42),
        b"exstr" => Value::Scalar(SmallBytes::from("example")),
        b"exarr" => Value::DenseArray(vec![SmallBytes::from("example"), SmallBytes::from("array")]),
        _ => return Ok(Ok(())),
    };

    let sym = state.intern(name);
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym, val, AssignScope::Global, &policy)?;
    Ok(Ok(()))
}

fn frame_has_slot(frame: &osh_state::ScopeFrame, sym: osh_core::Symbol) -> bool {
    frame.slots.iter().any(
        |cell| matches!(cell, ScopeCell::Slot(slot) if slot.name == sym && slot.value.is_some()),
    )
}

fn has_local_slot(state: &ShellState, sym: osh_core::Symbol) -> bool {
    state
        .core
        .scopes
        .frames
        .iter()
        .skip(1)
        .any(|f| frame_has_slot(f, sym))
}

fn has_global_slot(state: &ShellState, sym: osh_core::Symbol) -> bool {
    state
        .core
        .scopes
        .frames
        .first()
        .is_some_and(|f| frame_has_slot(f, sym))
}

/// Outcome of checking/triggering module autoloading for a builtin name.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum BuiltinAutoloadOutcome {
    NotRegistered,
    Loaded,
    Failed,
}

/// Returns `true` when `name` is not gated on an unloaded non-default catalog module
/// (such as `zsh/example`, `zsh/stat`, or `zsh/system`).
#[must_use]
pub(crate) fn is_catalog_builtin_enabled(state: &ShellState, name: &[u8]) -> bool {
    let mod_name = match name {
        b"example" => b"zsh/example".as_slice(),
        b"stat" | b"zstat" => b"zsh/stat".as_slice(),
        b"syserror" | b"sysread" | b"syswrite" | b"sysopen" | b"sysseek" | b"zsystem" => {
            b"zsh/system".as_slice()
        }
        _ => return true,
    };
    if !state.session.modules.is_loaded(mod_name) {
        return false;
    }
    state
        .session
        .modules
        .features
        .enabled_features(mod_name)
        .is_none_or(|list| {
            list.iter()
                .any(|f| f.kind == ModuleFeatureKind::Builtin && f.name.as_bytes() == name)
        })
}

/// Triggers module autoloading when `builtin <name>` invokes an autoloaded module builtin
/// (`zmodload -ab` / `zmodload -aF`), preserving persistent autoload rules across unloads.
pub(crate) fn try_autoload_builtin<W: OsWorld>(
    name: &[u8],
    state: &mut ShellState,
    world: &mut W,
) -> Result<BuiltinAutoloadOutcome, VmError> {
    if !state.session.modules.features.has_any_autoloads() {
        return Ok(BuiltinAutoloadOutcome::NotRegistered);
    }
    let target = ModuleFeature::new(ModuleFeatureKind::Builtin, SmallBytes::from_slice(name));
    let mut found: Option<(SmallBytes, SmallBytes)> = None;
    for (raw_mod, feats) in state.session.modules.features.all_autoload_features() {
        if feats.iter().any(|(f, en)| *en && f == &target) {
            let canon = resolve_module_name(state, raw_mod.as_bytes());
            if !is_module_loaded(state, canon.as_bytes()) {
                found = Some((raw_mod.clone(), canon));
                break;
            }
        }
    }
    if found.is_none() {
        for (feat, raw_mod) in state.session.modules.features.legacy_autoloads() {
            if feat == &target {
                let canon = resolve_module_name(state, raw_mod.as_bytes());
                if !is_module_loaded(state, canon.as_bytes()) {
                    found = Some((raw_mod.clone(), canon));
                    break;
                }
            }
        }
    }
    let Some((raw_mod, canon)) = found else {
        return Ok(BuiltinAutoloadOutcome::NotRegistered);
    };

    let mut pending_feats: Vec<ModuleFeature> = state
        .session
        .modules
        .features
        .autoload_features(raw_mod.as_bytes())
        .map(|list| {
            list.iter()
                .filter_map(|(f, en)| (*en).then_some(f.clone()))
                .collect()
        })
        .unwrap_or_default();
    for (f, m) in state.session.modules.features.legacy_autoloads() {
        if (m.as_bytes() == raw_mod.as_bytes() || m.as_bytes() == canon.as_bytes())
            && !pending_feats.contains(f)
        {
            pending_feats.push(f.clone());
        }
    }

    let Some(entry) = lookup_module(canon.as_bytes()) else {
        state
            .session
            .modules
            .features
            .remove_autoload_feature(raw_mod.as_bytes(), &target);
        state
            .session
            .modules
            .features
            .remove_legacy_autoload(&target);
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!(
                "no such module: {}",
                String::from_utf8_lossy(canon.as_bytes())
            ),
        );
        return Ok(BuiltinAutoloadOutcome::Failed);
    };
    let load_status = crate::zmodload::load_single_module(canon.clone(), entry, state, world)?;
    if !load_status.is_success() || !is_module_loaded(state, canon.as_bytes()) {
        state
            .session
            .modules
            .features
            .remove_autoload_feature(raw_mod.as_bytes(), &target);
        state
            .session
            .modules
            .features
            .remove_legacy_autoload(&target);
        return Ok(BuiltinAutoloadOutcome::Failed);
    }

    let valid_feats = current_enabled_features(state, canon.as_bytes()).unwrap_or_default();
    let mut target_valid = valid_feats.contains(&target);
    for feat in &pending_feats {
        if !valid_feats.contains(feat) {
            write_shell_stderr(
                state,
                world,
                &format!(
                    "module `{}' has no such feature: `{}': autoload cancelled",
                    String::from_utf8_lossy(canon.as_bytes()),
                    String::from_utf8_lossy(feat.format_spec().as_bytes()),
                ),
            );
            state
                .session
                .modules
                .features
                .remove_autoload_feature(raw_mod.as_bytes(), feat);
            state.session.modules.features.remove_legacy_autoload(feat);
            if *feat == target {
                target_valid = false;
            }
        }
    }
    if target_valid {
        Ok(BuiltinAutoloadOutcome::Loaded)
    } else {
        write_shell_stderr(
            state,
            world,
            &format!(
                "autoloading module {} failed to define builtin: {}",
                String::from_utf8_lossy(canon.as_bytes()),
                String::from_utf8_lossy(name),
            ),
        );
        Ok(BuiltinAutoloadOutcome::Failed)
    }
}

fn remove_global_slot(state: &mut ShellState, sym: osh_core::Symbol, only_special: bool) {
    let Some(frame) = state.core.scopes.frames.first_mut() else {
        return;
    };
    if let Some(idx) = frame.find_slot(sym)
        && let ScopeCell::Slot(slot) = &frame.slots[idx]
        && (!only_special || slot.flags.contains(VarFlags::SPECIAL))
    {
        frame.remove_slot(sym);
    }
}

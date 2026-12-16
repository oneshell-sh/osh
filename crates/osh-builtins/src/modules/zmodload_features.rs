//! Feature operations (`-F`, `-lF`, `-FlP`, `-Fe`, `-aF`, `-LaF`) and runtime
//! enable/disable side effects for `zmodload`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::zsh_ext::{ModuleFeature, ModuleFeatureKind};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;

use crate::util::{is_valid_ident, write_all_fd, write_stderr};
use crate::zmodload::{ZmodloadOpts, is_module_loaded, resolve_module_name};
use crate::zmodload_catalog::{
    MODULE_CATALOG, POSIX_ERRNOS, catalog_features, is_vm_lazy_param, lookup_module,
};

pub(crate) fn effective_autoloads_for_module(
    state: &ShellState,
    canon: &[u8],
) -> Vec<(ModuleFeature, bool)> {
    let reg = &state.autoloads.module_features;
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
    if let Some(explicit) = state.autoloads.module_features.enabled_features(canon) {
        Some(explicit.to_vec())
    } else {
        Some(all)
    }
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
        .autoloads
        .module_features
        .has_custom_autoloads(canon.as_bytes())
        && let Some(entry) = lookup_module(canon.as_bytes())
        && entry.default_autoload
        && let Some(defaults) = catalog_features(entry)
    {
        for f in defaults {
            state
                .autoloads
                .module_features
                .set_autoload_feature(canon.clone(), f, true);
        }
    }

    let mut status = ExitStatus::SUCCESS;
    for raw_feat in &rest[1..] {
        let Some((enable_opt, feat)) = ModuleFeature::parse_spec(raw_feat.as_bytes()) else {
            write_stderr(
                world,
                "zmodload",
                &format!(
                    "bad feature: {}",
                    String::from_utf8_lossy(raw_feat.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        };
        if loaded && !catalog.as_ref().is_some_and(|list| list.contains(&feat)) {
            write_stderr(
                world,
                "zmodload",
                &format!(
                    "module `{}' has no such feature: `{}'",
                    String::from_utf8_lossy(canon.as_bytes()),
                    String::from_utf8_lossy(feat.format_spec().as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        let enable = !(opts.unload || enable_opt == Some(false));
        state
            .autoloads
            .module_features
            .set_autoload_feature(canon.clone(), feat, enable);
    }
    if !loaded {
        state.modules.autoload(canon);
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
        for (m, _) in state.autoloads.module_features.all_autoload_features() {
            if !all.contains(m) {
                all.push(m.clone());
            }
        }
        all.sort();
        all
    };

    for m in mods {
        let mut feats = effective_autoloads_for_module(state, m.as_bytes());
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
        write_stderr(world, "zmodload", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let canon = resolve_module_name(state, raw_mod.as_bytes());
    let Some(entry) = lookup_module(canon.as_bytes()) else {
        write_stderr(
            world,
            "zmodload",
            &format!(
                "no such module: {}",
                String::from_utf8_lossy(raw_mod.as_bytes())
            ),
        );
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
        write_stderr(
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
    } else {
        state.modules.load(canon.clone());
        for f in &all_feats {
            apply_feature_disable(f, state);
        }
        Vec::new()
    };

    let mut status = ExitStatus::SUCCESS;
    for raw_feat in &rest[1..] {
        let Some((enable_opt, feat)) = ModuleFeature::parse_spec(raw_feat.as_bytes()) else {
            write_stderr(
                world,
                "zmodload",
                &format!(
                    "bad feature: {}",
                    String::from_utf8_lossy(raw_feat.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        };
        if !all_feats.contains(&feat) {
            write_stderr(
                world,
                "zmodload",
                &format!(
                    "module `{}' has no such feature: `{}'",
                    String::from_utf8_lossy(canon.as_bytes()),
                    String::from_utf8_lossy(feat.format_spec().as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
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
        .autoloads
        .module_features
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
        write_stderr(
            world,
            "zmodload",
            &format!("no such module {}", String::from_utf8_lossy(raw_mod)),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let Some(all_feats) = catalog_features(entry) else {
        write_stderr(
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
            write_stderr(world, "zmodload", "invalid parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name.as_bytes());
        let policy = state.policy.clone();
        state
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
            state.disabled_builtins.remove(feat.name.as_bytes());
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
            state.disabled_builtins.insert(feat.name.clone());
        }
        ModuleFeatureKind::Param => {
            if !is_vm_lazy_param(feat.name.as_bytes())
                && let Some(sym) = state.interner.lookup(feat.name.as_bytes())
            {
                remove_global_slot(state, sym);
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
    if let Some(sym) = state.interner.lookup(name) {
        if has_local_slot(state, sym) {
            write_stderr(
                world,
                "zmodload",
                &format!("Can't add module parameter `{name_s}': local parameter exists"),
            );
            write_stderr(
                world,
                &mod_s,
                &format!("error when adding parameter `{name_s}'"),
            );
            return Ok(Err(ExitStatus(2)));
        }
        if has_global_slot(state, sym) {
            write_stderr(
                world,
                "zmodload",
                &format!("Can't add module parameter `{name_s}': parameter already exists"),
            );
            write_stderr(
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
            Value::AssocArray(map)
        }
        b"epochtime" => {
            let (secs, nsecs) = world.realtime_now();
            Value::DenseArray(vec![
                SmallBytes::from(secs.to_string()),
                SmallBytes::from(nsecs.to_string()),
            ])
        }
        _ => return Ok(Ok(())),
    };

    let sym = state.intern(name);
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym, val, AssignScope::Global, &policy)?;
    Ok(Ok(()))
}

fn has_local_slot(state: &ShellState, sym: osh_core::Symbol) -> bool {
    state.scopes.frames.iter().skip(2).any(|frame| {
        frame.slots.iter().any(|cell| {
            matches!(cell, ScopeCell::Slot(slot) if slot.name == sym && slot.value.is_some())
        })
    })
}

fn has_global_slot(state: &ShellState, sym: osh_core::Symbol) -> bool {
    state.scopes.frames.get(1).is_some_and(|frame| {
        frame.slots.iter().any(|cell| {
            matches!(cell, ScopeCell::Slot(slot) if slot.name == sym && slot.value.is_some())
        })
    })
}

fn remove_global_slot(state: &mut ShellState, sym: osh_core::Symbol) {
    if let Some(frame) = state.scopes.frames.get_mut(1) {
        for cell in &mut frame.slots {
            if let ScopeCell::Slot(slot) = cell
                && slot.name == sym
            {
                slot.value = None;
                slot.flags.remove(VarFlags::READONLY);
            }
        }
        frame.index = None;
    }
}

//! `unset 'name[subscript]'`.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value, VarFlags, resolve_sparse_index};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use std::sync::Arc;

use crate::util::{eval_arith_int_arg, write_builtin_stderr, write_shell_stderr};

fn expand_bash_unset_subscript<W: OsWorld>(
    key: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<SmallBytes, VmError> {
    let mut out = Vec::with_capacity(key.len());
    let mut i = 0usize;
    let mut unquoted_start = 0usize;
    let mut in_dq = false;
    while i < key.len() {
        let b = key[i];
        if b == b'\\' && i + 1 < key.len() {
            if !in_dq {
                if unquoted_start < i {
                    let seg = host.expand_text(
                        state,
                        world,
                        SmallBytes::from_slice(&key[unquoted_start..i]),
                    )?;
                    out.extend_from_slice(seg.as_bytes());
                }
                out.push(key[i + 1]);
                i += 2;
                unquoted_start = i;
                continue;
            }
            i += 2;
            continue;
        }
        if b == b'"' {
            if unquoted_start < i {
                let seg = host.expand_text(
                    state,
                    world,
                    SmallBytes::from_slice(&key[unquoted_start..i]),
                )?;
                out.extend_from_slice(seg.as_bytes());
            }
            in_dq = !in_dq;
            i += 1;
            unquoted_start = i;
            continue;
        }
        if b == b'\'' && !in_dq {
            if unquoted_start < i {
                let seg = host.expand_text(
                    state,
                    world,
                    SmallBytes::from_slice(&key[unquoted_start..i]),
                )?;
                out.extend_from_slice(seg.as_bytes());
            }
            i += 1;
            let sq_start = i;
            while i < key.len() && key[i] != b'\'' {
                i += 1;
            }
            out.extend_from_slice(&key[sq_start..i]);
            if i < key.len() {
                i += 1;
            }
            unquoted_start = i;
            continue;
        }
        i += 1;
    }
    if unquoted_start < key.len() {
        let seg = host.expand_text(state, world, SmallBytes::from_slice(&key[unquoted_start..]))?;
        out.extend_from_slice(seg.as_bytes());
    }
    Ok(SmallBytes::from(out))
}

fn bash_compat_level(state: &ShellState) -> u32 {
    let Some(sym) = state.core.interner.lookup(b"BASH_COMPAT") else {
        return 53;
    };
    let Some(val) = state.core.scopes.get(sym).and_then(|s| s.value.as_ref()) else {
        return 53;
    };
    let raw = val.to_scalar_bytes(b' ');
    let s = std::str::from_utf8(raw.as_bytes().trim_ascii()).unwrap_or("");
    if s.is_empty() {
        return 53;
    }
    if let Some((maj, min)) = s.split_once('.')
        && let (Ok(a), Ok(b)) = (maj.parse::<u32>(), min.parse::<u32>())
    {
        return a * 10 + b;
    }
    s.parse::<u32>().unwrap_or(53)
}

/// Runs `unset 'name[key]'`. Returns `false` if it fails, and reports it.
pub(super) fn unset_array_element<W: OsWorld>(
    sym: Symbol,
    key: &[u8],
    from_nameref: bool,
    no_reexpand: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    let is_bash = state.core.options.dialect == DialectId::Bash;
    if is_bash {
        match state.core.interner.try_resolve(sym) {
            Some(b"BASH_ALIASES") => {
                if let Some(ksym) = state.core.interner.lookup(key) {
                    state.aliases_mut().remove_normal(ksym);
                }
                return Ok(true);
            }
            Some(b"BASH_CMDS") => {
                if let Some(ksym) = state.core.interner.lookup(key) {
                    state.core.path_table.remove(&ksym);
                }
                return Ok(true);
            }
            _ => {}
        }
    }
    if !is_bash
        && state.core.options.dialect == DialectId::Zsh
        && state.session.modules.is_param_feature_enabled(b"mapfile")
        && state.core.interner.try_resolve(sym) == Some(b"mapfile")
    {
        return Ok(unlink_mapfile_entry(state, world, key));
    }
    if !is_bash
        && state.core.options.dialect == DialectId::Zsh
        && !state.session.zgdbm.bindings.is_empty()
        && let Some(name) = state.core.interner.try_resolve(sym)
    {
        let cur_depth = state.core.scopes.frames.len().saturating_sub(1);
        if let Some(binding) = state.session.zgdbm.find_active(name, cur_depth).cloned() {
            if binding.read_only {
                let name_s = String::from_utf8_lossy(name).into_owned();
                write_shell_stderr(
                    state,
                    world,
                    &state.message(osh_state::Message::Readonly { name: &name_s }),
                );
                return Ok(false);
            }
            if crate::exec_policy_fs::check_write_path(
                state,
                world,
                "unset",
                binding.path.as_bytes(),
            )
            .is_err()
            {
                return Ok(false);
            }
            let mut map = match osh_state::zgdbm::load_db_file(world, binding.path.as_bytes()) {
                Ok(m) => m,
                Err(msg) => {
                    write_builtin_stderr(state, world, "unset", &msg);
                    return Ok(false);
                }
            };
            map.remove(key);
            if let Err(msg) = osh_state::zgdbm::save_db_file(world, binding.path.as_bytes(), &map) {
                write_builtin_stderr(state, world, "unset", &msg);
                return Ok(false);
            }
            let flags = VarFlags::ASSOC
                | VarFlags::SPECIAL
                | if binding.scope_depth > 0 {
                    VarFlags::LOCAL
                } else {
                    VarFlags::empty()
                };
            state.core.scopes.set_slot_raw(
                binding.scope_depth,
                sym,
                Some(Value::AssocArray(std::sync::Arc::new(map))),
                flags,
            );
            return Ok(true);
        }
    }
    let Some((is_readonly, mut val)) = state.core.scopes.get(sym).and_then(|s| {
        let v = s.value.clone().or_else(|| {
            (is_bash && s.flags.contains(VarFlags::ARRAY))
                .then(|| Value::SparseArray(Box::default()))
        })?;
        Some((s.flags.contains(VarFlags::READONLY), v))
    }) else {
        return Ok(true);
    };
    if is_bash && matches!(key, b"@" | b"*") && !matches!(val, Value::AssocArray(_)) {
        if is_readonly {
            report_unset_err(
                state,
                world,
                "unset",
                &osh_state::StateError::ReadonlyVariable { name: sym },
            );
            return Ok(false);
        }
        if bash_compat_level(state) <= 51 {
            return unset_whole(sym, state, world);
        }
        match &mut val {
            Value::SparseArray(map) => {
                map.clear();
                let policy = state.core.options;
                let _ = state
                    .core
                    .scopes
                    .set_var(sym, val, AssignScope::Default, &policy);
                return Ok(true);
            }
            Value::DenseArray(elems) => {
                elems.clear();
                let policy = state.core.options;
                let _ = state
                    .core
                    .scopes
                    .set_var(sym, val, AssignScope::Default, &policy);
                return Ok(true);
            }
            _ => return unset_whole(sym, state, world),
        }
    }
    let changed = match &mut val {
        Value::AssocArray(map) => {
            let expanded;
            let eff_key = if is_bash
                && !no_reexpand
                && !state.get_bash_shopt("assoc_expand_once").unwrap_or(false)
                && (key.contains(&b'$')
                    || key.contains(&b'`')
                    || key.contains(&b'\\')
                    || key.contains(&b'"')
                    || key.contains(&b'\''))
            {
                expanded = expand_bash_unset_subscript(key, state, world, host)?;
                expanded.as_bytes()
            } else {
                key
            };
            Arc::make_mut(map).remove(eff_key);
            true
        }
        Value::SparseArray(_) | Value::DenseArray(_) => {
            let idx = eval_arith_int_arg(key, state, world, host)?;
            if let Value::SparseArray(map) = &val
                && resolve_sparse_index(idx, map, state.core.options.array_base()).is_none()
            {
                let key = String::from_utf8_lossy(key);
                let message = format!("[{key}]: bad array subscript");
                write_builtin_stderr(state, world, "unset", &message);
                return Ok(false);
            }
            val.unset_indexed(idx, state.core.options.array_base());
            true
        }
        // A scalar is element 0 of an array in Bash.
        _ if state.core.options.dialect == DialectId::Bash => {
            if eval_arith_int_arg(key, state, world, host)? == 0 {
                return unset_whole(sym, state, world);
            }
            if from_nameref {
                return Ok(true);
            }
            let name = String::from_utf8_lossy(state.core.interner.resolve_small(sym).as_bytes());
            let message = format!("{name}: not an array variable");
            write_builtin_stderr(state, world, "unset", &message);
            return Ok(false);
        }
        _ => false,
    };
    if changed {
        let policy = state.core.options;
        if let Err(err) = state
            .core
            .scopes
            .set_var(sym, val, AssignScope::Default, &policy)
        {
            report_unset_err(state, world, "unset", &err);
            return Ok(false);
        }
    }
    Ok(true)
}

/// Resolves nameref chain for `unset 'n[0]'` -> `unset 'v[0]'`.
pub(super) fn resolve_unset_array_sym(state: &ShellState, sym: Symbol) -> Symbol {
    if !state.core.options.dialect.caps().bash_arrays_nameref {
        return sym;
    }
    let mut cur = sym;
    for _ in 0..=osh_state::MAX_NAMEREF_HOPS {
        if let Some((_, _, Some(target), None, _)) = state.core.scopes.lookup_nameref_cell(cur) {
            cur = target;
            continue;
        }
        break;
    }
    cur
}

pub(super) fn report_unset_err<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    err: &osh_state::StateError,
) {
    if state.core.options.dialect == DialectId::Bash
        && let osh_state::StateError::ReadonlyVariable { name } = err
    {
        let vname = state
            .core
            .interner
            .try_resolve(*name)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!("{vname}: cannot unset: readonly variable"),
        );
        return;
    }
    let msg = state.describe_error(err);
    if matches!(err, osh_state::StateError::ReadonlyVariable { .. }) {
        write_shell_stderr(state, world, &msg);
    } else {
        write_builtin_stderr(state, world, cmd_name, &msg);
    }
}

fn unset_whole<W: OsWorld>(
    sym: Symbol,
    state: &mut ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    let reveal_outer = !state.get_bash_shopt("localvar_unset").unwrap_or(false);
    if let Err(err) = state.core.scopes.unset_var_bash(sym, reveal_outer) {
        report_unset_err(state, world, "unset", &err);
        return Ok(false);
    }
    if state.core.options.dialect == DialectId::Bash
        && state.core.interner.try_resolve(sym) == Some(b"IGNOREEOF")
    {
        state.set_bash_option("ignoreeof", false);
    }
    Ok(true)
}

/// Handles Zsh `zsh/parameter` special read-only or unloadable module parameters in `unset`.
/// Returns `Some(true)` if handled as read-only error, `Some(false)` if unset normally/cleared,
/// or `None` if `raw` is not an active `zsh/parameter` parameter.
pub(super) fn check_zsh_param_module_unset<W: OsWorld>(
    raw: &[u8],
    state: &mut ShellState,
    world: &mut W,
) -> Option<bool> {
    if matches!(
        raw,
        b"zgdbm_tied"
            | b"ZCURSES_COLORS"
            | b"ZCURSES_COLOR_PAIRS"
            | b"zcurses_attrs"
            | b"zcurses_colors"
            | b"zcurses_keycodes"
            | b"zcurses_windows"
    ) && state.session.modules.is_param_feature_enabled(raw)
        && ((raw == b"zgdbm_tied" && state.session.modules.is_loaded(b"zsh/db/gdbm"))
            || (raw != b"zgdbm_tied" && state.session.modules.is_loaded(b"zsh/curses")))
    {
        crate::util::write_shell_stderr(
            state,
            world,
            &state.message(osh_state::Message::Readonly {
                name: &String::from_utf8_lossy(raw),
            }),
        );
        return Some(true);
    }
    if !state.session.modules.is_loaded(b"zsh/parameter")
        || !state.session.modules.is_param_feature_enabled(raw)
    {
        return None;
    }
    if matches!(
        raw,
        b"builtins"
            | b"reswords"
            | b"dis_reswords"
            | b"patchars"
            | b"dis_patchars"
            | b"funcstack"
            | b"functrace"
            | b"funcfiletrace"
            | b"funcsourcetrace"
            | b"parameters"
            | b"modules"
            | b"history"
            | b"historywords"
            | b"jobtexts"
            | b"jobdirs"
            | b"jobstates"
            | b"userdirs"
    ) {
        crate::util::write_shell_stderr(
            state,
            world,
            &state.message(osh_state::Message::Readonly {
                name: &String::from_utf8_lossy(raw),
            }),
        );
        return Some(true);
    }
    if matches!(
        raw,
        b"options"
            | b"aliases"
            | b"galiases"
            | b"saliases"
            | b"dis_aliases"
            | b"dis_galiases"
            | b"dis_saliases"
            | b"functions"
            | b"dis_functions"
            | b"functions_source"
            | b"commands"
            | b"nameddirs"
            | b"usergroups"
    ) {
        let mut cur = crate::zmodload_features::current_enabled_features(state, b"zsh/parameter")
            .unwrap_or_default();
        cur.retain(|f| {
            !(f.kind == osh_state::ModuleFeatureKind::Param && f.name.as_bytes() == raw)
        });
        state
            .session
            .modules
            .features
            .set_enabled_features(osh_core::SmallBytes::from("zsh/parameter"), cur);
    }
    None
}

pub(super) fn unset_func_arg<W: OsWorld>(
    cmd_name: &str,
    raw: &[u8],
    pattern_mode: bool,
    opts: PatternOpts,
    strict_unfunc: bool,
    state: &mut ShellState,
    world: &mut W,
) -> bool {
    if pattern_mode {
        let pat = compile_pattern_bytes(raw, opts);
        let collect_syms = |iter: &mut dyn Iterator<Item = Symbol>| -> Vec<Symbol> {
            iter.filter(|&sym| {
                state
                    .core
                    .interner
                    .try_resolve(sym)
                    .is_some_and(|n| pat.is_match(n))
            })
            .collect()
        };
        let matching = collect_syms(&mut state.core.functions.iter().map(|(&s, _)| s));
        let auto_matching = collect_syms(&mut state.session.autoloads.iter().map(|(&s, _)| s));
        let empty = matching.is_empty() && auto_matching.is_empty();
        for sym in matching {
            state.functions_mut().remove(sym);
            state.unrecord_trap_fn(sym);
        }
        for sym in auto_matching {
            state.session.autoloads.remove(sym);
        }
        return !(empty && strict_unfunc);
    }
    if raw == b"TRAPEXIT"
        && state.in_function()
        && !state.core.options.get(osh_core::OptId::PosixTraps)
    {
        state.core.func_exit_trap = None;
        return true;
    }
    let mut existed = false;
    if let Some(sym) = state.core.interner.lookup(raw) {
        if state.core.options.dialect == DialectId::Bash
            && state.core.scopes.is_readonly_bash_func(sym)
        {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{}: cannot unset: readonly function",
                    String::from_utf8_lossy(raw)
                ),
            );
            return false;
        }
        if state.functions_mut().remove(sym).is_some() {
            existed = true;
        }
        state.core.scopes.remove_exported_bash_func(sym);
        if state.session.autoloads.remove(sym).is_some() {
            existed = true;
        }
        state.unrecord_trap_fn(sym);
    }
    if !existed && strict_unfunc {
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!(
                "no such hash table element: {}",
                String::from_utf8_lossy(raw)
            ),
        );
        return false;
    }
    true
}

fn unlink_mapfile_entry<W: OsWorld>(state: &mut ShellState, world: &mut W, path: &[u8]) -> bool {
    if crate::exec_policy_fs::check_write_path(state, world, "unset", path).is_err() {
        return false;
    }
    let (dir, base) = match path.iter().rposition(|&b| b == b'/') {
        Some(0) => (b"/".as_slice(), &path[1..]),
        Some(pos) => (&path[..pos], &path[pos + 1..]),
        None => (b".".as_slice(), path),
    };
    if base.is_empty() || base == b"." || base == b".." {
        return true;
    }
    let (Ok(dir_nfb), Ok(base_nfb)) = (
        osh_core::NulFreeBytes::new(dir.to_vec()),
        osh_core::NulFreeBytes::new(base.to_vec()),
    ) else {
        return true;
    };
    let dirfd = match world.open_dir_fd(&dir_nfb) {
        Ok(fd) => fd,
        Err(err) if err.is_not_found() => return true,
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "unset",
                &format!("mapfile: {}: {err}", String::from_utf8_lossy(path)),
            );
            return false;
        }
    };
    let res = world.unlink_at(dirfd, &base_nfb);
    let _ = world.close_fd(dirfd);
    match res {
        Ok(()) => true,
        Err(err) if err.is_not_found() => true,
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "unset",
                &format!("mapfile: {}: {err}", String::from_utf8_lossy(path)),
            );
            false
        }
    }
}

/// Handles Bash `unset` rules for dynamic special variables.
///
/// Returns `Some(false)` when unsetting is rejected (`cannot unset`), or `None` to proceed
/// with normal scope unsetting.
pub(super) fn handle_bash_dynamic_unset<W: OsWorld>(
    raw: &[u8],
    cmd_name: &str,
    state: &mut ShellState,
    world: &mut W,
) -> Option<bool> {
    if !state.core.options.dialect.caps().bash_ext {
        return None;
    }
    if matches!(
        raw,
        b"BASH_LINENO" | b"BASH_SOURCE" | b"BASH_ARGC" | b"BASH_ARGV"
    ) {
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!("{}: cannot unset", String::from_utf8_lossy(raw)),
        );
        return Some(false);
    }
    state.mark_bash_dynamic_unset(raw);
    None
}

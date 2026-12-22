//! Shell function listing, tracing, copying, and formatting helpers for `typeset -f` / `functions`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{ShellState, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::TypesetOpts;

pub(crate) use super::func_format::{format_autoload_entry, format_function_entry};
use crate::util::{write_all_fd, write_builtin_stderr, write_shell_stderr};

pub(super) fn list_functions<W: OsWorld>(
    names: &[SmallBytes],
    names_only: bool,
    pattern_mode: bool,
    tab_spaces: Option<usize>,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut list: Vec<SmallBytes> = Vec::new();
    let mut any_missing = false;
    if names.is_empty() || pattern_mode {
        let mut all_names: Vec<SmallBytes> = Vec::new();
        for (&sym, _) in state.core.functions.iter() {
            if let Some(n) = state.core.interner.try_resolve(sym) {
                all_names.push(SmallBytes::from_slice(n));
            }
        }
        for (&sym, _) in state.session.autoloads.iter() {
            if !state.core.functions.contains(sym)
                && let Some(n) = state.core.interner.try_resolve(sym)
            {
                all_names.push(SmallBytes::from_slice(n));
            }
        }
        all_names.sort_unstable();
        if pattern_mode && !names.is_empty() {
            let pat_opts = osh_pattern::PatternOpts::of(
                &state.syntax_view(),
                state.core.options.glob_nocase(),
            );
            for pat_arg in names {
                let pat = osh_pattern::compile_pattern_bytes(pat_arg.as_bytes(), pat_opts);
                for n in &all_names {
                    if pat.is_match(n.as_bytes()) {
                        list.push(n.clone());
                    }
                }
            }
        } else {
            list = all_names;
        }
    } else {
        for n in names {
            if let Some(sym) = state.core.interner.lookup(n.as_bytes())
                && (state.core.functions.contains(sym) || state.session.autoloads.contains(sym))
            {
                list.push(n.clone());
            } else {
                any_missing = true;
            }
        }
    }
    let mut out = Vec::new();
    for n in &list {
        let nb = n.as_bytes();
        if names_only {
            out.extend_from_slice(nb);
            out.push(b'\n');
        } else if let Some(sym) = state.core.interner.lookup(nb)
            && let Some(entry) = state.core.functions.get(sym).cloned()
        {
            if let Err(err) = format_function_entry(nb, &entry, tab_spaces, state, &mut out) {
                write_builtin_stderr(
                    state,
                    world,
                    "typeset",
                    &format!("{}: {err}", String::from_utf8_lossy(nb)),
                );
                any_missing = true;
            }
        } else if let Some(sym) = state.core.interner.lookup(nb)
            && let Some(spec) = state.session.autoloads.get(sym)
        {
            format_autoload_entry(nb, spec, tab_spaces, state, &mut out);
        } else {
            format_autoload_entry(
                nb,
                &osh_state::AutoloadSpec::default(),
                tab_spaces,
                state,
                &mut out,
            );
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(if any_missing {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    })
}

/// `export -f [name ...]` / `export -fn [name ...]`.
pub(super) fn export_bash_functions<W: OsWorld>(
    names: &[SmallBytes],
    unexport: bool,
    print_mode: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if names.is_empty() {
        let mut exported: Vec<&[u8]> = state
            .core
            .scopes
            .bash_exported_funcs
            .iter()
            .filter_map(|(sym, _)| state.core.interner.try_resolve(*sym))
            .collect();
        exported.sort_unstable();
        let mut out = Vec::new();
        for name in exported {
            out.extend_from_slice(if print_mode {
                b"export -f "
            } else {
                b"declare -fx "
            });
            out.extend_from_slice(name);
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }
    let mut status = ExitStatus::SUCCESS;
    for arg in names {
        let name = arg.as_bytes();
        if name.is_empty() || name.contains(&b'=') || name.contains(&b'/') {
            write_builtin_stderr(
                state,
                world,
                "export",
                &format!("{}: cannot export", String::from_utf8_lossy(name)),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        let sym = state.intern(name);
        if unexport {
            state.core.scopes.remove_exported_bash_func(sym);
            continue;
        }
        let Some(entry) = state.core.functions.get(sym).cloned() else {
            write_builtin_stderr(
                state,
                world,
                "export",
                &format!("{}: not a function", String::from_utf8_lossy(name)),
            );
            status = ExitStatus::FAILURE;
            continue;
        };
        let interner = std::sync::Arc::make_mut(&mut state.core.interner);
        match entry.try_hir_with_interner(interner) {
            Ok(hir) => {
                let formatted =
                    osh_hir::bash_text::format_bash_function(b"", hir, entry.root, interner);
                let trimmed = formatted.strip_prefix(b" ").unwrap_or(&formatted);
                state
                    .core
                    .scopes
                    .set_exported_bash_func(sym, SmallBytes::from_slice(trimmed));
            }
            Err(err) => {
                write_builtin_stderr(
                    state,
                    world,
                    "export",
                    &format!("{}: {err}", String::from_utf8_lossy(name)),
                );
                status = ExitStatus::FAILURE;
            }
        }
    }
    Ok(status)
}

/// `declare -f [name ...]`, `declare -F [name ...]`, `readonly -f [name ...]`, or `declare -xf`.
pub(super) fn list_bash_functions<W: OsWorld>(
    cmd_name: &str,
    names: &[SmallBytes],
    opts: &TypesetOpts,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let names_only = opts.functions_names_only;
    let print_mode = opts.print_mode;
    let want_ro = opts.add_flags.contains(VarFlags::READONLY);
    let rem_ro = opts.remove_flags.contains(VarFlags::READONLY);
    let want_ex = opts.add_flags.contains(VarFlags::EXPORT);
    let unexport = opts.remove_flags.contains(VarFlags::EXPORT);
    let want_tr = opts.func_trace == Some(true);

    if names.iter().any(|n| n.as_bytes().contains(&b'=')) {
        write_builtin_stderr(state, world, cmd_name, "cannot use `-f' to make functions");
        return Ok(ExitStatus::FAILURE);
    }

    let mut out = Vec::new();
    let mut status = ExitStatus::SUCCESS;
    if names.is_empty() {
        let mut functions: Vec<_> = state
            .core
            .functions
            .iter()
            .filter_map(|(&symbol, entry)| {
                Some((
                    symbol,
                    SmallBytes::from_slice(state.core.interner.try_resolve(symbol)?),
                    entry.clone(),
                ))
            })
            .collect();
        functions.sort_unstable_by(|(_, a, _), (_, b, _)| a.as_bytes().cmp(b.as_bytes()));
        for (sym, name, entry) in functions {
            let name = name.as_bytes();
            let is_ro = state.core.scopes.is_readonly_bash_func(sym);
            let is_ex = state.core.scopes.is_exported_bash_func(sym);
            let is_tr = entry.traced;
            if want_ro && !is_ro {
                continue;
            }
            if want_ex && !is_ex {
                continue;
            }
            if want_tr && !is_tr {
                continue;
            }
            if !names_only
                && let Err(err) = format_function_entry(name, &entry, None, state, &mut out)
            {
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{}: {err}", String::from_utf8_lossy(name)),
                );
                status = ExitStatus::FAILURE;
                continue;
            }
            if names_only || is_ro || is_tr || is_ex {
                out.extend_from_slice(b"declare -f");
                if is_ro {
                    out.push(b'r');
                }
                if is_tr {
                    out.push(b't');
                }
                if is_ex {
                    out.push(b'x');
                }
                out.push(b' ');
                out.extend_from_slice(name);
                out.push(b'\n');
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(status);
    }

    if !names_only && !print_mode && (want_ro || rem_ro || want_ex || unexport) {
        for name in names {
            let nb = name.as_bytes();
            let sym = state.core.interner.lookup(nb);
            let entry = sym.and_then(|s| state.core.functions.get(s).cloned());
            let Some((sym, entry)) = sym.zip(entry) else {
                let text = String::from_utf8_lossy(nb);
                let msg = if matches!(cmd_name, "readonly" | "export") {
                    format!("{text}: not a function")
                } else {
                    format!("{text}: not found")
                };
                write_builtin_stderr(state, world, cmd_name, &msg);
                status = ExitStatus::FAILURE;
                continue;
            };
            if rem_ro && state.core.scopes.is_readonly_bash_func(sym) {
                let text = String::from_utf8_lossy(nb);
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{text}: readonly function"),
                );
                status = ExitStatus::FAILURE;
                continue;
            }
            if want_ro {
                state.core.scopes.set_readonly_bash_func(sym);
            }
            if unexport {
                state.core.scopes.remove_exported_bash_func(sym);
            } else if want_ex {
                let interner = std::sync::Arc::make_mut(&mut state.core.interner);
                match entry.try_hir_with_interner(interner) {
                    Ok(hir) => {
                        let formatted = osh_hir::bash_text::format_bash_function(
                            b"", hir, entry.root, interner,
                        );
                        let trimmed = formatted.strip_prefix(b" ").unwrap_or(&formatted);
                        state
                            .core
                            .scopes
                            .set_exported_bash_func(sym, SmallBytes::from_slice(trimmed));
                    }
                    Err(err) => {
                        write_builtin_stderr(
                            state,
                            world,
                            cmd_name,
                            &format!("{}: {err}", String::from_utf8_lossy(nb)),
                        );
                        status = ExitStatus::FAILURE;
                    }
                }
            }
        }
        return Ok(status);
    }

    for name in names {
        let symbol = state.core.interner.lookup(name.as_bytes());
        match symbol.and_then(|symbol| state.core.functions.get(symbol).cloned()) {
            Some(_) if names_only => {
                out.extend_from_slice(name.as_bytes());
                out.push(b'\n');
            }
            Some(entry) => {
                if let Err(err) =
                    format_function_entry(name.as_bytes(), &entry, None, state, &mut out)
                {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!("{}: {err}", String::from_utf8_lossy(name.as_bytes())),
                    );
                    status = ExitStatus::FAILURE;
                }
            }
            None => {
                if print_mode {
                    let msg = format!("{}: not found", String::from_utf8_lossy(name.as_bytes()));
                    write_builtin_stderr(state, world, cmd_name, &msg);
                }
                status = ExitStatus::FAILURE;
            }
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(status)
}

/// Applies `-t`/`+t`/`-T`/`+T` tracing flags to named functions (`functions` / `typeset -f`).
pub(crate) fn apply_function_trace_flags(
    names: &[SmallBytes],
    trace_t: Option<bool>,
    trace_cap_t: Option<bool>,
    warn_nested: Option<bool>,
    state: &mut ShellState,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for name in names {
        let Some(sym) = state.core.interner.lookup(name.as_bytes()) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if let Some(entry) = state.core.functions.get(sym).cloned() {
            if trace_t.is_some() || trace_cap_t.is_some() {
                let mut traced = entry.traced;
                let mut trace_local = entry.trace_local;
                if let Some(on) = trace_t {
                    if on {
                        traced = true;
                    } else {
                        traced = false;
                        trace_local = false;
                    }
                }
                if let Some(on) = trace_cap_t {
                    if on {
                        traced = true;
                        trace_local = true;
                    } else {
                        traced = false;
                        trace_local = false;
                    }
                }
                let _ = state.functions_mut().set_trace(sym, traced, trace_local);
            }
            if let Some(on) = warn_nested {
                let _ = state.functions_mut().set_warn_nested_var(sym, on);
            }
        } else {
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// Copies a function or autoload definition (`functions -c src dst`).
pub(crate) fn copy_function_entry<W: OsWorld>(
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if rest.len() != 2 {
        write_builtin_stderr(state, world, "functions", "-c requires two arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(src_sym) = state.core.interner.lookup(rest[0].as_bytes()) else {
        write_builtin_stderr(state, world, "functions", "no such function");
        return Ok(ExitStatus::FAILURE);
    };
    if !state.core.functions.contains(src_sym)
        && let Some(aspec) = state.session.autoloads.get(src_sym).cloned()
        && !crate::system::autoload_cmd::eager_load_autoload(
            rest[0].as_bytes(),
            src_sym,
            &aspec,
            state,
            world,
            host,
        )?
    {
        write_shell_stderr(
            state,
            world,
            &format!(
                "{}: function definition file not found",
                String::from_utf8_lossy(rest[0].as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    if let Some(entry) = state.core.functions.get(src_sym).cloned() {
        let hir = entry
            .try_hir_with_interner(std::sync::Arc::make_mut(&mut state.core.interner))
            .map_err(|e| VmError::Runtime(format!("corrupt lazy function bytecode: {e}")))?
            .clone();
        let dst_sym = state.intern(rest[1].as_bytes());
        let _ = state.functions_mut().define_with_root(
            dst_sym,
            entry.dialect,
            hir,
            entry.root,
            entry.func_line_base,
            entry.defined_at,
            entry.source_text.clone(),
        );
        if entry.source_file.is_some() || entry.source_line > 0 {
            let _ = state.functions_mut().set_source(
                dst_sym,
                entry.source_file.clone(),
                entry.source_line,
            );
        }
        if entry.traced {
            let _ = state
                .functions_mut()
                .set_trace(dst_sym, entry.traced, entry.trace_local);
        }
        if let Some(ref sticky) = entry.sticky_emulation {
            let _ = state
                .functions_mut()
                .set_sticky_emulation(dst_sym, Some((**sticky).clone()));
        }
        return Ok(ExitStatus::SUCCESS);
    }
    write_builtin_stderr(state, world, "functions", "no such function");
    Ok(ExitStatus::FAILURE)
}

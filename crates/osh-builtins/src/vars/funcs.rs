//! Shell function listing, tracing, copying, and formatting helpers for `typeset -f` / `functions`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{FunctionEntry, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{write_all_fd, write_stderr};

pub(super) fn list_functions<W: OsWorld>(
    names: &[SmallBytes],
    names_only: bool,
    pattern_mode: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut list: Vec<&[u8]> = Vec::new();
    if names.is_empty() || pattern_mode {
        let mut all_names: Vec<&[u8]> = Vec::new();
        for (&sym, _) in state.functions.iter() {
            if let Some(n) = state.interner.try_resolve(sym) {
                all_names.push(n);
            }
        }
        for (&sym, _) in state.autoloads.iter() {
            if !state.functions.contains(sym)
                && let Some(n) = state.interner.try_resolve(sym)
            {
                all_names.push(n);
            }
        }
        all_names.sort_unstable();
        if pattern_mode && !names.is_empty() {
            let pat_opts = osh_pattern::PatternOpts {
                extended_glob: state.syntax.extended_glob,
                ksh_glob: state.syntax.ksh_glob,
                nocase: state.policy.glob_nocase,
            };
            for pat_arg in names {
                let pat = osh_pattern::compile_pattern_bytes(pat_arg.as_bytes(), pat_opts);
                for &n in &all_names {
                    if pat.is_match(n) {
                        list.push(n);
                    }
                }
            }
        } else {
            list = all_names;
        }
    } else {
        for n in names {
            if let Some(sym) = state.interner.lookup(n.as_bytes())
                && (state.functions.contains(sym) || state.autoloads.contains(sym))
            {
                list.push(n.as_bytes());
            } else {
                return Ok(ExitStatus::FAILURE);
            }
        }
    }
    let mut out = Vec::new();
    for n in list {
        if names_only {
            out.extend_from_slice(n);
            out.push(b'\n');
        } else if let Some(sym) = state.interner.lookup(n)
            && let Some(entry) = state.functions.get(sym)
        {
            format_function_entry(n, entry, None, &mut out);
        } else {
            out.extend_from_slice(n);
            out.extend_from_slice(b" () {\n\t# undefined\n\tbuiltin autoload -X\n}\n");
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// Applies `-t`/`+t`/`-T`/`+T` tracing flags to named functions (`functions` / `typeset -f`).
pub(crate) fn apply_function_trace_flags(
    names: &[SmallBytes],
    trace_t: Option<bool>,
    trace_cap_t: Option<bool>,
    state: &mut ShellState,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for name in names {
        let Some(sym) = state.interner.lookup(name.as_bytes()) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if let Some(entry) = state.functions.get(sym).cloned() {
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
        write_stderr(world, "functions", "-c requires two arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(src_sym) = state.interner.lookup(rest[0].as_bytes()) else {
        write_stderr(world, "functions", "no such function");
        return Ok(ExitStatus::FAILURE);
    };
    if !state.functions.contains(src_sym)
        && let Some(aspec) = state.autoloads.get(src_sym).cloned()
        && !crate::system::autoload_cmd::eager_load_autoload(
            rest[0].as_bytes(),
            src_sym,
            &aspec,
            state,
            world,
            host,
        )?
    {
        write_stderr(
            world,
            &String::from_utf8_lossy(rest[0].as_bytes()),
            "function definition file not found",
        );
        return Ok(ExitStatus::FAILURE);
    }
    if let Some(entry) = state.functions.get(src_sym).cloned() {
        let dst_sym = state.intern(rest[1].as_bytes());
        let _ = state.functions_mut().define(
            dst_sym,
            entry.dialect,
            entry.hir.clone(),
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
        return Ok(ExitStatus::SUCCESS);
    }
    write_stderr(world, "functions", "no such function");
    Ok(ExitStatus::FAILURE)
}

/// Formats a shell function definition for `functions`, `typeset -f`, and `which`.
pub(crate) fn format_function_entry(
    name: &[u8],
    entry: &FunctionEntry,
    tab_spaces: Option<usize>,
    out: &mut Vec<u8>,
) {
    let indent_str: String = match tab_spaces {
        Some(n) => " ".repeat(n),
        None => "\t".to_owned(),
    };
    let indent = indent_str.as_bytes();
    out.extend_from_slice(name);
    out.extend_from_slice(b" () {\n");
    if entry.traced {
        out.extend_from_slice(indent);
        out.extend_from_slice(b"# traced\n");
    }
    if let Some(ref src) = entry.source_text {
        let trimmed = src.trim();
        let body = if trimmed.starts_with('{') && trimmed.ends_with('}') {
            trimmed[1..trimmed.len() - 1].trim()
        } else {
            trimmed
        };
        if !body.is_empty() {
            let lines: Vec<&str> = body.lines().collect();
            let single = lines.len() == 1;
            for line in lines {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let l = if single {
                    l.strip_suffix(';').map(str::trim_end).unwrap_or(l)
                } else {
                    l
                };
                out.extend_from_slice(indent);
                out.extend_from_slice(l.as_bytes());
                out.push(b'\n');
            }
        }
    } else {
        out.extend_from_slice(indent);
        out.extend_from_slice(b"# function\n");
    }
    out.extend_from_slice(b"}\n");
}

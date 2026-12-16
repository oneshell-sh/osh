//! Variable declaration builtins (`export`, `readonly`, `local`, `typeset`, `declare`,
//! `integer`, `float`) plus option and emulation re-exports.

mod apply;
mod emulate;
pub(crate) mod format;
mod func_format;
mod func_format_aux;
mod funcs;
mod opts;
mod tied;

pub(crate) use emulate::builtin_emulate;
pub(crate) use opts::{
    builtin_set, builtin_setopt, builtin_shift, builtin_unfunction, builtin_unset, builtin_unsetopt,
};

use apply::{
    GLOBAL_FRAME_IDX, TypesetOpts, apply_typeset_args, apply_typeset_pattern_decl, parse_opt_num,
};
pub(super) use format::print_vars_matching;
use format::{PrintVarMode, list_functions, print_vars_with_mode};
use osh_core::{ExitStatus, SmallBytes};
use osh_state::{ScopeKind, ShellState, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use tied::{ensure_special_tied_initialized, handle_tied_typeset};

use crate::util::write_stderr;

/// `export [-pnap...] [name[=value] ...]`
pub(crate) fn builtin_export<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("export", args, VarFlags::EXPORT, false, state, world, host)
}

/// `readonly [-pap...] [name[=value] ...]`
pub(crate) fn builtin_readonly<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset(
        "readonly",
        args,
        VarFlags::READONLY,
        false,
        state,
        world,
        host,
    )
}

/// `local [opts] [name[=value] ...]`
pub(crate) fn builtin_local<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("local", args, VarFlags::empty(), true, state, world, host)
}

/// `typeset` / `declare`
pub(crate) fn builtin_typeset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset(
        "typeset",
        args,
        VarFlags::empty(),
        false,
        state,
        world,
        host,
    )
}

/// `integer [opts] [name[=value] ...]`
pub(crate) fn builtin_integer<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset(
        "integer",
        args,
        VarFlags::INTEGER,
        false,
        state,
        world,
        host,
    )
}

/// `float [opts] [name[=value] ...]`
pub(crate) fn builtin_float<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("float", args, VarFlags::FLOAT, false, state, world, host)
}

fn run_typeset<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    base_flags: VarFlags,
    force_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut opts = TypesetOpts {
        add_flags: base_flags,
        force_local,
        ..TypesetOpts::default()
    };
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"+" {
            opts.pattern_plus = true;
            idx += 1;
            continue;
        }
        if b.len() < 2 || (b[0] != b'-' && b[0] != b'+') {
            break;
        }
        let adding = b[0] == b'-';
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'g' => {
                    opts.global_flag = Some(adding);
                    opts.has_attr_flags = true;
                }
                b'x' if opts.functions => {
                    if let Some(n) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 1024) {
                        opts.func_tab_spaces = Some(n as usize);
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'x' => {
                    set_flag(&mut opts, VarFlags::EXPORT, adding);
                    opts.has_attr_flags = true;
                }
                b'r' => {
                    set_flag(&mut opts, VarFlags::READONLY, adding);
                    opts.has_attr_flags = true;
                }
                b'i' => {
                    set_flag(&mut opts, VarFlags::INTEGER, adding);
                    opts.has_attr_flags = true;
                    if adding {
                        opts.remove_flags |= VarFlags::FLOAT;
                    }
                    if let Some(base) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 2, 36) {
                        if adding {
                            opts.int_base = Some(base as u8);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'F' | b'E' => {
                    let is_fixed = b[ci] == b'F';
                    set_flag(&mut opts, VarFlags::FLOAT, adding);
                    opts.has_attr_flags = true;
                    if adding {
                        opts.remove_flags |= VarFlags::INTEGER;
                        opts.float_fixed = Some(is_fixed);
                    }
                    if let Some(p) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 63) {
                        if adding {
                            opts.float_prec = Some(p as u8);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'a' => {
                    opts.array = adding;
                    set_flag(&mut opts, VarFlags::ARRAY, adding);
                    opts.has_attr_flags = true;
                }
                b'A' => {
                    opts.assoc = adding;
                    set_flag(&mut opts, VarFlags::ASSOC, adding);
                    opts.has_attr_flags = true;
                }
                b'U' => {
                    set_flag(&mut opts, VarFlags::UNIQUE, adding);
                    opts.has_attr_flags = true;
                }
                b'l' => {
                    set_flag(&mut opts, VarFlags::LOWERCASE, adding);
                    opts.has_attr_flags = true;
                }
                b'u' => {
                    set_flag(&mut opts, VarFlags::UPPERCASE, adding);
                    opts.has_attr_flags = true;
                }
                b'H' => {
                    set_flag(&mut opts, VarFlags::HIDE, adding);
                    opts.has_attr_flags = true;
                }
                b'h' => {
                    set_flag(&mut opts, VarFlags::HIDE_SPECIAL, adding);
                    opts.has_attr_flags = true;
                }
                b'P' if state.modules.is_loaded(b"zsh/param/private") => {
                    set_flag(&mut opts, VarFlags::PRIVATE, adding);
                    opts.has_attr_flags = true;
                }
                b'T' => {
                    if opts.functions {
                        opts.func_trace_local = Some(adding);
                    } else if adding {
                        opts.tied = true;
                    } else {
                        opts.untie_error = true;
                    }
                }
                b'n' => {
                    if cmd_name == "export" {
                        opts.unexport = adding;
                        if adding {
                            opts.add_flags.remove(VarFlags::EXPORT);
                            opts.remove_flags |= VarFlags::EXPORT;
                        }
                    } else {
                        opts.nameref = adding;
                    }
                }
                b'p' => {
                    opts.print_mode = adding;
                    if adding
                        && let Some(n) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 1, 1)
                    {
                        opts.print_one_per_line = n == 1;
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'f' => {
                    if cmd_name != "export" {
                        opts.functions = true;
                        if !adding {
                            opts.functions_names_only = true;
                        }
                    }
                }
                b'm' => {
                    opts.pattern_mode = true;
                    if !adding {
                        opts.pattern_plus = true;
                    }
                }
                b't' if opts.functions => {
                    opts.func_trace = Some(adding);
                }
                b'W' if opts.functions => {
                    opts.func_warn_nested = Some(adding);
                }
                b't' => {
                    set_flag(&mut opts, VarFlags::TAGGED, adding);
                    opts.has_attr_flags = true;
                }
                b'L' | b'R' | b'Z' => {
                    let flag = match b[ci] {
                        b'L' => VarFlags::LEFT_JUSTIFY,
                        b'R' => VarFlags::RIGHT_JUSTIFY,
                        _ => VarFlags::ZERO_FILL,
                    };
                    set_flag(&mut opts, flag, adding);
                    opts.has_attr_flags = true;
                    if adding && flag == VarFlags::LEFT_JUSTIFY {
                        opts.remove_flags |= VarFlags::RIGHT_JUSTIFY;
                    } else if adding && flag == VarFlags::RIGHT_JUSTIFY {
                        opts.remove_flags |= VarFlags::LEFT_JUSTIFY;
                    }
                    if let Some(w) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 65535) {
                        if adding {
                            opts.justify_width = Some(w as u16);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                _ => {
                    let sign = if adding { '-' } else { '+' };
                    write_stderr(
                        world,
                        cmd_name,
                        &format!("bad option: {sign}{}", b[ci] as char),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let rest = &args[idx..];
    if opts.functions {
        if (opts.func_trace.is_some()
            || opts.func_trace_local.is_some()
            || opts.func_warn_nested.is_some())
            && !rest.is_empty()
            && !opts.pattern_mode
        {
            return format::apply_function_trace_flags(
                rest,
                opts.func_trace,
                opts.func_trace_local,
                opts.func_warn_nested,
                state,
            );
        }
        return list_functions(
            rest,
            opts.functions_names_only,
            opts.pattern_mode,
            opts.func_tab_spaces,
            state,
            world,
        );
    }
    if opts.untie_error {
        write_stderr(world, cmd_name, "use unset to remove tied variables");
        return Ok(ExitStatus::FAILURE);
    }
    if opts.tied {
        return handle_tied_typeset(cmd_name, rest, &opts, state, world);
    }

    let is_global = resolve_is_global(cmd_name, &opts, state);
    let make_local = opts.force_local || (!is_global && is_in_function(state));

    if opts.pattern_mode && !rest.is_empty() {
        if !opts.print_mode && (opts.has_attr_flags || opts.force_local) {
            return apply_typeset_pattern_decl(cmd_name, rest, &opts, make_local, state, world);
        }
        let pats: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        let mode = if opts.print_mode {
            PrintVarMode::PatternPrintP {
                one_per_line: opts.print_one_per_line,
            }
        } else if opts.pattern_plus {
            PrintVarMode::PatternTypes
        } else {
            PrintVarMode::PatternAssign
        };
        return print_vars_with_mode(state, world, opts.add_flags, Some(&pats), "typeset ", mode);
    }
    if rest.is_empty() {
        if cmd_name == "export" || cmd_name == "readonly" {
            let posix = state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS);
            let req = if cmd_name == "export" {
                VarFlags::EXPORT
            } else {
                VarFlags::READONLY
            };
            let prefix = if cmd_name == "export" {
                "export "
            } else {
                "readonly "
            };
            let mode = if opts.print_mode {
                PrintVarMode::ExportReadonlyP {
                    posix,
                    include_arrays: opts.array,
                }
            } else if posix {
                PrintVarMode::ExportReadonlyP {
                    posix: true,
                    include_arrays: opts.array,
                }
            } else {
                PrintVarMode::Normal
            };
            return print_vars_with_mode(state, world, req, None, prefix, mode);
        }
        let mode = if opts.print_mode {
            PrintVarMode::PatternPrintP {
                one_per_line: opts.print_one_per_line,
            }
        } else if opts.pattern_plus {
            PrintVarMode::BareTypesetPlus
        } else {
            PrintVarMode::BareTypeset
        };
        return print_vars_with_mode(state, world, opts.add_flags, None, "typeset ", mode);
    }
    if opts.print_mode {
        if (cmd_name == "export" || cmd_name == "readonly")
            && state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS)
        {
            return apply_typeset_args(cmd_name, rest, &opts, make_local, state, world, host);
        }
        for arg in rest {
            ensure_special_tied_initialized(state, arg.as_bytes());
        }
        let names: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        return print_vars_with_mode(
            state,
            world,
            VarFlags::empty(),
            Some(&names),
            "typeset ",
            PrintVarMode::ExplicitPrintP {
                one_per_line: opts.print_one_per_line,
            },
        );
    }

    apply_typeset_args(cmd_name, rest, &opts, make_local, state, world, host)
}

fn resolve_is_global(cmd_name: &str, opts: &TypesetOpts, state: &ShellState) -> bool {
    match opts.global_flag {
        Some(g) => g,
        None => {
            !opts.force_local
                && ((opts.add_flags.contains(VarFlags::EXPORT)
                    && state.hot_opt(osh_state::HotOptions::GLOBAL_EXPORT))
                    || (cmd_name == "readonly"
                        && state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS)))
        }
    }
}

fn set_flag(opts: &mut TypesetOpts, flag: VarFlags, adding: bool) {
    if adding {
        opts.add_flags |= flag;
        opts.remove_flags.remove(flag);
    } else {
        opts.remove_flags |= flag;
        opts.add_flags.remove(flag);
    }
}

pub(super) fn is_in_function(state: &ShellState) -> bool {
    state
        .scopes
        .frames
        .iter()
        .skip(GLOBAL_FRAME_IDX + 1)
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }))
}

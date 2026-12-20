//! Variable declaration builtins (`export`, `readonly`, `local`, `typeset`, `declare`,
//! `integer`, `float`) plus option and emulation re-exports.

mod apply;
mod bash_format;
mod bash_list;
mod bash_set;
mod emulate;
pub(crate) mod format;
mod func_format;
mod funcs;
mod inherit;
mod nameref;
mod opts;
mod pattern;
mod slot_ops;
mod subscript;
mod tied;
mod unset;

pub(crate) use emulate::builtin_emulate;
pub(crate) use opts::{
    builtin_set, builtin_setopt, builtin_shift, builtin_unfunction, builtin_unset, builtin_unsetopt,
};

use apply::{GLOBAL_FRAME_IDX, TypesetOpts, apply_typeset_args};
use bash_list::{Selection, list_assignments, list_declarations, print_declarations};
pub(super) use format::print_vars_matching;
use format::{PrintVarMode, list_functions, print_vars_with_mode};
use funcs::{export_bash_functions, list_bash_functions};
use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_state::{CaseMap, ScopeKind, ShellState, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use pattern::apply_typeset_pattern_decl;
use tied::{ensure_special_tied_initialized, handle_tied_typeset};

use crate::flags::FlagParser;
use crate::util::write_builtin_stderr;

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
    if state.core.options.dialect == DialectId::Bash && !is_in_function(state) {
        write_builtin_stderr(state, world, "local", "can only be used in a function");
        return Ok(ExitStatus::FAILURE);
    }
    run_typeset("local", args, VarFlags::empty(), true, state, world, host)
}

/// Returns the options that a builtin which declares variables has in Bash.
fn bash_options_of(builtin: &str) -> &'static [u8] {
    match builtin {
        "export" | "readonly" => b"aAfnp",
        _ => b"aAcfFgiIlnprtux",
    }
}

/// `typeset [opts] [name[=value] ...]`
pub(crate) fn builtin_typeset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let no_flags = VarFlags::empty();
    run_typeset("typeset", args, no_flags, false, state, world, host)
}

/// `declare [opts] [name[=value] ...]`, the same as `typeset`
pub(crate) fn builtin_declare<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let no_flags = VarFlags::empty();
    run_typeset("declare", args, no_flags, false, state, world, host)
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
    let mut var_only_flag: Option<(bool, u8)> = None;
    let mut fp = FlagParser::new(args).with_plus();
    loop {
        if fp.take_raw_if(|b| b == b"+").is_some() {
            opts.pattern_plus = true;
            continue;
        }
        let Some((is_plus, c)) = fp.next_flag() else {
            break;
        };
        let adding = !is_plus;
        if state.core.options.dialect != DialectId::Zsh && !bash_options_of(cmd_name).contains(&c) {
            return Ok(fp.bad_option(state, world, cmd_name, c));
        }
        if state.core.options.dialect == DialectId::Bash
            && matches!(
                c,
                b'a' | b'A' | b'c' | b'g' | b'i' | b'I' | b'l' | b'u' | b'n'
            )
            && cmd_name != "export"
            && cmd_name != "readonly"
        {
            var_only_flag.get_or_insert((adding, c));
        }
        match c {
            b'g' if cmd_name == "local" => return Ok(fp.bad_option(state, world, cmd_name, b'g')),
            b'g' => {
                opts.global_flag = Some(adding);
                opts.has_attr_flags = true;
            }
            b'x' if opts.functions && state.core.options.dialect == DialectId::Zsh => {
                if let Some(n) = fp.take_opt_num(0, 1024) {
                    opts.func_tab_spaces = Some(n as usize);
                }
            }
            b'l' | b'u' | b'c' if state.core.options.dialect == DialectId::Bash => {
                set_case_flag(&mut opts, c, adding);
                opts.has_attr_flags = true;
            }
            b'x' | b'r' | b'U' | b'l' | b'u' | b'H' | b'h' => {
                let flag = match c {
                    b'x' => VarFlags::EXPORT,
                    b'r' => VarFlags::READONLY,
                    b'U' => VarFlags::UNIQUE,
                    b'l' => VarFlags::LOWERCASE,
                    b'u' => VarFlags::UPPERCASE,
                    b'H' => VarFlags::HIDE,
                    _ => VarFlags::HIDE_SPECIAL,
                };
                set_flag(&mut opts, flag, adding);
                opts.has_attr_flags = true;
            }
            b'i' => {
                set_flag(&mut opts, VarFlags::INTEGER, adding);
                opts.has_attr_flags = true;
                if adding {
                    opts.remove_flags |= VarFlags::FLOAT;
                }
                if let Some(base) = fp.take_opt_num(2, 36)
                    && adding
                {
                    opts.int_base = Some(base as u8);
                }
            }
            b'F' if state.core.options.dialect != DialectId::Zsh => {
                opts.functions = true;
                opts.functions_names_only = true;
            }
            b'F' | b'E' => {
                set_flag(&mut opts, VarFlags::FLOAT, adding);
                opts.has_attr_flags = true;
                if adding {
                    opts.remove_flags |= VarFlags::INTEGER;
                    opts.float_fixed = Some(c == b'F');
                }
                if let Some(p) = fp.take_opt_num(0, 63)
                    && adding
                {
                    opts.float_prec = Some(p as u8);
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
            b'P' if cmd_name == "local"
                && state.session.modules.is_loaded(b"zsh/param/private") =>
            {
                set_flag(&mut opts, VarFlags::PRIVATE, adding);
                opts.has_attr_flags = true;
            }
            b'T' if opts.functions => opts.func_trace_local = Some(adding),
            b'T' if adding => opts.tied = true,
            b'T' => opts.untie_error = true,
            b'n' if cmd_name == "export" && state.core.options.dialect == DialectId::Bash => {
                opts.unexport = adding;
                if adding {
                    opts.add_flags.remove(VarFlags::EXPORT);
                    opts.remove_flags |= VarFlags::EXPORT;
                }
            }
            b'n' if cmd_name == "readonly" && state.core.options.dialect == DialectId::Bash => {}
            b'n' if state.core.options.dialect == DialectId::Bash => {
                opts.nameref = adding;
                opts.remove_nameref = !adding;
            }
            b'p' => {
                opts.print_mode = adding;
                if adding && let Some(n) = fp.take_opt_num(1, 1) {
                    opts.print_one_per_line = n == 1;
                }
            }
            b'f' if cmd_name != "export" => {
                opts.functions = true;
                if !adding {
                    opts.functions_names_only = true;
                }
            }
            b'f' => {
                opts.functions = true;
                if !adding {
                    opts.unexport = true;
                }
            }
            b'I' if state.core.options.dialect == DialectId::Bash => opts.inherit = adding,
            b'm' => {
                opts.pattern_mode = true;
                if !adding {
                    opts.pattern_plus = true;
                }
            }
            b't' if opts.functions => opts.func_trace = Some(adding),
            b'W' if opts.functions => opts.func_warn_nested = Some(adding),
            b'z' if opts.functions => opts.func_autoload_zsh = Some(adding),
            b'k' if opts.functions => opts.func_autoload_ksh = Some(adding),
            b't' => {
                set_flag(&mut opts, VarFlags::TAGGED, adding);
                opts.has_attr_flags = true;
            }
            b'L' | b'R' | b'Z' => {
                let flag = match c {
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
                if let Some(w) = fp.take_opt_num(0, 65535)
                    && adding
                {
                    opts.justify_width = Some(w as u16);
                }
            }
            _ => return Ok(fp.bad_option(state, world, cmd_name, c)),
        }
    }

    let rest = fp.rest();
    let local_dash_filtered: Vec<SmallBytes>;
    let rest = if cmd_name == "local"
        && state.core.options.dialect == DialectId::Bash
        && rest.iter().any(|a| a.as_bytes() == b"-")
    {
        if !state.enable_bash_local_options() {
            write_builtin_stderr(state, world, cmd_name, "can only be used in a function");
            return Ok(ExitStatus::FAILURE);
        }
        local_dash_filtered = rest
            .iter()
            .filter(|a| a.as_bytes() != b"-")
            .cloned()
            .collect();
        if local_dash_filtered.is_empty() {
            return Ok(ExitStatus::SUCCESS);
        }
        local_dash_filtered.as_slice()
    } else {
        rest
    };
    if opts.functions {
        if state.core.options.dialect == DialectId::Bash
            && let Some((adding, bad_c)) = var_only_flag
        {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{}{}: invalid option",
                    if adding { '-' } else { '+' },
                    bad_c as char
                ),
            );
            return Ok(ExitStatus::MISUSE);
        }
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
        let func_autoload = opts.add_flags.contains(VarFlags::UPPERCASE)
            || opts.add_flags.contains(VarFlags::UNIQUE);
        if func_autoload && !rest.is_empty() && !opts.functions_names_only && !opts.pattern_mode {
            let spec = osh_state::AutoloadSpec {
                unaliased: opts.add_flags.contains(VarFlags::UNIQUE),
                zsh_style: opts.func_autoload_zsh.unwrap_or(false),
                ksh_style: opts.func_autoload_ksh.unwrap_or(false),
                ..osh_state::AutoloadSpec::default()
            };
            for name in rest {
                let sym = state.intern(name.as_bytes());
                state.session.autoloads.register(sym, spec.clone());
            }
            return Ok(ExitStatus::SUCCESS);
        }
        if cmd_name == "export" {
            return export_bash_functions(rest, opts.unexport, opts.print_mode, state, world);
        }
        if state.core.options.dialect != DialectId::Zsh {
            return list_bash_functions(cmd_name, rest, &opts, state, world);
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
        write_builtin_stderr(state, world, cmd_name, "use unset to remove tied variables");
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
    if state.core.options.dialect == DialectId::Bash {
        if rest.is_empty() {
            let selection = Selection::from_options(cmd_name, &opts, state);
            return if selection.is_everything() && !opts.print_mode {
                list_assignments(state, world)
            } else {
                list_declarations(&selection, state, world)
            };
        }
        if opts.print_mode && !matches!(cmd_name, "export" | "readonly") {
            return print_declarations(cmd_name, rest, state, world);
        }
    }
    if rest.is_empty() {
        if cmd_name == "export" || cmd_name == "readonly" {
            let posix = state.core.options.get(osh_core::OptId::PosixBuiltins);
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
    if opts.print_mode && state.core.options.dialect == DialectId::Zsh {
        if (cmd_name == "export" || cmd_name == "readonly")
            && state.core.options.get(osh_core::OptId::PosixBuiltins)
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
                cmd_name,
                one_per_line: opts.print_one_per_line,
            },
        );
    }

    if opts.add_flags.contains(VarFlags::PRIVATE)
        && !opts.pattern_plus
        && !crate::private::validate_private_operands(
            "private",
            rest,
            opts.add_flags.contains(VarFlags::HIDE_SPECIAL),
            state,
            world,
        )
    {
        return Ok(ExitStatus::FAILURE);
    }

    apply_typeset_args(cmd_name, rest, &opts, make_local, state, world, host)
}

fn resolve_is_global(cmd_name: &str, opts: &TypesetOpts, state: &ShellState) -> bool {
    match opts.global_flag {
        Some(g) => g,
        None => {
            !opts.force_local
                && (cmd_name == "export"
                    || (state.core.options.dialect == DialectId::Bash && cmd_name == "readonly")
                    || (opts.add_flags.contains(VarFlags::EXPORT)
                        && state.core.options.dialect != DialectId::Bash
                        && state.core.options.get(osh_core::OptId::GlobalExport))
                    || (cmd_name == "readonly"
                        && state.core.options.get(osh_core::OptId::PosixBuiltins)))
        }
    }
}

/// Applies the Bash options `-l`, `-u` and `-c`. They exclude each other, and two of them in one
/// command turn all of them off.
fn set_case_flag(opts: &mut TypesetOpts, letter: u8, adding: bool) {
    let flag = match letter {
        b'l' => VarFlags::LOWERCASE,
        b'u' => VarFlags::UPPERCASE,
        _ => CaseMap::CAPITAL_FLAGS,
    };
    if !adding {
        set_flag(opts, flag, false);
    } else if opts.add_flags.intersects(CaseMap::CAPITAL_FLAGS) {
        set_flag(opts, CaseMap::CAPITAL_FLAGS, false);
    } else {
        set_flag(opts, CaseMap::CAPITAL_FLAGS, false);
        set_flag(opts, flag, true);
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
        .core
        .scopes
        .frames
        .iter()
        .skip(GLOBAL_FRAME_IDX + 1)
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }))
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::MockWorld;
    use osh_vm::NoopEvalHost;

    use super::builtin_typeset;

    #[test]
    fn typeset_fu_registers_autoload_entry() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;

        let st = builtin_typeset(
            &[SmallBytes::from("-fu"), SmallBytes::from("functst")],
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("typeset -fu should succeed");
        assert_eq!(st, ExitStatus::SUCCESS);
        let sym = state.core.interner.lookup(b"functst").expect("interned");
        assert!(state.session.autoloads.get(sym).is_some());
    }
}

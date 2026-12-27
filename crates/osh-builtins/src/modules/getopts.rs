//! POSIX/Zsh `getopts` builtin.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::usage::report_usage;
use crate::util::{
    get_var_scalar, is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr,
    write_shell_stderr,
};

const END_OF_WORD_OFF: usize = usize::MAX;

/// `getopts optstring name [args...]`
pub(crate) fn builtin_getopts<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let args = if state.core.options.dialect == DialectId::Bash {
        let mut fp = FlagParser::new(args);
        if let Some((_, c)) = fp.next_flag() {
            return Ok(fp.bad_option(state, world, "getopts", c));
        }
        fp.rest()
    } else {
        args
    };
    if args.len() < 2 {
        if state.core.options.dialect == DialectId::Zsh {
            write_builtin_stderr(state, world, "getopts", "not enough arguments");
            return Ok(ExitStatus::FAILURE);
        }
        return Ok(report_usage("getopts", state, world));
    }
    let optstring = args[0].as_bytes();
    let var_name = args[1].as_bytes();

    let (silent, spec_bytes) = if let Some(rest) = optstring.strip_prefix(b":") {
        (true, rest)
    } else {
        (false, optstring)
    };

    let input_args: Vec<SmallBytes> = if args.len() > 2 {
        args[2..].to_vec()
    } else {
        state.core.scopes.positional_params().to_vec()
    };

    let mut optind: usize = get_var_scalar(state, b"OPTIND")
        .and_then(|s| parse_int_arg(s.as_bytes()))
        .filter(|&n| n >= 1)
        .map_or(1, |n| n as usize);

    let posix_builtins = state.core.options.dialect.caps().posix_bash_compat
        || state.core.options.get(osh_core::OptId::PosixBuiltins);
    let opterr_enabled = get_var_scalar(state, b"OPTERR").is_none_or(|s| s.as_bytes() != b"0");
    let policy = state.core.options;
    let optind_sym = state.intern_str("OPTIND");
    let optarg_sym = state.intern_str("OPTARG");
    let mut char_off = read_getopts_offset(state, optind_sym, optind);
    if char_off == END_OF_WORD_OFF {
        optind += 1;
        char_off = 0;
    }

    let Some(cur_arg) = input_args.get(optind - 1) else {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind_sym, optind, 0);
        if let Some(st) = store_getopts_var(state, world, var_name, SmallBytes::from("?"), &policy)?
        {
            return Ok(st);
        }
        let _ = state.core.scopes.unset_var(optarg_sym);
        return Ok(ExitStatus::FAILURE);
    };

    let arg_b = cur_arg.as_bytes();
    if arg_b == b"--" {
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, optind_sym, next_ind, 0);
        if let Some(st) = store_getopts_var(state, world, var_name, SmallBytes::from("?"), &policy)?
        {
            return Ok(st);
        }
        unset_getopts_optarg(state, optarg_sym);
        return Ok(ExitStatus::FAILURE);
    }

    let allow_plus = state.core.options.dialect == DialectId::Zsh;
    let is_opt_word = arg_b.len() >= 2 && (arg_b[0] == b'-' || (allow_plus && arg_b[0] == b'+'));
    if !is_opt_word {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind_sym, optind, 0);
        if let Some(st) = store_getopts_var(state, world, var_name, SmallBytes::from("?"), &policy)?
        {
            return Ok(st);
        }
        unset_getopts_optarg(state, optarg_sym);
        return Ok(ExitStatus::FAILURE);
    }

    let prefix = arg_b[0];
    let pos = if char_off == 0 { 1 } else { char_off };
    let opt_char = arg_b[pos];
    let opt_val_bytes = format_opt_token(prefix, opt_char);
    let spec_pos = spec_bytes.iter().position(|&b| b == opt_char && b != b':');

    let Some(sp) = spec_pos else {
        advance_getopts_cursor(state, optind, pos, arg_b.len(), posix_builtins)?;
        if !silent {
            unset_getopts_optarg(state, optarg_sym);
            if state.core.options.dialect == DialectId::Zsh {
                write_shell_stderr(
                    state,
                    world,
                    &format!("bad option: {}{}", prefix as char, opt_char as char),
                );
            } else if opterr_enabled {
                let msg = format!(
                    "{}: illegal option -- {}\n",
                    String::from_utf8_lossy(state.core.arg0.as_bytes()),
                    opt_char as char
                );
                let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            }
        }
        if let Some(st) = store_getopts_var(state, world, var_name, SmallBytes::from("?"), &policy)?
        {
            return Ok(st);
        }
        if silent {
            set_getopts_optarg(state, world, optarg_sym, opt_val_bytes, &policy)?;
        }
        return Ok(ExitStatus::SUCCESS);
    };

    let needs_arg = spec_bytes.get(sp + 1) == Some(&b':');
    if !needs_arg {
        advance_getopts_cursor(state, optind, pos, arg_b.len(), posix_builtins)?;
        if let Some(st) = store_getopts_var(state, world, var_name, opt_val_bytes, &policy)? {
            return Ok(st);
        }
        unset_getopts_optarg(state, optarg_sym);
        return Ok(ExitStatus::SUCCESS);
    }

    if pos + 1 < arg_b.len() {
        let val = SmallBytes::from_slice(&arg_b[pos + 1..]);
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, optind_sym, next_ind, 0);
        if let Some(st) = store_getopts_var(state, world, var_name, opt_val_bytes, &policy)? {
            return Ok(st);
        }
        set_getopts_optarg(state, world, optarg_sym, val, &policy)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if let Some(next_val) = input_args.get(optind) {
        let next_ind = optind + 2;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, optind_sym, next_ind, 0);
        if let Some(st) = store_getopts_var(state, world, var_name, opt_val_bytes, &policy)? {
            return Ok(st);
        }
        set_getopts_optarg(state, world, optarg_sym, next_val.clone(), &policy)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if posix_builtins {
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, optind_sym, next_ind, 0);
    } else {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind_sym, optind, END_OF_WORD_OFF);
    }
    if silent {
        if let Some(st) = store_getopts_var(state, world, var_name, SmallBytes::from(":"), &policy)?
        {
            return Ok(st);
        }
        set_getopts_optarg(state, world, optarg_sym, opt_val_bytes, &policy)?;
    } else {
        if let Some(st) = store_getopts_var(state, world, var_name, SmallBytes::from("?"), &policy)?
        {
            return Ok(st);
        }
        unset_getopts_optarg(state, optarg_sym);
        if state.core.options.dialect == DialectId::Zsh {
            write_shell_stderr(
                state,
                world,
                &format!(
                    "argument expected after {}{} option",
                    prefix as char, opt_char as char
                ),
            );
        } else if opterr_enabled {
            let msg = format!(
                "{}: option requires an argument -- {}\n",
                String::from_utf8_lossy(state.core.arg0.as_bytes()),
                opt_char as char
            );
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn store_getopts_var<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    var_name: &[u8],
    val: SmallBytes,
    policy: &osh_core::ShellOptions,
) -> Result<Option<ExitStatus>, VmError> {
    if !is_valid_ident(var_name) {
        if state.core.options.dialect == DialectId::Zsh {
            write_builtin_stderr(state, world, "getopts", "invalid identifier");
        } else {
            write_builtin_stderr(
                state,
                world,
                "getopts",
                &format!(
                    "`{}': not a valid identifier",
                    String::from_utf8_lossy(var_name)
                ),
            );
        }
        return Ok(Some(ExitStatus::FAILURE));
    }
    let var_sym = state.intern(var_name);
    if state.core.options.dialect == DialectId::Bash
        && let Ok((_, None, true, _)) = state
            .core
            .scopes
            .resolve_nameref_for_declare(var_sym, false, false)
        && !is_valid_ident(val.as_bytes())
    {
        write_builtin_stderr(
            state,
            world,
            "getopts",
            &format!(
                "`{}': not a valid identifier",
                String::from_utf8_lossy(val.as_bytes())
            ),
        );
        return Ok(Some(ExitStatus::FAILURE));
    }
    if let Err(err) =
        state
            .core
            .scopes
            .set_var(var_sym, Value::Scalar(val), AssignScope::Default, policy)
    {
        if state.core.options.dialect == DialectId::Bash {
            write_shell_stderr(state, world, &state.describe_error(&err));
            return Ok(Some(ExitStatus::FAILURE));
        }
        return Err(err.into());
    }
    Ok(None)
}

fn set_getopts_optarg<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    optarg_sym: osh_core::Symbol,
    val: SmallBytes,
    policy: &osh_core::ShellOptions,
) -> Result<(), VmError> {
    if let Err(err) =
        state
            .core
            .scopes
            .set_var(optarg_sym, Value::Scalar(val), AssignScope::Default, policy)
    {
        if state.core.options.dialect == DialectId::Bash {
            write_shell_stderr(state, world, &state.describe_error(&err));
            return Ok(());
        }
        return Err(err.into());
    }
    Ok(())
}

fn unset_getopts_optarg(state: &mut ShellState, optarg_sym: osh_core::Symbol) {
    if state.core.options.dialect == DialectId::Bash {
        for frame in state.core.scopes.frames.iter_mut().rev() {
            if let Some(idx) = frame.find_slot(optarg_sym)
                && let osh_state::ScopeCell::Slot(slot) = &mut frame.slots[idx]
            {
                slot.flags.remove(osh_state::VarFlags::READONLY);
                break;
            }
        }
    }
    let _ = state.core.scopes.unset_var(optarg_sym);
}

fn format_opt_token(prefix: u8, opt_char: u8) -> SmallBytes {
    if prefix == b'+' {
        SmallBytes::from_slice(&[b'+', opt_char])
    } else {
        SmallBytes::from_slice(&[opt_char])
    }
}

fn read_getopts_offset(
    state: &ShellState,
    optind_sym: osh_core::Symbol,
    current_optind: usize,
) -> usize {
    match state.core.scopes.getopts_cursor_for(optind_sym) {
        Some((ind, off)) if ind == current_optind => off,
        _ => 0,
    }
}

fn set_getopts_offset(
    state: &mut ShellState,
    optind_sym: osh_core::Symbol,
    optind: usize,
    off: usize,
) {
    state
        .core
        .scopes
        .set_getopts_cursor_for(optind_sym, Some((optind, off)));
}

fn set_optind(
    state: &mut ShellState,
    optind_sym: osh_core::Symbol,
    val: i64,
) -> Result<(), VmError> {
    let policy = state.core.options;
    state.core.scopes.set_var(
        optind_sym,
        Value::Integer(val),
        AssignScope::Default,
        &policy,
    )?;
    Ok(())
}

fn advance_getopts_cursor(
    state: &mut ShellState,
    optind: usize,
    pos: usize,
    arg_len: usize,
    posix_builtins: bool,
) -> Result<(), VmError> {
    let optind_sym = state.intern_str("OPTIND");
    if pos + 1 < arg_len {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind_sym, optind, pos + 1);
    } else if posix_builtins {
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, optind_sym, next_ind, 0);
    } else {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind_sym, optind, END_OF_WORD_OFF);
    }
    Ok(())
}

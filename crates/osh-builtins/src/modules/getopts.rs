//! POSIX/Zsh `getopts` builtin.

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{get_var_scalar, is_valid_ident, parse_int_arg, write_all_fd, write_stderr};

const GETOPTS_OFF_VAR: &str = "__osh_getopts_off";
const END_OF_WORD_OFF: usize = usize::MAX;

/// `getopts optstring name [args...]`
pub(crate) fn builtin_getopts<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_stderr(world, "getopts", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let optstring = args[0].as_bytes();
    let var_name = args[1].as_bytes();
    if !is_valid_ident(var_name) {
        write_stderr(world, "getopts", "invalid identifier");
        return Ok(ExitStatus::FAILURE);
    }

    let (silent, spec_bytes) = if let Some(rest) = optstring.strip_prefix(b":") {
        (true, rest)
    } else {
        (false, optstring)
    };

    let input_args: Vec<SmallBytes> = if args.len() > 2 {
        args[2..].to_vec()
    } else {
        state.scopes.positional_params().to_vec()
    };

    let mut optind: usize = get_var_scalar(state, b"OPTIND")
        .and_then(|s| parse_int_arg(s.as_bytes()))
        .filter(|&n| n >= 1)
        .map_or(1, |n| n as usize);

    let posix_builtins = state.extra_option("posixbuiltins", false);
    let mut char_off = read_getopts_offset(state, optind);
    if char_off == END_OF_WORD_OFF {
        optind += 1;
        char_off = 0;
    }
    let policy = state.policy.clone();
    let var_sym = state.intern(var_name);
    let optind_sym = state.intern_str("OPTIND");
    let optarg_sym = state.intern_str("OPTARG");

    let Some(cur_arg) = input_args.get(optind - 1) else {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind, 0);
        state.scopes.set_var(
            var_sym,
            Value::Scalar(SmallBytes::from("?")),
            AssignScope::Default,
            &policy,
        )?;
        let _ = state.scopes.unset_var(optarg_sym, state.policy.scope_mode);
        return Ok(ExitStatus::FAILURE);
    };

    let arg_b = cur_arg.as_bytes();
    if arg_b == b"--" {
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, next_ind, 0);
        state.scopes.set_var(
            var_sym,
            Value::Scalar(SmallBytes::from("?")),
            AssignScope::Default,
            &policy,
        )?;
        let _ = state.scopes.unset_var(optarg_sym, state.policy.scope_mode);
        return Ok(ExitStatus::FAILURE);
    }

    let allow_plus = state.policy.dialect == DialectId::Zsh;
    let is_opt_word = arg_b.len() >= 2 && (arg_b[0] == b'-' || (allow_plus && arg_b[0] == b'+'));
    if !is_opt_word {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind, 0);
        state.scopes.set_var(
            var_sym,
            Value::Scalar(SmallBytes::from("?")),
            AssignScope::Default,
            &policy,
        )?;
        let _ = state.scopes.unset_var(optarg_sym, state.policy.scope_mode);
        return Ok(ExitStatus::FAILURE);
    }

    let prefix = arg_b[0];
    let pos = if char_off == 0 { 1 } else { char_off };
    let opt_char = arg_b[pos];
    let opt_val_bytes = format_opt_token(prefix, opt_char);
    let spec_pos = spec_bytes.iter().position(|&b| b == opt_char && b != b':');

    let Some(sp) = spec_pos else {
        advance_getopts_cursor(state, optind, pos, arg_b.len(), posix_builtins)?;
        state.scopes.set_var(
            var_sym,
            Value::Scalar(SmallBytes::from("?")),
            AssignScope::Default,
            &policy,
        )?;
        if silent {
            state.scopes.set_var(
                optarg_sym,
                Value::Scalar(opt_val_bytes),
                AssignScope::Default,
                &policy,
            )?;
        } else {
            let _ = state.scopes.unset_var(optarg_sym, state.policy.scope_mode);
            write_getopts_stderr(
                state,
                world,
                &format!("bad option: {}{}", prefix as char, opt_char as char),
            );
        }
        return Ok(ExitStatus::SUCCESS);
    };

    let needs_arg = spec_bytes.get(sp + 1) == Some(&b':');
    if !needs_arg {
        advance_getopts_cursor(state, optind, pos, arg_b.len(), posix_builtins)?;
        state.scopes.set_var(
            var_sym,
            Value::Scalar(opt_val_bytes),
            AssignScope::Default,
            &policy,
        )?;
        let _ = state.scopes.unset_var(optarg_sym, state.policy.scope_mode);
        return Ok(ExitStatus::SUCCESS);
    }

    if pos + 1 < arg_b.len() {
        let val = SmallBytes::from_slice(&arg_b[pos + 1..]);
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, next_ind, 0);
        state.scopes.set_var(
            var_sym,
            Value::Scalar(opt_val_bytes),
            AssignScope::Default,
            &policy,
        )?;
        state.scopes.set_var(
            optarg_sym,
            Value::Scalar(val),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(ExitStatus::SUCCESS);
    }

    if let Some(next_val) = input_args.get(optind) {
        let next_ind = optind + 2;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, next_ind, 0);
        state.scopes.set_var(
            var_sym,
            Value::Scalar(opt_val_bytes),
            AssignScope::Default,
            &policy,
        )?;
        state.scopes.set_var(
            optarg_sym,
            Value::Scalar(next_val.clone()),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(ExitStatus::SUCCESS);
    }

    if posix_builtins {
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, next_ind, 0);
    } else {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind, END_OF_WORD_OFF);
    }
    if silent {
        state.scopes.set_var(
            var_sym,
            Value::Scalar(SmallBytes::from(":")),
            AssignScope::Default,
            &policy,
        )?;
        state.scopes.set_var(
            optarg_sym,
            Value::Scalar(opt_val_bytes),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        state.scopes.set_var(
            var_sym,
            Value::Scalar(SmallBytes::from("?")),
            AssignScope::Default,
            &policy,
        )?;
        let _ = state.scopes.unset_var(optarg_sym, state.policy.scope_mode);
        write_getopts_stderr(
            state,
            world,
            &format!(
                "argument expected after {}{} option",
                prefix as char, opt_char as char
            ),
        );
    }
    Ok(ExitStatus::SUCCESS)
}

fn format_opt_token(prefix: u8, opt_char: u8) -> SmallBytes {
    if prefix == b'+' {
        SmallBytes::from_slice(&[b'+', opt_char])
    } else {
        SmallBytes::from_slice(&[opt_char])
    }
}

fn write_getopts_stderr<W: OsWorld>(state: &ShellState, world: &mut W, msg: &str) {
    if state.policy.dialect == DialectId::Zsh {
        let func_name = state.scopes.frames.iter().rev().find_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => state.interner.try_resolve(name),
            _ => None,
        });
        let caller =
            func_name.or_else(|| (!state.arg0.is_empty()).then_some(state.arg0.as_bytes()));
        if let Some(name) = caller {
            let mut buf = Vec::with_capacity(name.len() + msg.len() + 16);
            buf.extend_from_slice(name);
            if state.current_lineno > 0 {
                buf.push(b':');
                buf.extend_from_slice(state.current_lineno.to_string().as_bytes());
            }
            buf.extend_from_slice(b": ");
            buf.extend_from_slice(msg.as_bytes());
            buf.push(b'\n');
            let _ = write_all_fd(world, osh_core::Fd::STDERR, &buf);
            return;
        }
    }
    write_stderr(world, "getopts", msg);
}

fn read_getopts_offset(state: &ShellState, current_optind: usize) -> usize {
    let Some(raw) = get_var_scalar(state, GETOPTS_OFF_VAR.as_bytes()) else {
        return 0;
    };
    let Ok(text) = raw.as_str() else {
        return 0;
    };
    let Some((ind_s, off_s)) = text.split_once(':') else {
        return 0;
    };
    if ind_s.parse::<usize>().ok() == Some(current_optind) {
        off_s.parse::<usize>().unwrap_or(0)
    } else {
        0
    }
}

fn set_getopts_offset(state: &mut ShellState, optind: usize, off: usize) {
    let sym = state.intern_str(GETOPTS_OFF_VAR);
    let encoded = SmallBytes::from(format!("{optind}:{off}"));
    if state.policy.dialect == DialectId::Zsh
        && let Some(frame) = state
            .scopes
            .frames
            .iter()
            .rev()
            .find(|f| !matches!(f.kind, ScopeKind::TempEnv))
        && matches!(frame.kind, ScopeKind::Function { .. })
    {
        let _ = state
            .scopes
            .declare_local(sym, Some(Value::Scalar(encoded)), VarFlags::HIDE);
        return;
    }
    let policy = state.policy.clone();
    let _ = state
        .scopes
        .set_var(sym, Value::Scalar(encoded), AssignScope::Global, &policy);
    if let Some(fi) = state.scopes.frames.first_mut()
        && let Some(si) = fi.find_slot(sym)
        && let ScopeCell::Slot(ref mut slot) = fi.slots[si]
    {
        slot.flags |= VarFlags::HIDE;
    }
}

fn set_optind(
    state: &mut ShellState,
    optind_sym: osh_core::Symbol,
    val: i64,
) -> Result<(), VmError> {
    if state.policy.dialect == DialectId::Zsh
        && let Some(frame) = state
            .scopes
            .frames
            .iter()
            .rev()
            .find(|f| !matches!(f.kind, ScopeKind::TempEnv))
        && matches!(frame.kind, ScopeKind::Function { .. })
        && frame.find_slot(optind_sym).is_none()
    {
        state
            .scopes
            .declare_local(optind_sym, Some(Value::Integer(val)), VarFlags::INTEGER)?;
        return Ok(());
    }
    let policy = state.policy.clone();
    state.scopes.set_var(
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
        set_getopts_offset(state, optind, pos + 1);
    } else if posix_builtins {
        let next_ind = optind + 1;
        set_optind(state, optind_sym, next_ind as i64)?;
        set_getopts_offset(state, next_ind, 0);
    } else {
        set_optind(state, optind_sym, optind as i64)?;
        set_getopts_offset(state, optind, END_OF_WORD_OFF);
    }
    Ok(())
}

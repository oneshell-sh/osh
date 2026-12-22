//! `trap`.

use osh_core::{DialectId, ExitStatus, Fd, Signal, SmallBytes};
use osh_state::{ShellState, TrapAction, TrapTrigger};
use osh_sys::{OsWorld, SigDisp};
use osh_vm::{EvalHost, VmError};

use crate::bash_trap::builtin_bash_trap;
use crate::signals::{parse_signal, signal_name};
use crate::util::{single_quote_bytes, write_all_fd, write_builtin_stderr};

/// `trap [action] [signal ...]`
pub(crate) fn builtin_trap<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == DialectId::Bash {
        return builtin_bash_trap(args, state, world);
    }
    let list_mode =
        args.is_empty() || (args.len() == 1 && matches!(args[0].as_bytes(), b"-p" | b"--"));
    if list_mode {
        probe_all_startup_signals_ignored(state, world);
        let mut entries: Vec<(TrapTrigger, &TrapAction)> =
            state.core.traps.iter().map(|(&t, a)| (t, a)).collect();
        entries.sort_unstable_by_key(|(t, _)| *t);
        let mut out = Vec::new();
        for (trigger, action) in entries {
            out.extend_from_slice(b"trap -- ");
            match action {
                TrapAction::Default => out.push(b'-'),
                TrapAction::Ignore => out.extend_from_slice(b"''"),
                TrapAction::Run { source, .. } => {
                    out.extend_from_slice(&format_trap_code(source.as_bytes()));
                }
            }
            out.push(b' ');
            out.extend_from_slice(format_trigger(trigger, state.core.options.dialect).as_bytes());
            out.push(b'\n');
        }
        if let Some(ref func_exit) = state.core.func_exit_trap {
            match func_exit {
                osh_state::FuncExitTrap::Cmd { source, .. } => {
                    out.extend_from_slice(b"trap -- ");
                    out.extend_from_slice(&format_trap_code(source.as_bytes()));
                    out.extend_from_slice(b" EXIT\n");
                }
                osh_state::FuncExitTrap::Fn(entry) => {
                    format_trap_fn_body(b"TRAPEXIT", entry, &mut out);
                }
            }
        }
        for &sym in &state.core.active_trap_fns {
            if let Some(entry) = state.core.functions.get(sym)
                && let Some(name) = state.core.interner.try_resolve(sym)
            {
                format_trap_fn_body(name, entry, &mut out);
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let args = if args.first().is_some_and(|a| a.as_bytes() == b"--") {
        &args[1..]
    } else {
        args
    };

    if args.len() == 1 && args[0].as_bytes() == b"-" {
        let triggers: Vec<TrapTrigger> = state.core.traps.iter().map(|(&t, _)| t).collect();
        for trigger in triggers {
            if let TrapTrigger::Signal(sig) = trigger {
                let _ = world.set_signal_disposition(sig, SigDisp::Default);
            }
        }
        state.core.traps.clear();
        state.core.func_exit_trap = None;
        let trap_syms = std::mem::take(&mut state.core.active_trap_fns);
        for sym in trap_syms {
            state.functions_mut().remove(sym);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let (action_opt, sig_args): (Option<&[u8]>, &[SmallBytes]) = if args.len() == 1 {
        (None, args)
    } else if args[0].as_bytes() == b"-" {
        (None, &args[1..])
    } else {
        (Some(args[0].as_bytes()), &args[1..])
    };

    let posix_traps = state.core.options.get(osh_core::OptId::PosixTraps);
    let in_fn = state.in_function();

    for sig_arg in sig_args {
        let spec = String::from_utf8_lossy(sig_arg.as_bytes());
        let Some(trigger) = parse_trigger(&spec) else {
            write_builtin_stderr(state, world, "trap", &format!("undefined signal: {spec}"));
            return Ok(ExitStatus::FAILURE);
        };
        if trigger == TrapTrigger::Exit && in_fn && !posix_traps {
            state.core.func_exit_trap = action_opt.map(|code| osh_state::FuncExitTrap::Cmd {
                source: SmallBytes::from_slice(code),
                dialect: state.core.options.dialect,
            });
            continue;
        }
        install_trap(trigger, action_opt, state, world);
    }
    Ok(ExitStatus::SUCCESS)
}

/// Lazily probes whether `sig` was `SIG_IGN` at non-interactive POSIX/Bash startup.
pub(crate) fn probe_startup_signal_ignored<W: OsWorld>(
    sig: osh_core::Signal,
    state: &mut ShellState,
    world: &W,
) {
    if state.core.interactive
        || state.core.options.dialect == DialectId::Zsh
        || state.core.traps.is_startup_probed(sig)
    {
        return;
    }
    // SIGKILL and SIGSTOP cannot be ignored, and Rust `std` ignores SIGPIPE by itself.
    let ignored =
        !matches!(sig, Signal::KILL | Signal::PIPE | Signal::STOP) && world.is_signal_ignored(sig);
    state.core.traps.record_startup_probe(sig, ignored);
}

/// Lazily probes signals `1..=31` when listing traps in non-interactive POSIX/Bash shells.
pub(crate) fn probe_all_startup_signals_ignored<W: OsWorld>(state: &mut ShellState, world: &W) {
    if state.core.interactive || state.core.options.dialect == DialectId::Zsh {
        return;
    }
    for s in 1..=31 {
        probe_startup_signal_ignored(osh_core::Signal(s), state, world);
    }
}

/// Sets the action of `trigger`. `None` goes back to the default one.
pub(crate) fn install_trap<W: OsWorld>(
    trigger: TrapTrigger,
    action: Option<&[u8]>,
    state: &mut ShellState,
    world: &mut W,
) {
    if let TrapTrigger::Signal(sig) = trigger {
        probe_startup_signal_ignored(sig, state, world);
        if !state.core.interactive && state.core.traps.is_startup_ignored(sig) {
            return;
        }
    }
    if let TrapTrigger::Signal(sig) = trigger {
        state.remove_trap_fn(sig);
    } else {
        let trap_fn_name = format!(
            "TRAP{}",
            format_trigger(trigger, state.core.options.dialect)
        );
        if let Some(sym) = state.core.interner.lookup(trap_fn_name.as_bytes()) {
            state.functions_mut().remove(sym);
            state.unrecord_trap_fn(sym);
        }
    }
    let disp = match action {
        None => {
            state.core.traps.remove(trigger);
            SigDisp::Default
        }
        Some(b"") => {
            state.core.traps.set(trigger, TrapAction::Ignore);
            SigDisp::Ignore
        }
        Some(code) => {
            state.core.traps.set(
                trigger,
                TrapAction::Run {
                    source: SmallBytes::from_slice(code),
                    dialect: state.core.options.dialect,
                },
            );
            SigDisp::Catch
        }
    };
    if let TrapTrigger::Signal(sig) = trigger {
        if sig == osh_core::Signal::CHLD && matches!(disp, SigDisp::Catch) {
            let _ = osh_state::reap_completed_bg_jobs(state, world);
        }
        let _ = world.set_signal_disposition(sig, disp);
    }
}

fn format_trap_code(code: &[u8]) -> Vec<u8> {
    let simple = !code.is_empty()
        && code
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'));
    if simple {
        code.to_vec()
    } else {
        single_quote_bytes(code)
    }
}

fn format_trap_fn_body(name: &[u8], entry: &osh_state::FunctionEntry, out: &mut Vec<u8>) {
    out.extend_from_slice(name);
    out.extend_from_slice(b" () {\n");
    if let Some(ref src) = entry.source_text {
        let trimmed = src.trim();
        let inner = trimmed
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(trimmed);
        for line in inner.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let l = l.strip_suffix(';').map(str::trim_end).unwrap_or(l);
            out.push(b'\t');
            out.extend_from_slice(l.as_bytes());
            out.push(b'\n');
        }
    }
    out.extend_from_slice(b"}\n");
}

pub(crate) fn parse_trigger(spec: &str) -> Option<TrapTrigger> {
    let upper = spec.to_ascii_uppercase();
    let stripped = upper.strip_prefix("SIG").unwrap_or(&upper);
    match stripped {
        "EXIT" | "0" => Some(TrapTrigger::Exit),
        "ZERR" => Some(TrapTrigger::Zerr),
        "ERR" => Some(TrapTrigger::Err),
        "DEBUG" => Some(TrapTrigger::Debug),
        "RETURN" => Some(TrapTrigger::Return),
        _ => parse_signal(spec).map(TrapTrigger::Signal),
    }
}

pub(crate) fn format_trigger(trigger: TrapTrigger, dialect: DialectId) -> String {
    match trigger {
        TrapTrigger::Exit => "EXIT".to_owned(),
        TrapTrigger::Err => "ERR".to_owned(),
        TrapTrigger::Zerr => "ZERR".to_owned(),
        TrapTrigger::Debug => "DEBUG".to_owned(),
        TrapTrigger::Return => "RETURN".to_owned(),
        TrapTrigger::Signal(sig) => signal_name(sig, dialect).unwrap_or_else(|| sig.0.to_string()),
    }
}

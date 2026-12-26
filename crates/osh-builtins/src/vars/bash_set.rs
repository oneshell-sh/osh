//! `set` in the Bash dialect.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{Message, ScopeCell, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::flags::FlagParser;
use crate::usage::report_usage;
use crate::util::{write_all_fd, write_builtin_stderr};

fn mark_restricted_readonly(state: &mut ShellState) {
    for name in [b"PATH".as_slice(), b"SHELL", b"ENV", b"BASH_ENV"] {
        let sym = state.intern(name);
        if let Some((fi, si)) = super::apply::find_slot_location(state, sym, false)
            && let ScopeCell::Slot(ref mut slot) = state.core.scopes.frames[fi].slots[si]
        {
            slot.flags |= VarFlags::READONLY;
        } else {
            state.core.scopes.frames[super::apply::GLOBAL_FRAME_IDX].put_slot(VarSlot::new(
                sym,
                None,
                VarFlags::READONLY,
            ));
        }
    }
}

pub(super) fn live_bash_opt_var_value(state: &ShellState, name: &[u8]) -> SmallBytes {
    let joined: String = if name == b"BASHOPTS" {
        state
            .list_bash_shopts()
            .into_iter()
            .filter_map(|(n, on)| on.then_some(n))
            .collect::<Vec<_>>()
            .join(":")
    } else {
        state
            .list_bash_options()
            .filter_map(|(n, on)| on.then_some(n))
            .collect::<Vec<_>>()
            .join(":")
    };
    SmallBytes::from(joined)
}

pub(super) fn refresh_exported_bash_opt_var(state: &mut ShellState, name: &[u8]) {
    let Some(sym) = state.core.interner.lookup(name) else {
        return;
    };
    let Some((fi, si)) = super::apply::find_slot_location(state, sym, false) else {
        return;
    };
    let joined = live_bash_opt_var_value(state, name);
    state.core.scopes.note_export_sym(sym);
    if let ScopeCell::Slot(ref mut slot) = state.core.scopes.frames[fi].slots[si] {
        slot.value = Some(Value::Scalar(joined));
        if slot.flags.contains(VarFlags::EXPORT) {
            state.core.scopes.mark_export_change(fi);
        }
    }
}

fn sync_ignoreeof_var(state: &mut ShellState, on: bool) {
    let sym = state.intern(b"IGNOREEOF");
    if on {
        let policy = state.core.options;
        let _ = state.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from("10")),
            AssignScope::Default,
            &policy,
        );
    } else {
        let _ = state.core.scopes.unset_var_bash(sym, true);
    }
}

/// `set [-letters] [-o option] [--] [arg ...]`
pub(super) fn builtin_bash_set<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut flags = FlagParser::new(args).with_plus();
    let set_positional = loop {
        if flags.take_raw_if(|arg| arg == b"--").is_some() {
            break true;
        }
        if flags.take_raw_if(|arg| arg == b"-").is_some() {
            state.set_bash_option("xtrace", false);
            state.set_bash_option("verbose", false);
            break !flags.rest().is_empty();
        }
        let Some((is_plus, letter)) = flags.next_flag() else {
            break !flags.rest().is_empty();
        };
        let on = !is_plus;
        if letter == b'o' {
            match flags.take_raw_if(|arg| !arg.starts_with(b"-") && !arg.starts_with(b"+")) {
                None => print_options(state, world, on)?,
                Some(name) => {
                    let name = String::from_utf8_lossy(name);
                    super::opts::ensure_tty_probed_for_monitor(state, world, &name);
                    if !state.set_bash_option(&name, on) {
                        let message = format!("{name}: invalid option name");
                        write_builtin_stderr(state, world, "set", &message);
                        state.core.last_status = ExitStatus(2);
                        if !state.core.interactive && state.core.options.posix_mode() {
                            return Err(VmError::Exit(ExitStatus(2)));
                        }
                        return Ok(ExitStatus(2));
                    }
                    if name == "ignoreeof" {
                        sync_ignoreeof_var(state, on);
                    }
                }
            }
        } else if letter == b'r' && on {
            state.set_bash_restricted(true);
            mark_restricted_readonly(state);
        } else if let Some(name) = ShellState::bash_option_for_letter(letter) {
            super::opts::ensure_tty_probed_for_monitor(state, world, name);
            state.set_bash_option(name, on);
        } else {
            let option = format!("{}{}", if on { '-' } else { '+' }, letter as char);
            let message = state.message(Message::BadOption { option: &option });
            write_builtin_stderr(state, world, "set", &message);
            let st = report_usage("set", state, world);
            if !state.core.interactive && state.core.options.posix_mode() {
                state.core.last_status = ExitStatus(2);
                return Err(VmError::Exit(ExitStatus(2)));
            }
            return Ok(st);
        }
    };
    refresh_exported_bash_opt_var(state, b"SHELLOPTS");
    if set_positional {
        state
            .core
            .scopes
            .set_positional_params(flags.rest().to_vec());
    }
    Ok(ExitStatus::SUCCESS)
}

/// Lists the options, with `set +o` as commands that restore them.
fn print_options<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    as_table: bool,
) -> Result<(), VmError> {
    let mut out = String::new();
    for (name, on) in state.list_bash_options() {
        out += &if as_table {
            format!("{name:<15}\t{}\n", if on { "on" } else { "off" })
        } else {
            format!("set {}o {name}\n", if on { '-' } else { '+' })
        };
    }
    write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
    Ok(())
}

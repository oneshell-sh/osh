//! `set` in the Bash dialect.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{Message, ShellState};
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::flags::FlagParser;
use crate::usage::report_usage;
use crate::util::{write_all_fd, write_builtin_stderr};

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
            match flags.take_arg() {
                None => print_options(state, world, on)?,
                Some(name) => {
                    let name = String::from_utf8_lossy(name);
                    super::opts::ensure_tty_probed_for_monitor(state, world, &name);
                    if !state.set_bash_option(&name, on) {
                        let message = format!("{name}: invalid option name");
                        write_builtin_stderr(state, world, "set", &message);
                        return Ok(ExitStatus(2));
                    }
                }
            }
        } else if let Some(name) = ShellState::bash_option_for_letter(letter) {
            super::opts::ensure_tty_probed_for_monitor(state, world, name);
            state.set_bash_option(name, on);
        } else {
            let option = format!("{}{}", if on { '-' } else { '+' }, letter as char);
            let message = state.message(Message::BadOption { option: &option });
            write_builtin_stderr(state, world, "set", &message);
            return Ok(report_usage("set", state, world));
        }
    };
    if set_positional {
        state.scopes.set_positional_params(flags.rest().to_vec());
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

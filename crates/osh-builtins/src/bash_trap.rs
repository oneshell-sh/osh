//! `trap` in the Bash dialect.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::{Message, ShellState, TrapAction, TrapTrigger};
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::flags::FlagParser;
use crate::signals::bash_signal_table;
use crate::trap::{format_trigger, install_trap, parse_trigger};
use crate::util::{single_quote_bytes, write_all_fd, write_builtin_stderr};

const USAGE: &[u8] = b"trap: usage: trap [-Plp] [[action] signal_spec ...]\n";

/// How `trap` shows the traps that are set.
#[derive(Copy, Clone)]
enum Listing {
    Commands,
    ActionsOnly,
}

/// `trap [-Plp] [[action] signal_spec ...]`
pub(crate) fn builtin_bash_trap<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut flags = FlagParser::new(args);
    let mut listing = None;
    while let Some((_, letter)) = flags.next_flag() {
        match letter {
            b'l' => {
                write_all_fd(world, Fd::STDOUT, bash_signal_table().as_bytes())?;
                return Ok(ExitStatus::SUCCESS);
            }
            b'p' => listing = Some(Listing::Commands),
            b'P' => listing = Some(Listing::ActionsOnly),
            _ => {
                let option = format!("-{}", letter as char);
                let message = state.message(Message::BadOption { option: &option });
                write_builtin_stderr(state, world, "trap", &message);
                return usage_error(world);
            }
        }
    }
    let mut specs = flags.rest();
    if let Some(Listing::ActionsOnly) = listing
        && specs.is_empty()
    {
        write_builtin_stderr(state, world, "trap", "-P requires at least one signal name");
        return usage_error(world);
    }
    if specs.is_empty() || listing.is_some() {
        return list_traps(listing.unwrap_or(Listing::Commands), specs, state, world);
    }

    let mut action = None;
    if trigger_of(&specs[0]).is_none() || specs.len() > 1 {
        let (first, rest) = specs.split_first().expect("checked above");
        // A number in front is a signal to reset, as the other operands are.
        let is_number = first.as_bytes().iter().all(u8::is_ascii_digit) && !first.is_empty();
        if !is_number {
            specs = rest;
            action = (first.as_bytes() != b"-").then_some(first.as_bytes());
        }
        if specs.is_empty() || (is_number && rest.is_empty()) {
            return usage_error(world);
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for spec in specs {
        if let Some(trigger) = trigger_of(spec) {
            install_trap(trigger, action, state, world);
        } else {
            report_bad_signal(spec, state, world);
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

fn list_traps<W: OsWorld>(
    listing: Listing,
    specs: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    let mut triggers = Vec::new();
    if specs.is_empty() {
        triggers.extend(state.traps.iter().map(|(&trigger, _)| trigger));
        triggers.sort_unstable_by_key(|trigger| match trigger {
            TrapTrigger::Exit => (0, 0),
            TrapTrigger::Signal(signal) => (1, signal.0),
            TrapTrigger::Debug => (2, 0),
            TrapTrigger::Err | TrapTrigger::Zerr => (3, 0),
            TrapTrigger::Return => (4, 0),
        });
    }
    for spec in specs {
        match trigger_of(spec) {
            Some(trigger) => triggers.push(trigger),
            None => {
                report_bad_signal(spec, state, world);
                status = ExitStatus::FAILURE;
            }
        }
    }
    let mut out = Vec::new();
    for trigger in triggers {
        let source = match state.traps.get(trigger) {
            None | Some(TrapAction::Default) => continue,
            Some(TrapAction::Ignore) => &b""[..],
            Some(TrapAction::Run { source, .. }) => source.as_bytes(),
        };
        match listing {
            Listing::ActionsOnly => out.extend_from_slice(source),
            Listing::Commands => {
                let name = match trigger {
                    TrapTrigger::Signal(_) => {
                        format!("SIG{}", format_trigger(trigger, DialectId::Bash))
                    }
                    _ => format_trigger(trigger, DialectId::Bash),
                };
                out.extend_from_slice(b"trap -- ");
                out.extend_from_slice(&single_quote_bytes(source));
                out.push(b' ');
                out.extend_from_slice(name.as_bytes());
            }
        }
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(status)
}

fn trigger_of(spec: &SmallBytes) -> Option<TrapTrigger> {
    parse_trigger(std::str::from_utf8(spec.as_bytes()).ok()?)
}

fn usage_error<W: OsWorld>(world: &mut W) -> Result<ExitStatus, VmError> {
    write_all_fd(world, Fd::STDERR, USAGE)?;
    Ok(ExitStatus(2))
}

fn report_bad_signal<W: OsWorld>(spec: &SmallBytes, state: &ShellState, world: &mut W) {
    let spec = String::from_utf8_lossy(spec.as_bytes());
    let message = format!("{spec}: invalid signal specification");
    write_builtin_stderr(state, world, "trap", &message);
}

//! The parameters of Bash and `sh` whose value changes on its own.
//!
//! The others are plain variables, which `ShellState::init_bash_params` sets.

use std::hash::{BuildHasher as _, Hasher as _, RandomState};

use osh_core::{DialectId, SmallBytes};
use osh_state::TrapTrigger;
use osh_sys::OsWorld;

use crate::expand::lazy_params::history;
use crate::expand::lazy_tables::{build_alias_assoc, resolve_arg0, sorted_assoc};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

fn scalar(value: impl ToString) -> ParamVal {
    ParamVal::Scalar(SmallBytes::from(value.to_string()))
}

/// Returns the names of the options that are on, as `$BASHOPTS` and `$SHELLOPTS` have them.
fn option_names(options: impl IntoIterator<Item = (&'static str, bool)>) -> ParamVal {
    let mut names: Vec<_> = options
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect();
    names.sort_unstable();
    scalar(names.join(":"))
}

/// An array that does not exist as long as it is empty.
fn array_or_unset(elements: Vec<SmallBytes>) -> ParamVal {
    if elements.is_empty() {
        ParamVal::Unset
    } else {
        ParamVal::Array(elements)
    }
}

/// The numbers of the traps in Bash. Those that are not signals come after the last one.
const fn trap_number(trigger: TrapTrigger) -> i32 {
    match trigger {
        TrapTrigger::Exit => 0,
        TrapTrigger::Signal(signal) => signal.0,
        TrapTrigger::Debug => 65,
        TrapTrigger::Err | TrapTrigger::Zerr => 66,
        TrapTrigger::Return => 67,
    }
}

/// Returns the value of `name`, for which there is no variable.
pub(crate) fn resolve_bash_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
) -> ParamVal {
    if ctx.state.core.options.dialect == DialectId::Bash && ctx.state.is_bash_dynamic_unset(name) {
        return ParamVal::Unset;
    }
    match name {
        b"LINENO" => return scalar(ctx.state.core.current_lineno),
        b"RANDOM" => {
            return scalar(if ctx.state.core.options.dialect == DialectId::Bash {
                ctx.state.core.rng.bash.next_val()
            } else {
                ctx.state.core.rng.next_zsh_random()
            });
        }
        b"SECONDS" => return scalar(ctx.state.elapsed_seconds_f64() as i64),
        _ if ctx.state.core.options.dialect != DialectId::Bash
            || !name.iter().all(is_name_byte) =>
        {
            return ParamVal::Unset;
        }
        _ => {}
    }
    let state = &*ctx.state;
    match name {
        b"BASH_COMMAND" => state
            .core
            .trap_run
            .command_text(&state.core.interner)
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        b"BASH_TRAPSIG" => match state.core.trap_run.innermost() {
            Some(trap) => scalar(trap_number(trap.trigger)),
            None => ParamVal::Unset,
        },
        b"BASHPID" => scalar(ctx.world.pid().0),
        b"BASH_SUBSHELL" => scalar(state.core.subshell_depth),
        b"BASH_ARGV0" => ParamVal::Scalar(resolve_arg0(ctx)),
        b"BASHOPTS" => option_names(state.list_bash_shopts()),
        b"SHELLOPTS" => option_names(state.list_bash_options()),
        b"HISTCMD" => scalar(history::current_event(state)),
        b"EPOCHSECONDS" => scalar(ctx.world.realtime_now().0),
        b"BASH_MONOSECONDS" => scalar(ctx.world.monotonic_now().0),
        b"EPOCHREALTIME" => {
            let (seconds, nanos) = ctx.world.realtime_now();
            scalar(format!("{seconds}.{:06}", nanos / 1000))
        }
        b"SRANDOM" => scalar(RandomState::new().build_hasher().finish() as u32),
        b"GROUPS" => {
            let groups = ctx.world.groups();
            let text = |group: &u32| SmallBytes::from(group.to_string());
            ParamVal::Array(groups.iter().map(text).collect())
        }
        b"DIRSTACK" => {
            let pwd = ctx
                .state
                .core
                .interner
                .lookup(b"PWD")
                .and_then(|sym| ctx.state.core.scopes.get(sym))
                .and_then(|slot| slot.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '));
            let current = pwd.or_else(|| {
                ctx.world
                    .getcwd()
                    .ok()
                    .map(|dir| SmallBytes::from_slice(dir.as_bytes()))
            });
            ParamVal::Array(
                current
                    .into_iter()
                    .chain(state.session.dir_stack.iter().rev().cloned())
                    .collect(),
            )
        }
        b"BASH_ALIASES" => build_alias_assoc(&state.core.interner, &state.core.aliases.normal),
        b"BASH_CMDS" => sorted_assoc(state.core.path_table.iter().filter_map(|(&name, entry)| {
            let name = SmallBytes::from_slice(state.core.interner.try_resolve(name)?);
            Some((name, SmallBytes::from_slice(entry.path.as_bytes())))
        })),
        b"PIPESTATUS" => {
            let statuses = if state.core.pipestatus.is_empty() {
                std::slice::from_ref(&state.core.last_status)
            } else {
                &state.core.pipestatus
            };
            let text = |status: &osh_core::ExitStatus| SmallBytes::from(status.code().to_string());
            ParamVal::Array(statuses.iter().map(text).collect())
        }
        b"FUNCNAME" if state.in_function() => ParamVal::Array(state.bash_calls().names),
        b"BASH_LINENO" => {
            let text = |line: &u32| SmallBytes::from(line.to_string());
            array_or_unset(state.bash_calls().lines.iter().map(text).collect())
        }
        b"BASH_SOURCE" => array_or_unset(state.bash_calls().files),
        b"BASH_ARGV" if state.get_bash_shopt("extdebug") == Some(true) => {
            array_or_unset(state.core.scopes.bash_arg_stack().0)
        }
        b"BASH_ARGC" if state.get_bash_shopt("extdebug") == Some(true) => {
            array_or_unset(state.core.scopes.bash_arg_stack().1)
        }
        _ => ParamVal::Unset,
    }
}

const fn is_name_byte(b: &u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_'
}

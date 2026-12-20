//! `zsh/param/private` module builtin (`private`): declares function-local parameters
//! with Zsh's strict scope/type/tied/special validation rules.
//!
//! Note: full dynamic hiding from nested function calls requires `VarFlags::PRIVATE`
//! and frame-depth lookup filtering in `osh-state/src/scope.rs` (scheduled for Wave 5).

use osh_core::{ExitStatus, SmallBytes};
use osh_state::{ScopeCell, ScopeKind, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, write_builtin_stderr};
use crate::vars;

/// Standard Zsh special and tied parameters that `private` refuses to re-scope without `-h`.
const PROTECTED_SPECIAL_OR_TIED: &[&[u8]] = &[
    b"ARGC",
    b"CDPATH",
    b"CPUTYPE",
    b"EGID",
    b"EPOCHREALTIME",
    b"EPOCHSECONDS",
    b"EUID",
    b"FPATH",
    b"GID",
    b"HISTCMD",
    b"HOST",
    b"IFS",
    b"LINENO",
    b"MACHTYPE",
    b"MAILPATH",
    b"MANPATH",
    b"MODULE_PATH",
    b"OLDPWD",
    b"OPTIND",
    b"OSTYPE",
    b"PATH",
    b"PPID",
    b"PWD",
    b"RANDOM",
    b"SECONDS",
    b"TTY",
    b"UID",
    b"USERNAME",
    b"VENDOR",
    b"ZSH_ARGZERO",
    b"ZSH_NAME",
    b"ZSH_PATCHLEVEL",
    b"ZSH_SUBSHELL",
    b"ZSH_VERSION",
    b"argv",
    b"cdpath",
    b"fpath",
    b"mailpath",
    b"manpath",
    b"module_path",
    b"path",
    b"pipestatus",
    b"status",
];

/// `private [-hAaixFErUluHpm+] [name[=value] ...]`
pub(crate) fn builtin_private<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.modules.load("zsh/param/private");

    let mut hide = false;
    let mut print_mode = false;
    let mut plus_mode = false;
    let mut fp = FlagParser::new(args).with_plus();
    loop {
        if fp.take_raw_if(|b| b == b"+").is_some() {
            plus_mode = true;
            continue;
        }
        let Some((is_plus, c)) = fp.next_flag() else {
            break;
        };
        let adding = !is_plus;
        match c {
            b'h' => hide = adding,
            b'p' => print_mode = adding,
            b'm' if !adding => plus_mode = true,
            b'm' | b'a' | b'A' | b'x' | b'r' | b'U' | b'l' | b'u' | b'H' | b't' => {}
            b'g' => {
                write_builtin_stderr(state, world, "private", "bad option: -g");
                return Ok(ExitStatus::FAILURE);
            }
            b'i' | b'F' | b'E' | b'L' | b'R' | b'Z' => {
                let _ = fp.take_opt_num(0, i64::MAX);
            }
            _ => return Ok(fp.bad_option(state, world, "private", c)),
        }
    }

    let operands = fp.rest();
    if operands.is_empty() || print_mode || plus_mode {
        return vars::builtin_local(args, state, world, host);
    }
    if !validate_private_operands("private", operands, hide, state, world) {
        return Ok(ExitStatus::FAILURE);
    }

    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push(SmallBytes::from("-P"));
    forwarded.extend_from_slice(args);
    vars::builtin_local(&forwarded, state, world, host)
}

/// Validates operands for `private` and `local -P` against Zsh's `zsh/param/private` rules.
pub(crate) fn validate_private_operands<W: OsWorld>(
    cmd_name: &str,
    operands: &[SmallBytes],
    hide: bool,
    state: &ShellState,
    world: &mut W,
) -> bool {
    let in_function = state
        .core
        .scopes
        .frames
        .iter()
        .rev()
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }));

    for op in operands {
        let raw = op.as_bytes();
        let name = split_assign_name(raw);
        if name.contains(&b'[') {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{}: can't create local array elements",
                    String::from_utf8_lossy(name)
                ),
            );
            return false;
        }
        if !is_valid_ident(name) {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "not valid in this context: {}",
                    String::from_utf8_lossy(name)
                ),
            );
            return false;
        }
        if !hide && is_protected_param(state, name) {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "can't change scope of existing param: {}",
                    String::from_utf8_lossy(name)
                ),
            );
            return false;
        }
        if in_function && exists_in_current_local_frame(state, name) {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "can't change scope of existing param: {}",
                    String::from_utf8_lossy(name)
                ),
            );
            return false;
        }
    }
    true
}

fn split_assign_name(raw: &[u8]) -> &[u8] {
    if let Some(eq) = raw.iter().position(|&b| b == b'=') {
        if eq > 0 && raw[eq - 1] == b'+' {
            &raw[..eq - 1]
        } else {
            &raw[..eq]
        }
    } else {
        raw
    }
}

fn is_protected_param(state: &ShellState, name: &[u8]) -> bool {
    if PROTECTED_SPECIAL_OR_TIED.binary_search(&name).is_ok() {
        return true;
    }
    if let Some(sym) = state.core.interner.lookup(name)
        && let Some(slot) = state.core.scopes.get(sym)
        && slot.tied_peer.is_some()
    {
        return true;
    }
    false
}

fn exists_in_current_local_frame(state: &ShellState, name: &[u8]) -> bool {
    let Some(sym) = state.core.interner.lookup(name) else {
        return false;
    };
    let Some(frame) = state.core.scopes.frames.last() else {
        return false;
    };
    if !matches!(frame.kind, ScopeKind::Function { .. }) {
        return false;
    }
    frame.slots.iter().any(
        |cell| matches!(cell, ScopeCell::Slot(slot) if slot.name == sym && slot.value.is_some()),
    )
}

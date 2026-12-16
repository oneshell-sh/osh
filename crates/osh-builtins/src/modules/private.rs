//! `zsh/param/private` module builtin (`private`): declares function-local parameters
//! with Zsh's strict scope/type/tied/special validation rules.
//!
//! Note: full dynamic hiding from nested function calls requires `VarFlags::PRIVATE`
//! and frame-depth lookup filtering in `osh-state/src/scope.rs` (scheduled for Wave 5).

use osh_core::{ExitStatus, SmallBytes};
use osh_state::{ScopeCell, ScopeKind, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, write_stderr};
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
    state.modules.load("zsh/param/private");

    let mut hide = false;
    let mut print_mode = false;
    let mut plus_mode = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"+" {
            plus_mode = true;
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
                b'h' => hide = adding,
                b'p' => print_mode = adding,
                b'm' => {
                    if !adding {
                        plus_mode = true;
                    }
                }
                b'g' => {
                    write_stderr(world, "private", "bad option: -g");
                    return Ok(ExitStatus::FAILURE);
                }
                b'a' | b'A' | b'x' | b'r' | b'U' | b'l' | b'u' | b'H' | b't' => {}
                b'i' | b'F' | b'E' | b'L' | b'R' | b'Z' => {
                    if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                        break;
                    }
                    if args.get(idx + 1).is_some_and(|n| {
                        !n.is_empty() && n.as_bytes().iter().all(u8::is_ascii_digit)
                    }) {
                        consumed_next = true;
                    }
                }
                _ => {
                    write_stderr(
                        world,
                        "private",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let operands = &args[idx..];
    if operands.is_empty() || print_mode || plus_mode {
        return vars::builtin_local(args, state, world, host);
    }

    let in_function = state
        .scopes
        .frames
        .iter()
        .rev()
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }));

    for op in operands {
        let raw = op.as_bytes();
        let name = split_assign_name(raw);
        if name.contains(&b'[') {
            write_stderr(
                world,
                "private",
                &format!(
                    "{}: can't create local array elements",
                    String::from_utf8_lossy(name)
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if !is_valid_ident(name) {
            write_stderr(
                world,
                "private",
                &format!(
                    "not valid in this context: {}",
                    String::from_utf8_lossy(name)
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if !hide && is_protected_param(state, name) {
            write_stderr(
                world,
                "private",
                &format!(
                    "can't change scope of existing param: {}",
                    String::from_utf8_lossy(name)
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if in_function && exists_in_current_local_frame(state, name) {
            write_stderr(
                world,
                "private",
                &format!(
                    "can't change scope of existing param: {}",
                    String::from_utf8_lossy(name)
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }

    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push(SmallBytes::from("-P"));
    forwarded.extend_from_slice(args);
    vars::builtin_local(&forwarded, state, world, host)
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
    if let Some(sym) = state.interner.lookup(name)
        && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        && slot.tied_peer.is_some()
    {
        return true;
    }
    false
}

fn exists_in_current_local_frame(state: &ShellState, name: &[u8]) -> bool {
    let Some(sym) = state.interner.lookup(name) else {
        return false;
    };
    let Some(frame) = state.scopes.frames.last() else {
        return false;
    };
    if !matches!(frame.kind, ScopeKind::Function { .. }) {
        return false;
    }
    frame.slots.iter().any(
        |cell| matches!(cell, ScopeCell::Slot(slot) if slot.name == sym && slot.value.is_some()),
    )
}

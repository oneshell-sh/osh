//! Error messages of the VM.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::{CommandSource, HotOptions, ScopeKind, ShellState};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::redir::write_all_fd;
use crate::vm::unwind::format_vm_err;

/// Formats the Zsh diagnostic prefix, using `$0`/source file + line number for top-level scripts and `-c`.
pub(crate) fn vm_zsh_diag_prefix(state: &ShellState, builtin: Option<&str>) -> Vec<u8> {
    if state.policy.dialect == DialectId::Zsh
        && (state.current_source_file.is_some() || !state.arg0.is_empty())
    {
        let mut top_ctx: Option<&[u8]> = None;
        for frame in state.eval_context.iter().rev() {
            match frame.as_bytes() {
                b"shfunc" | b"file" => return state.diag_prefix(builtin),
                b"eval" if state.hot_opt(HotOptions::EVAL_LINENO) => {
                    return state.diag_prefix(builtin);
                }
                b"toplevel" | b"cmdarg" => {
                    top_ctx = Some(frame.as_bytes());
                    break;
                }
                _ => {}
            }
        }
        let label: &[u8] = state
            .current_source_file
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(SmallBytes::as_bytes)
            .unwrap_or_else(|| {
                let b = state.arg0.as_bytes();
                b.rsplit(|&c| c == b'/').next().unwrap_or(b)
            });
        let include_line = state.current_lineno > 0
            && (state.current_source_file.is_some()
                || (top_ctx != Some(b"toplevel") && label != b"osh"));
        let mut buf = Vec::with_capacity(label.len() + builtin.map_or(0, |b| b.len() + 1) + 16);
        buf.extend_from_slice(label);
        if let Some(b) = builtin {
            buf.push(b':');
            buf.extend_from_slice(b.as_bytes());
        }
        if include_line {
            buf.push(b':');
            buf.extend_from_slice(state.current_lineno.to_string().as_bytes());
        }
        buf.extend_from_slice(b": ");
        return buf;
    }
    state.diag_prefix(builtin)
}

/// Writes `<zsh_diag_prefix><msg>\n` to stderr (best-effort).
pub(crate) fn write_diag_stderr<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    builtin: Option<&str>,
    msg: &[u8],
) {
    let mut buf = vm_zsh_diag_prefix(state, builtin);
    buf.reserve(msg.len() + 1);
    buf.extend_from_slice(msg);
    buf.push(b'\n');
    let _ = write_all_fd(world, Fd::STDERR, &buf);
}

/// Reports an error in the arithmetic of `command`, which then fails without ending the line.
/// Bash puts the name of the command first.
///
/// # Errors
///
/// Returns `err` if it is about something else.
pub fn report_arith_error<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    command: &str,
    err: VmError,
) -> Result<(), VmError> {
    let msg = match err {
        VmError::Arith(msg) if state.policy.dialect == DialectId::Zsh => msg,
        VmError::Arith(msg) => format!("{command}: {msg}"),
        VmError::State(err) => state.describe_error(&err),
        other => return Err(other),
    };
    write_diag_stderr(state, world, None, msg.as_bytes());
    Ok(())
}

/// Captures `(diag_prefix, in_eval)` when a Zsh runtime error unwinds out of a shell function.
pub(crate) fn active_zsh_fn_err_ctx(state: &ShellState) -> Option<(Vec<u8>, bool)> {
    if state.policy.dialect != DialectId::Zsh
        || !state
            .eval_context
            .last()
            .is_some_and(|t| t.as_bytes() == b"shfunc")
    {
        return None;
    }
    let has_fn = state
        .scopes
        .frames
        .iter()
        .rev()
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }));
    if !has_fn {
        return None;
    }
    let in_eval = state.eval_context.iter().any(|t| t.as_bytes() == b"eval");
    Some((state.diag_prefix(None), in_eval))
}

/// Bash and POSIX shells report an error where it happens. It then discards the command that
/// was read last, or ends the shell if a value was missing.
pub(super) fn report_sh_error<W: OsWorld>(
    err: VmError,
    state: &mut ShellState,
    world: &mut W,
) -> VmError {
    let status = match err {
        VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_) => return err,
        VmError::Fatal(_) if state.command_source == CommandSource::Argument => {
            ExitStatus::NOT_FOUND
        }
        _ => ExitStatus::FAILURE,
    };
    let message = format_vm_err(state, &err);
    let _ = write_all_fd(world, Fd::STDERR, &message);
    state.last_status = status;
    if matches!(err, VmError::Fatal(_)) && !state.interactive {
        VmError::Exit(status)
    } else {
        VmError::Aborted(status)
    }
}

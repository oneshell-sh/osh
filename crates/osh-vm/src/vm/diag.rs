//! Error messages of the VM.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::{HereDocBody, HirUnit, ParamOp, RedirId, RedirKind, WordPart};
use osh_state::{CommandSource, OptId, ScopeKind, ShellState};
use osh_sys::{OsWorld, write_all_fd};

use crate::error::VmError;
use crate::vm::ShellVm;
use crate::vm::unwind::format_vm_err;

/// Formats the Zsh diagnostic prefix, using `$0`/source file + line number for top-level scripts and `-c`.
pub(crate) fn vm_zsh_diag_prefix(state: &ShellState, builtin: Option<&str>) -> Vec<u8> {
    if state.core.options.dialect == DialectId::Zsh
        && (state.core.current_source_file.is_some() || !state.core.arg0.is_empty())
    {
        let mut top_ctx: Option<&[u8]> = None;
        for frame in state.core.eval_context.iter().rev() {
            match frame.as_bytes() {
                b"shfunc" | b"file" => return state.diag_prefix(builtin),
                b"eval" if state.core.options.get(OptId::EvalLineno) => {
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
            .core
            .current_source_file
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(SmallBytes::as_bytes)
            .unwrap_or_else(|| {
                let b = state.core.arg0.as_bytes();
                b.rsplit(|&c| c == b'/').next().unwrap_or(b)
            });
        let include_line = state.core.current_lineno > 0
            && (state.core.current_source_file.is_some()
                || (top_ctx != Some(b"toplevel") && label != b"osh"));
        let mut buf = Vec::with_capacity(label.len() + builtin.map_or(0, |b| b.len() + 1) + 16);
        buf.extend_from_slice(label);
        if let Some(b) = builtin {
            buf.push(b':');
            buf.extend_from_slice(b.as_bytes());
        }
        if include_line {
            buf.push(b':');
            buf.extend_from_slice(state.core.current_lineno.to_string().as_bytes());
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
        VmError::Arith(msg)
            if state.core.options.dialect == DialectId::Zsh || command.is_empty() =>
        {
            msg
        }
        VmError::Arith(msg) => format!("{command}: {msg}"),
        VmError::State(err) => state.describe_error(&err),
        other => return Err(other),
    };
    write_diag_stderr(state, world, None, msg.as_bytes());
    Ok(())
}

pub(crate) fn is_subscript_arith_err(expr: &[u8], msg: &str) -> bool {
    if msg.ends_with(": bad array subscript") {
        return true;
    }
    let Some(head) = [
        ": arithmetic syntax error",
        ": division by 0",
        ": exponent less than 0",
        ": value too great for base",
    ]
    .into_iter()
    .find_map(|pat| msg.split_once(pat).map(|(h, _)| h)) else {
        return false;
    };
    if has_unbalanced_close_bracket(head.as_bytes()) {
        return true;
    }
    let expr_t = expr.trim_ascii();
    let head_t = head.as_bytes().trim_ascii();
    expr_t.contains(&b'[')
        && !expr_t.starts_with(b"'")
        && !expr_t.starts_with(b"\"")
        && head_t != expr_t
}

fn has_unbalanced_close_bracket(bytes: &[u8]) -> bool {
    let mut depth = 0i32;
    for &b in bytes {
        match b {
            b'[' => depth += 1,
            b']' => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    false
}

pub(crate) fn write_funcnest_exceeded<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name_s: &str,
    limit: usize,
) {
    if state.core.options.dialect == DialectId::Bash {
        let msg = format!("{name_s}: maximum function nesting level exceeded ({limit})");
        write_diag_stderr(state, world, None, msg.as_bytes());
    } else {
        let msg = if state.core.options.dialect == DialectId::Zsh && state.core.current_lineno > 0 {
            format!(
                "{name_s}:{}: maximum nested function level reached; increase FUNCNEST?\n",
                state.core.current_lineno
            )
        } else {
            format!("{name_s}: maximum nested function level reached; increase FUNCNEST?\n")
        };
        let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
    }
}

pub(crate) fn precheck_bash_compound_decl<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &[u8],
    (is_array, is_assoc, is_global, is_inherit): (bool, bool, bool, bool),
    existing_local: Option<&osh_state::VarSlot>,
    existing_target: Option<&osh_state::VarSlot>,
    name: &SmallBytes,
) -> Option<bool> {
    let var = String::from_utf8_lossy(name.as_bytes());
    let inherit_active = is_inherit || state.get_bash_shopt("localvar_inherit") == Some(true);
    if cmd_name == b"local" && existing_local.is_none() {
        if existing_target.is_some_and(|s| {
            !s.flags.contains(osh_state::VarFlags::LOCAL)
                && s.flags.contains(osh_state::VarFlags::READONLY)
        }) {
            write_diag_stderr(
                state,
                world,
                None,
                format!("{var}: readonly variable").as_bytes(),
            );
            return Some(true);
        }
        if !inherit_active {
            return None;
        }
    }
    let existing = existing_target?;
    if existing.flags.contains(osh_state::VarFlags::READONLY) {
        let inherited_outer = existing_local.is_none() && inherit_active && !is_global;
        let pfx = (((is_array || is_assoc) && cmd_name != b"local") || inherited_outer)
            .then(|| active_bash_fn_name(state))
            .flatten();
        write_diag_stderr(
            state,
            world,
            pfx.as_deref(),
            format!("{var}: readonly variable").as_bytes(),
        );
        return Some(cmd_name == b"local" || inherited_outer);
    }
    let existing_is_assoc = existing.flags.contains(osh_state::VarFlags::ASSOC)
        || matches!(existing.value, Some(osh_state::Value::AssocArray(_)));
    let existing_is_arr = existing.flags.contains(osh_state::VarFlags::ARRAY)
        || matches!(
            existing.value,
            Some(osh_state::Value::DenseArray(_) | osh_state::Value::SparseArray(_))
        );
    let conflict = if is_array && existing_is_assoc {
        Some("cannot convert associative to indexed array")
    } else if is_assoc && existing_is_arr {
        Some("cannot convert indexed to associative array")
    } else {
        None
    };
    if let Some(msg) = conflict {
        let pfx = active_bash_fn_name(state);
        let in_fn = pfx.is_some();
        write_diag_stderr(
            state,
            world,
            pfx.as_deref(),
            format!("{var}: {msg}").as_bytes(),
        );
        return Some(in_fn);
    }
    None
}

fn active_bash_fn_name(state: &ShellState) -> Option<String> {
    state
        .core
        .scopes
        .frames
        .iter()
        .rev()
        .find_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => state
                .core
                .interner
                .try_resolve(name)
                .map(|b| String::from_utf8_lossy(b).into_owned()),
            _ => None,
        })
}

/// Captures `(diag_prefix, in_eval)` when a Zsh runtime error unwinds out of a shell function.
pub(crate) fn active_zsh_fn_err_ctx(state: &ShellState) -> Option<(Vec<u8>, bool)> {
    if state.core.options.dialect != DialectId::Zsh
        || !state
            .core
            .eval_context
            .last()
            .is_some_and(|t| t.as_bytes() == b"shfunc")
    {
        return None;
    }
    let has_fn = state
        .core
        .scopes
        .frames
        .iter()
        .rev()
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }));
    if !has_fn {
        return None;
    }
    let in_eval = state
        .core
        .eval_context
        .iter()
        .any(|t| t.as_bytes() == b"eval");
    Some((state.diag_prefix(None), in_eval))
}

/// Bash and POSIX shells report an error where it happens. It then discards the command that
/// was read last, or ends the shell if a value was missing.
pub(super) fn report_sh_error<W: OsWorld>(
    err: VmError,
    state: &mut ShellState,
    world: &mut W,
) -> VmError {
    let err = match err {
        VmError::Runtime(msg)
            if state.core.options.dialect == DialectId::Bash
                && !state.core.interactive
                && state.core.options.get(osh_core::OptId::BashPosix)
                && (msg.ends_with(": bad substitution") || msg == "bad substitution") =>
        {
            VmError::Fatal(msg)
        }
        other => other,
    };
    let status = match err {
        VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_) => return err,
        VmError::Fatal(_) if state.core.command_source == CommandSource::Argument => {
            ExitStatus::NOT_FOUND
        }
        _ => ExitStatus::FAILURE,
    };
    let message = if state.core.options.dialect != DialectId::Zsh
        && let VmError::Runtime(ref msg) = err
        && msg == "unterminated '$(...)' command substitution"
    {
        let shift = u32::from(state.core.options.dialect == DialectId::Bash) * 2;
        format_deferred_comsub_eof(state, state.core.current_lineno.max(1) + shift)
    } else {
        format_vm_err(state, &err)
    };
    let _ = write_all_fd(world, Fd::STDERR, &message);
    state.core.last_status = status;
    if matches!(err, VmError::Fatal(_)) && !state.core.interactive {
        VmError::Exit(status)
    } else {
        VmError::Aborted(status)
    }
}

pub(crate) fn write_redir_error<W: OsWorld>(
    _vm: &mut ShellVm,
    state: &ShellState,
    world: &mut W,
    unit: &HirUnit,
    redirs: &[RedirId],
    err: &VmError,
) {
    if state.core.options.dialect != DialectId::Zsh
        && let VmError::Runtime(msg) = err
        && msg == "unterminated '$(...)' command substitution"
    {
        let mut line = state.core.current_lineno.max(1);
        for &rid in redirs {
            if let Some((redir, _)) = unit.redir(rid)
                && let RedirKind::HereDoc {
                    body: HereDocBody::Expanded(wid),
                    ..
                } = &redir.kind
                && let Some((word, word_span)) = unit.word(*wid)
                && word.parts.iter().any(|p| {
                    matches!(p, WordPart::Param(param) if matches!(param.op, ParamOp::BadSubst(_)))
                })
            {
                if let Some(l) = unit.file_line_at_offset(word_span.end) {
                    line = state.core.text_line_base + l;
                }
                break;
            }
        }
        let formatted = format_deferred_comsub_eof(state, line);
        let _ = write_all_fd(world, Fd::STDERR, &formatted);
        return;
    }
    write_diag_stderr(state, world, None, err.to_string().as_bytes());
}

pub(crate) fn finish_redir_err<W: OsWorld>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    world: &mut W,
    unit: &HirUnit,
    redirs: &[RedirId],
    err: VmError,
    partial: crate::redir::SavedFdFrame,
) -> Result<(), VmError> {
    if matches!(
        err,
        VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
    ) {
        let _ = partial.restore(state, world);
        return Err(err);
    }
    write_redir_error(vm, state, world, unit, redirs, &err);
    let _ = partial.restore(state, world);
    Ok(())
}

pub(crate) fn handle_bash_argv_expand_err<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    err: VmError,
) -> Result<ExitStatus, VmError> {
    if let VmError::Arith(ref msg) = err
        && msg.ends_with(": not a valid identifier")
        && state.core.options.dialect == DialectId::Bash
        && !state.core.options.get(osh_core::OptId::BashPosix)
    {
        write_diag_stderr(state, world, None, msg.as_bytes());
        state.core.last_status = ExitStatus::FAILURE;
        return Ok(ExitStatus::FAILURE);
    }
    Err(err)
}

fn format_deferred_comsub_eof(state: &ShellState, line: u32) -> Vec<u8> {
    let mut out = state.sh_diag_label().to_vec();
    if state.core.command_source == CommandSource::Argument
        && state.core.current_source_file.is_none()
    {
        out.extend_from_slice(b": -c");
    }
    out.extend_from_slice(b": command substitution");
    if !state.core.interactive {
        out.extend_from_slice(format!(": line {line}").as_bytes());
    }
    out.extend_from_slice(b": unexpected EOF while looking for matching `)'\n");
    out
}

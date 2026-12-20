//! Bash-specific redirection expansion, diagnostics, `varredir_close`, and `COPROC` FD tracking.

use osh_core::{ArrayBase, DialectId, Fd, SmallBytes};
use osh_hir::{AssignScope, HirUnit, RedirKind, WordId};
use osh_state::ShellState;
use osh_sys::{OsWorld, write_all_fd};

use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields_with_glob, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::diag::write_diag_stderr;

/// POSIX `EINVAL` errno constant across Unix targets.
const ERRNO_EINVAL: i32 = 22;

/// Expands a redirection target word. In Bash, expanding to 0 or >1 fields fails with
/// `<raw_word>: ambiguous redirect`, and non-interactive POSIX mode disables globbing.
pub(super) fn expand_redir_word<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
    allow_glob: bool,
    allow_empty_move: bool,
) -> Result<SmallBytes, VmError> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return expand_word_scalar(ctx, unit, word_id);
    }
    let disable_glob = !allow_glob
        || (!ctx.state.interactive && ctx.state.get_bash_option("posix").unwrap_or(false));
    let mode = if disable_glob {
        GlobMode::Disabled
    } else {
        GlobMode::Normal
    };
    let fields = expand_word_fields_with_glob(ctx, unit, word_id, mode)?;
    if allow_empty_move && (fields.is_empty() || (fields.len() == 1 && fields[0].is_empty())) {
        return Ok(SmallBytes::from("-"));
    }
    if fields.len() != 1 {
        let raw = unit.written_text(word_id);
        return Err(VmError::Runtime(format!(
            "{}: ambiguous redirect",
            String::from_utf8_lossy(raw)
        )));
    }
    Ok(fields.into_iter().next().unwrap_or_default())
}

/// Returns the unexpanded redirection word in Bash when non-empty, else `expanded`.
pub(super) fn bash_redir_label<'a>(
    state: &ShellState,
    unit: &'a HirUnit,
    word_id: WordId,
    expanded: &'a [u8],
) -> &'a [u8] {
    if state.policy.dialect == DialectId::Bash {
        let written = unit.written_text(word_id);
        if !written.is_empty() {
            return written;
        }
    }
    expanded
}

/// Formats a bad-FD redirection diagnostic matching Bash (`Bad file descriptor`) or Zsh.
pub(super) fn bad_fd_error(state: &ShellState, label: &[u8]) -> VmError {
    let text = String::from_utf8_lossy(label);
    if state.policy.dialect == DialectId::Bash {
        VmError::Runtime(format!("{text}: Bad file descriptor"))
    } else {
        VmError::Runtime(format!("{text}: bad file descriptor"))
    }
}

/// Updates `COPROC[0]` / `COPROC[1]` to `-1` when a Bash redirection explicitly closes it.
pub(super) fn on_fd_closed(state: &mut ShellState, fd: Fd) {
    if state.policy.dialect != DialectId::Bash {
        return;
    }
    let Some((sym, idx)) = state.jobs.mark_bash_coproc_fd_closed(fd) else {
        return;
    };
    let Some(mut val) = state
        .scopes
        .get(sym, state.policy.scope_mode)
        .and_then(|s| s.value.clone())
    else {
        return;
    };
    if val
        .set_indexed(idx, ArrayBase::ZeroBased, SmallBytes::from("-1"))
        .is_ok()
    {
        let policy = state.policy.clone();
        let _ = state.scopes.set_var(sym, val, AssignScope::Global, &policy);
    }
}

/// Reports Bash's `redirection error: cannot duplicate fd: ...` diagnostic on `EINVAL`
/// (e.g. `ulimit -n 6` with `{v}</dev/null`) and returns the corresponding runtime error.
pub(super) fn map_var_alloc_dup_error<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    kind: &RedirKind,
    err: VmError,
) -> VmError {
    if ctx.state.policy.dialect != DialectId::Bash {
        return err;
    }
    let VmError::Sys(se) = &err else {
        return err;
    };
    if se.errno() != ERRNO_EINVAL {
        return err;
    }
    let reason = se.reason();
    let prog = shell_prog_label(ctx.state);
    let prefix = format!("{prog}: redirection error: cannot duplicate fd: {reason}\n");
    let _ = write_all_fd(ctx.world, Fd::STDERR, prefix.as_bytes());
    let target = match kind {
        RedirKind::File { target, .. }
        | RedirKind::Dup { target, .. }
        | RedirKind::BothOut { target, .. } => {
            expand_word_scalar(ctx, unit, *target).unwrap_or_default()
        }
        _ => SmallBytes::empty(),
    };
    if target.is_empty() {
        VmError::Runtime(reason)
    } else {
        VmError::Runtime(format!(
            "{}: {reason}",
            String::from_utf8_lossy(target.as_bytes())
        ))
    }
}

/// Emits Bash's two-line diagnostic when `{var}>...` fails to assign to a readonly variable.
pub(super) fn report_var_alloc_assign_err<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    var_name: &str,
    err: &osh_state::StateError,
) -> VmError {
    let msg = state.describe_error(err);
    write_diag_stderr(state, world, None, msg.as_bytes());
    if state.policy.dialect == DialectId::Bash {
        VmError::Runtime(format!("{var_name}: cannot assign fd to variable"))
    } else {
        VmError::Runtime(msg)
    }
}

fn shell_prog_label(state: &ShellState) -> String {
    state
        .current_source_file
        .as_ref()
        .filter(|s| !s.is_empty())
        .or_else(|| (!state.arg0.is_empty()).then_some(&state.arg0))
        .map_or_else(
            || "bash".to_owned(),
            |s| String::from_utf8_lossy(s.as_bytes()).into_owned(),
        )
}

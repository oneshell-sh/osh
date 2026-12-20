//! Bash-specific redirection expansion, diagnostics, `varredir_close`, and `COPROC` FD tracking.

use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, ExitStatus, Fd, SmallBytes, Symbol, is_valid_ident};
use osh_hir::{AssignScope, HirUnit, OpenMode, RedirFd, RedirId, RedirKind, Stmt, WordId};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::{OsWorld, write_all_fd};

use crate::arith::coerce_scalar_to_arith;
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

fn split_var_alloc_subscript(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let open = bytes.iter().position(|&b| b == b'[')?;
    let base = &bytes[..open];
    let sub = bytes.strip_suffix(b"]")?.get(open + 1..)?;
    (is_valid_ident(base) && !sub.is_empty()).then_some((base, sub))
}

fn strip_subscript_quotes(sub: &[u8]) -> &[u8] {
    if sub.len() >= 2
        && ((sub.starts_with(b"'") && sub.ends_with(b"'"))
            || (sub.starts_with(b"\"") && sub.ends_with(b"\"")))
    {
        &sub[1..sub.len() - 1]
    } else {
        sub
    }
}

/// Reads `(readonly, scalar_fd_text)` when `{name[subscript]}` or a subscripted nameref
/// targets a Bash array element.
pub(super) fn read_var_alloc_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
) -> Result<Option<(bool, Option<SmallBytes>)>, VmError> {
    let resolved = ctx
        .state
        .interner
        .try_resolve(sym)
        .and_then(split_var_alloc_subscript)
        .map(|(b, s)| (b.to_vec(), s.to_vec()));
    let (base_sym, sub_owned) = match resolved {
        Some((base, sub)) => (ctx.state.intern(&base), sub),
        None => match ctx
            .state
            .scopes
            .resolve_nameref_subscript(sym, ctx.state.policy.scope_mode)
        {
            Ok(Some((base, sub))) => (base, sub.as_bytes().to_vec()),
            Ok(None) => return Ok(None),
            Err(err) => return Err(VmError::State(err)),
        },
    };
    let (readonly, is_assoc) = match ctx.state.scopes.get(base_sym, ctx.state.policy.scope_mode) {
        Some(slot) => (
            slot.flags.contains(VarFlags::READONLY),
            matches!(slot.value.as_ref(), Some(Value::AssocArray(_))),
        ),
        None => (false, false),
    };
    let value = if is_assoc {
        let key = strip_subscript_quotes(&sub_owned);
        ctx.state
            .scopes
            .get(base_sym, ctx.state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(key))
    } else {
        let idx = coerce_scalar_to_arith(ctx, &sub_owned, 0)?.to_int();
        ctx.state
            .scopes
            .get(base_sym, ctx.state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_indexed(idx, ArrayBase::ZeroBased))
    };
    Ok(Some((readonly, value)))
}

fn write_var_alloc_subscript_parts<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    base_sym: Symbol,
    sub_owned: &[u8],
    hi_fd: Fd,
    var_name: &str,
) -> Result<(), VmError> {
    let fd_text = SmallBytes::from(hi_fd.as_raw().to_string());
    let existing = ctx
        .state
        .scopes
        .get(base_sym, ctx.state.policy.scope_mode)
        .and_then(|s| s.value.clone());
    let mut val = existing.unwrap_or_else(|| Value::SparseArray(Box::default()));
    if let Value::AssocArray(map) = &mut val {
        let key = SmallBytes::from_slice(strip_subscript_quotes(sub_owned));
        Arc::make_mut(map).insert(key, fd_text);
    } else {
        let idx = coerce_scalar_to_arith(ctx, sub_owned, 0)?.to_int();
        if let Err(err) = val.set_indexed(idx, ArrayBase::ZeroBased, fd_text) {
            return Err(report_var_alloc_assign_err(
                ctx.state, ctx.world, var_name, &err,
            ));
        }
    }
    let policy = ctx.state.policy.clone();
    ctx.state
        .scopes
        .set_var(base_sym, val, AssignScope::Default, &policy)
        .map_err(|e| report_var_alloc_assign_err(ctx.state, ctx.world, var_name, &e))
}

fn var_alloc_cmd_prefix(unit: &HirUnit, redir_id: Option<RedirId>) -> Option<String> {
    let redir_id = redir_id?;
    for (stmt, _) in &unit.stmts {
        if let Stmt::Simple(cmd) = stmt
            && cmd.redirs.contains(&redir_id)
            && let Some(&first_wid) = cmd.args.first()
        {
            let first = unit.written_text(first_wid);
            if (first == b"builtin" || first == b"command")
                && let Some(&second_wid) = cmd.args.get(1)
                && unit.written_text(second_wid) == b"exec"
            {
                return Some("exec".to_owned());
            }
            if !first.is_empty() {
                return Some(String::from_utf8_lossy(first).into_owned());
            }
        }
    }
    None
}

/// Assigns `hi_fd` to a Bash `{var}` target when it is a literal array element or nameref.
pub(super) fn assign_bash_var_alloc_fd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir_id: Option<RedirId>,
    sym: Symbol,
    hi_fd: Fd,
    var_name: &str,
) -> Option<Result<(), VmError>> {
    if let Some((base_owned, sub_owned)) = ctx
        .state
        .interner
        .try_resolve(sym)
        .and_then(split_var_alloc_subscript)
        .map(|(b, s)| (b.to_vec(), s.to_vec()))
    {
        let base_sym = ctx.state.intern(&base_owned);
        return Some(write_var_alloc_subscript_parts(
            ctx, base_sym, &sub_owned, hi_fd, var_name,
        ));
    }
    let Ok((target_sym, sub_opt, is_empty, _)) = ctx.state.scopes.resolve_nameref_for_declare(
        sym,
        ctx.state.policy.scope_mode,
        false,
        false,
    ) else {
        return None;
    };
    if let Some(sub) = sub_opt {
        return Some(write_var_alloc_subscript_parts(
            ctx,
            target_sym,
            sub.as_bytes(),
            hi_fd,
            var_name,
        ));
    }
    if is_empty {
        if target_sym == sym {
            let fd_str = hi_fd.as_raw().to_string();
            let msg = match var_alloc_cmd_prefix(unit, redir_id) {
                Some(prefix) => format!("{prefix}: `{fd_str}': not a valid identifier"),
                None => format!("`{fd_str}': not a valid identifier"),
            };
            write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        }
        return Some(Err(VmError::Runtime(format!(
            "{var_name}: cannot assign fd to variable"
        ))));
    }
    None
}

/// Evaluates Bash `$(< file)` command substitution using full Bash redirection word expansion
/// (including pathname globbing and POSIX-mode glob suppression).
pub(crate) fn try_exec_bash_read_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    mut body: osh_hir::StmtId,
) -> Result<Option<SmallBytes>, VmError> {
    if ctx.state.policy.dialect != DialectId::Bash {
        return Ok(None);
    }
    let simple = loop {
        match &unit.stmt(body) {
            Some((Stmt::Simple(s), _)) => break s,
            Some((
                Stmt::Pipeline {
                    stages,
                    negated: false,
                    timed: None,
                    ..
                },
                _,
            )) if stages.len() == 1 => body = stages[0],
            _ => return Ok(None),
        }
    };
    if !simple.args.is_empty() || !simple.assigns.is_empty() || simple.redirs.len() != 1 {
        return Ok(None);
    }
    let Some((redir, _)) = unit.redir(simple.redirs[0]) else {
        return Ok(None);
    };
    if !matches!(redir.fd, RedirFd::Default | RedirFd::Explicit(Fd::STDIN))
        || !matches!(
            redir.kind,
            RedirKind::File {
                mode: OpenMode::Read,
                ..
            }
        )
    {
        return Ok(None);
    }
    match crate::redir::open_redir_source_fd(ctx, unit, &redir.kind) {
        Ok(fd) => {
            let mut raw = Vec::new();
            let mut buf = [0u8; 16384];
            loop {
                match ctx.world.read_fd(fd, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
            let _ = ctx.world.close_fd(fd);
            while raw.last() == Some(&b'\n') {
                raw.pop();
            }
            ctx.state.last_status = ExitStatus::SUCCESS;
            Ok(Some(SmallBytes::from(raw)))
        }
        Err(err @ (VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_))) => Err(err),
        Err(err) => {
            write_diag_stderr(ctx.state, ctx.world, None, err.to_string().as_bytes());
            ctx.state.last_status = ExitStatus::FAILURE;
            Ok(Some(SmallBytes::empty()))
        }
    }
}

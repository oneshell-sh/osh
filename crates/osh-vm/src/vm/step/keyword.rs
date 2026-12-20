//! Bash `set -k` (`keyword`) argument extraction and application.

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::{AssignScope, HirUnit, WordId, WordPart};
use osh_state::{ScopeFrame, ScopeKind, Value, VarFlags};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::AssignOutcome;

/// Returns `true` when `wid` starts with an unquoted literal `name=` assignment token.
pub(crate) fn is_bash_keyword_assign(unit: &HirUnit, wid: WordId) -> bool {
    let Some((word, _)) = unit.word(wid) else {
        return false;
    };
    let Some(WordPart::Literal {
        bytes,
        quoted: false,
    }) = word.parts.first()
    else {
        return false;
    };
    let b = bytes.as_bytes();
    let Some(eq) = b.iter().position(|&c| c == b'=') else {
        return false;
    };
    let name = &b[..eq];
    !name.is_empty()
        && !name[0].is_ascii_digit()
        && name.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Applies a keyword `WordId` (`name=value`) either permanently (`env_prefix == false`) or into
/// the top `TempEnv` frame (`env_prefix == true`).
pub(crate) fn apply_keyword_word<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    wid: WordId,
    env_prefix: bool,
) -> Result<bool, VmError> {
    let expanded = expand_word_scalar(ctx, unit, wid)?;
    let b = expanded.as_bytes();
    let Some(eq) = b.iter().position(|&c| c == b'=') else {
        return Ok(true);
    };
    let name = &b[..eq];
    let val = SmallBytes::from_slice(&b[eq + 1..]);
    let sym = ctx.state.intern(name);
    let existing_readonly = ctx
        .state
        .core
        .scopes
        .try_get(sym)
        .ok()
        .flatten()
        .is_some_and(|s| s.flags.contains(VarFlags::READONLY));
    if existing_readonly {
        let name_s = String::from_utf8_lossy(name);
        let msg = ctx
            .state
            .message(osh_state::Message::Readonly { name: &name_s });
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(false);
    }
    let scope = if env_prefix {
        AssignScope::EnvPrefix
    } else {
        AssignScope::Default
    };
    ctx.state
        .core
        .scopes
        .set_var(sym, Value::Scalar(val), scope, &ctx.state.core.options)
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    Ok(true)
}

/// Applies `cmd.assigns` followed by `kw_words` into a new `TempEnv` frame when `env_prefix` is
/// `true`, or permanently when `env_prefix` is `false`.
pub(crate) fn apply_command_and_keyword_assigns<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
    kw_words: &[WordId],
    env_prefix: bool,
) -> Result<bool, VmError> {
    if env_prefix {
        let frame = ctx
            .state
            .core
            .scopes
            .take_recycled_frame(ScopeKind::TempEnv);
        ctx.state.core.scopes.push_frame(frame);
    }
    if !assigns.is_empty()
        && apply_assignments(ctx, unit, assigns, env_prefix)? == AssignOutcome::AbortCommand
    {
        if env_prefix && let Some(f) = ctx.state.core.scopes.pop_frame() {
            ctx.state.core.scopes.recycle_frame(f);
        }
        return Ok(false);
    }
    for &wid in kw_words {
        if !apply_keyword_word(ctx, unit, wid, env_prefix)? {
            if env_prefix && let Some(f) = ctx.state.core.scopes.pop_frame() {
                ctx.state.core.scopes.recycle_frame(f);
            }
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns `true` when Bash prefix assignments on `argv` should persist in the caller scope.
pub(crate) fn bash_assigns_outlive(
    argv: &[SmallBytes],
    dialect: DialectId,
    in_function: bool,
) -> bool {
    if dialect != DialectId::Bash || argv.is_empty() {
        return false;
    }
    let head = argv[0].as_bytes();
    if head == b"export" {
        return true;
    }
    if !matches!(head, b"declare" | b"typeset") {
        return false;
    }
    let mut has_x = false;
    let mut has_g = false;
    for a in argv[1..].iter().take_while(|a| a.as_bytes() != b"--") {
        let b = a.as_bytes();
        if b.starts_with(b"-") {
            has_x |= b[1..].contains(&b'x');
            has_g |= b[1..].contains(&b'g');
        }
    }
    has_x && (!in_function || has_g)
}

pub(crate) fn exec_bash_jobspec<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    spec: &osh_core::SmallBytes,
    saved_redirs: crate::redir::SavedFdFrame,
) -> Result<osh_core::ExitStatus, VmError> {
    let fg_args = [spec.clone()];
    let run_res = ctx
        .builtins
        .run_builtin(b"fg", &fg_args, ctx.state, ctx.world, ctx.host);
    let restore_res = if saved_redirs.is_empty() {
        Ok(())
    } else {
        saved_redirs.restore(ctx.state, ctx.world)
    };
    let status = run_res?;
    restore_res?;
    ctx.state.core.last_status = status;
    Ok(status)
}

/// Outcome of evaluating prefix assignments before a command.
pub(crate) enum PrefixEnv {
    None,
    KeptPushed,
    Detached(Box<ScopeFrame>),
    Aborted,
}

#[inline]
pub(crate) fn pop_temp_env<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    active: bool,
) {
    if active && let Some(frame) = ctx.state.core.scopes.pop_frame() {
        ctx.state.core.scopes.recycle_frame(frame);
    }
}

/// Evaluates prefix assignments. When `keep_pushed` is true (no tracing/reordering hazard),
/// leaves the recycled `TempEnv` frame directly on `ctx.state.scopes` to skip pop+repush.
#[inline(never)]
pub(crate) fn eval_prefix_assigns<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
    outlive_command: bool,
    is_posix_special: bool,
    keep_pushed: bool,
) -> Result<PrefixEnv, VmError> {
    if !outlive_command {
        if keep_pushed && super::special::try_eval_simple_temp_env(ctx, unit, assigns).is_some() {
            return Ok(PrefixEnv::KeptPushed);
        }
        let frame = ctx
            .state
            .core
            .scopes
            .take_recycled_frame(ScopeKind::TempEnv);
        ctx.state.core.scopes.push_frame(frame);
    }
    let outcome = if outlive_command && ctx.state.core.options.dialect == DialectId::Bash {
        let patched: smallvec::SmallVec<[osh_hir::Assignment; 4]> = assigns
            .iter()
            .cloned()
            .map(|mut a| {
                if a.scope == AssignScope::EnvPrefix {
                    a.scope = AssignScope::Export;
                }
                a
            })
            .collect();
        let res = apply_assignments(ctx, unit, &patched, false);
        if is_posix_special && matches!(res, Ok(AssignOutcome::Ok)) {
            propagate_posix_special_out_of_tempenv(ctx.state, &patched);
        }
        res
    } else {
        apply_assignments(ctx, unit, assigns, !outlive_command)
    };
    if !outlive_command && keep_pushed && matches!(outcome, Ok(AssignOutcome::Ok)) {
        return Ok(PrefixEnv::KeptPushed);
    }
    let frame = if outlive_command {
        None
    } else {
        ctx.state.core.scopes.pop_frame()
    };
    match outcome {
        Ok(AssignOutcome::Ok) => {
            Ok(frame.map_or(PrefixEnv::None, |f| PrefixEnv::Detached(Box::new(f))))
        }
        Ok(_) => {
            if let Some(f) = frame {
                ctx.state.core.scopes.recycle_frame(f);
            }
            ctx.state.core.last_status = ExitStatus::FAILURE;
            Ok(PrefixEnv::Aborted)
        }
        Err(VmError::Runtime(msg))
            if !outlive_command && ctx.state.core.options.dialect == DialectId::Bash =>
        {
            if let Some(f) = frame {
                ctx.state.core.scopes.recycle_frame(f);
            }
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            ctx.state.core.last_status = ExitStatus::FAILURE;
            Ok(PrefixEnv::Aborted)
        }
        Err(VmError::State(se))
            if !outlive_command && ctx.state.core.options.dialect == DialectId::Bash =>
        {
            if let Some(f) = frame {
                ctx.state.core.scopes.recycle_frame(f);
            }
            let msg = ctx.state.describe_error(&se);
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            ctx.state.core.last_status = ExitStatus::FAILURE;
            Ok(PrefixEnv::Aborted)
        }
        Err(err) => {
            if let Some(f) = frame {
                ctx.state.core.scopes.recycle_frame(f);
            }
            Err(err)
        }
    }
}

fn propagate_posix_special_out_of_tempenv(
    state: &mut osh_state::ShellState,
    assigns: &[osh_hir::Assignment],
) {
    for assign in assigns {
        let osh_hir::AssignTarget::Var(sym) = assign.target else {
            continue;
        };
        let top_idx = (0..state.core.scopes.frames.len())
            .rev()
            .find(|&i| state.core.scopes.frames[i].find_slot(sym).is_some());
        let Some(top_idx) = top_idx else {
            continue;
        };
        if !matches!(state.core.scopes.frames[top_idx].kind, ScopeKind::TempEnv) {
            continue;
        }
        let cloned_val =
            state.core.scopes.frames[top_idx]
                .find_slot(sym)
                .and_then(|si| match &state.core.scopes.frames[top_idx].slots[si] {
                    osh_state::ScopeCell::Slot(s) => s.value.clone(),
                    _ => None,
                });
        let Some(val) = cloned_val else {
            continue;
        };
        let mut temp_frames: Vec<(usize, ScopeFrame)> = Vec::new();
        for idx in (0..state.core.scopes.frames.len()).rev() {
            if matches!(state.core.scopes.frames[idx].kind, ScopeKind::TempEnv) {
                temp_frames.push((idx, state.core.scopes.frames.remove(idx)));
            }
        }
        let policy = state.core.options;
        let _ = state
            .core
            .scopes
            .set_var(sym, val, AssignScope::Export, &policy);
        for (idx, frame) in temp_frames.into_iter().rev() {
            state.core.scopes.frames.insert(idx, frame);
        }
        state.core.scopes.invalidate_env_cache();
    }
}

//! Bash `set -k` (`keyword`) argument extraction and application.

use osh_core::{DialectId, SmallBytes};
use osh_hir::{AssignScope, HirUnit, WordId, WordPart};
use osh_state::{ScopeKind, Value, VarFlags};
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
        .scopes
        .try_get(sym, ctx.state.policy.scope_mode)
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
        .scopes
        .set_var(sym, Value::Scalar(val), scope, &ctx.state.policy)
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
        let frame = ctx.state.scopes.take_recycled_frame(ScopeKind::TempEnv);
        ctx.state.scopes.push_frame(frame);
    }
    if !assigns.is_empty()
        && apply_assignments(ctx, unit, assigns, env_prefix)? == AssignOutcome::AbortCommand
    {
        if env_prefix && let Some(f) = ctx.state.scopes.pop_frame() {
            ctx.state.scopes.recycle_frame(f);
        }
        return Ok(false);
    }
    for &wid in kw_words {
        if !apply_keyword_word(ctx, unit, wid, env_prefix)? {
            if env_prefix && let Some(f) = ctx.state.scopes.pop_frame() {
                ctx.state.scopes.recycle_frame(f);
            }
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns `true` when Bash prefix assignments on `argv` should persist in the caller scope.
pub(crate) fn bash_assigns_outlive(argv: &[SmallBytes], dialect: DialectId) -> bool {
    if dialect != DialectId::Bash || argv.is_empty() {
        return false;
    }
    let head = argv[0].as_bytes();
    if head == b"export" {
        return true;
    }
    matches!(head, b"declare" | b"typeset")
        && argv[1..]
            .iter()
            .take_while(|a| a.as_bytes() != b"--")
            .any(|a| {
                let b = a.as_bytes();
                b.starts_with(b"-") && b[1..].contains(&b'x')
            })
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
    ctx.state.last_status = status;
    Ok(status)
}

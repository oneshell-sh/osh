//! Execution of Bash 5.3 no-fork command substitutions (`${ ...; }` and `${| ...; }`).

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::{HirUnit, StmtId};
use osh_state::VarFlags;
use osh_sys::OsWorld;

use crate::error::{ControlFlow, VmError};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Clears `errexit` inside a Bash command/function substitution unless `inherit_errexit` or
/// `posix` mode is active, returning the previous flag when cleared so it can be restored.
pub(super) fn save_and_clear_bash_errexit(state: &mut osh_state::ShellState) -> Option<bool> {
    if state.core.options.dialect == DialectId::Bash
        && !state.get_bash_shopt("inherit_errexit").unwrap_or(false)
        && !state.get_bash_option("posix").unwrap_or(false)
    {
        let prev = state.core.options.get(osh_core::OptId::ErrExit);
        if prev {
            let _ = state.set_zsh_option("errexit", false);
        }
        return Some(prev);
    }
    None
}

fn restore_bash_errexit(state: &mut osh_state::ShellState, prev: Option<bool>) {
    if let Some(had) = prev {
        let _ = state.set_zsh_option("errexit", had);
    }
}

/// Runs the body of `${ ...; }`, which Bash treats like a function body with local variables
/// and `return`, capturing stdout in the caller.
pub(super) fn exec_function_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<ExitStatus, VmError> {
    let dialect = ctx.state.core.options.dialect;
    if dialect != DialectId::Bash {
        return ctx.exec_substatement_in_current_shell(unit, body);
    }
    let name = ctx
        .state
        .enclosing_function()
        .unwrap_or_else(|| ctx.state.intern(b"main"));
    let positional = ctx.state.core.scopes.positional_params().to_vec();
    let script_name = ctx.state.core.script_name.clone();
    ctx.state.push_function_frame(name, dialect, positional);
    ctx.state.core.script_name = script_name;
    let saved_errexit = save_and_clear_bash_errexit(ctx.state);
    let result = ctx.exec_substatement_in_current_shell(unit, body);
    restore_bash_errexit(ctx.state, saved_errexit);
    let positional = ctx.state.core.scopes.positional_params().to_vec();
    let _ = ctx.state.pop_function_frame();
    ctx.state.core.scopes.set_positional_params(positional);
    match result {
        Err(VmError::Control(ControlFlow::Return(status))) => Ok(status),
        result => result,
    }
}

/// Runs the body of `${| ...; }`, localizing `$REPLY` without redirecting stdout and returning
/// the raw `$REPLY` value (preserving trailing newlines).
pub(super) fn exec_funsub_reply<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<(SmallBytes, ExitStatus), VmError> {
    let dialect = ctx.state.core.options.dialect;
    let name = ctx
        .state
        .enclosing_function()
        .unwrap_or_else(|| ctx.state.intern(b"main"));
    let positional = ctx.state.core.scopes.positional_params().to_vec();
    let script_name = ctx.state.core.script_name.clone();
    ctx.state.push_function_frame(name, dialect, positional);
    ctx.state.core.script_name = script_name;
    let reply_sym = ctx.state.intern(b"REPLY");
    let _ = ctx
        .state
        .core
        .scopes
        .declare_local(reply_sym, None, VarFlags::empty());
    let saved_errexit = save_and_clear_bash_errexit(ctx.state);
    let result = ctx.exec_substatement_in_current_shell(unit, body);
    restore_bash_errexit(ctx.state, saved_errexit);
    let reply_val = ctx
        .state
        .core
        .scopes
        .get(reply_sym)
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '))
        .unwrap_or_default();
    let positional = ctx.state.core.scopes.positional_params().to_vec();
    let _ = ctx.state.pop_function_frame();
    ctx.state.core.scopes.set_positional_params(positional);
    let status = match result {
        Ok(st) | Err(VmError::Control(ControlFlow::Return(st))) => st,
        Err(err) => return Err(err),
    };
    Ok((reply_val, status))
}

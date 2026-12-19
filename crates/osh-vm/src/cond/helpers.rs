//! Auxiliary helpers for `[[ ... ]]` conditional evaluation (`-R` and module conditions).

use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// `-R name`: whether `name` is a Bash nameref.
#[must_use]
pub fn is_nameref(state: &ShellState, raw: &[u8]) -> bool {
    if raw.is_empty() {
        return false;
    }
    let Some(sym) = state.interner.lookup(raw) else {
        return false;
    };
    state
        .scopes
        .lookup_nameref_direct(sym, state.policy.scope_mode)
        .is_some()
}

pub(super) fn pcre_cond_enabled<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Result<bool, VmError> {
    infix_cond_enabled(ctx, b"zsh/pcre", b"pcre-match")
}

pub(super) fn example_infix_ex_enabled<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Result<bool, VmError> {
    infix_cond_enabled(ctx, b"zsh/example", b"ex")
}

fn infix_cond_enabled<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    module: &[u8],
    cond_name: &[u8],
) -> Result<bool, VmError> {
    if !ctx.state.modules.is_loaded(module) {
        match crate::vm::mod_autoload::try_autoload_module_feature(
            ctx,
            osh_state::zsh_ext::ModuleFeatureKind::InfixCond,
            cond_name,
        )? {
            crate::vm::mod_autoload::ModAutoloadOutcome::Loaded => {}
            crate::vm::mod_autoload::ModAutoloadOutcome::Failed => {
                return Err(VmError::Control(crate::error::ControlFlow::Return(
                    osh_core::ExitStatus(2),
                )));
            }
            crate::vm::mod_autoload::ModAutoloadOutcome::NotRegistered => return Ok(false),
        }
    }
    Ok(ctx
        .state
        .modules
        .features
        .enabled_features(module)
        .is_none_or(|feats| {
            feats.iter().any(|f| {
                f.kind == osh_state::zsh_ext::ModuleFeatureKind::InfixCond
                    && f.name.as_bytes() == cond_name
            })
        }))
}

//! Assignment by builtins that take the variable as an argument (`read`, `printf -v`).

use osh_core::{DialectId, SmallBytes, split_subscript};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{eval_arith_int_arg, is_valid_ident, write_builtin_stderr, write_shell_stderr};

/// Returns `true` if `target` is `name` or `name[subscript]`, and reports it otherwise.
pub(crate) fn check_target<W: OsWorld>(
    cmd: &str,
    target: &[u8],
    state: &ShellState,
    world: &mut W,
) -> bool {
    let name = split_subscript(target).map_or(target, |(name, _)| name);
    if is_valid_ident(name) {
        return true;
    }
    let text = String::from_utf8_lossy(target);
    if state.policy.dialect == DialectId::Zsh {
        write_shell_stderr(state, world, &format!("not an identifier: {text}"));
    } else {
        write_builtin_stderr(
            state,
            world,
            cmd,
            &format!("`{text}': not a valid identifier"),
        );
    }
    false
}

/// Assigns a string to a target accepted by [`check_target`].
pub(crate) fn assign_target<W: OsWorld>(
    target: &[u8],
    text: SmallBytes,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    let policy = state.policy.clone();
    let Some((name, subscript)) = split_subscript(target) else {
        let sym = state.intern(target);
        state
            .scopes
            .set_var(sym, Value::Scalar(text), AssignScope::Default, &policy)?;
        return Ok(());
    };
    let sym = state.intern(name);
    let (value, flags) = state
        .scopes
        .get(sym, policy.scope_mode)
        .map_or((None, VarFlags::empty()), |slot| {
            (slot.value.clone(), slot.flags)
        });
    let mut container = value.unwrap_or_else(|| {
        if flags.contains(VarFlags::ASSOC) {
            Value::AssocArray(Box::default())
        } else {
            Value::indexed(Vec::new(), policy.sparse_arrays)
        }
    });
    if matches!(container, Value::AssocArray(_)) {
        container.set_assoc(SmallBytes::from_slice(subscript), text);
    } else {
        let Some(index) = eval_arith_int_arg(subscript, state, world, host)? else {
            return Err(VmError::Runtime(format!(
                "bad math expression: {}",
                String::from_utf8_lossy(subscript)
            )));
        };
        container.set_indexed(index, policy.array_base, text)?;
    }
    state
        .scopes
        .set_var(sym, container, AssignScope::Default, &policy)?;
    Ok(())
}

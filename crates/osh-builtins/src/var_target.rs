//! Assignment by builtins that take the variable as an argument (`read`, `printf -v`).

use osh_core::{DialectId, SmallBytes, split_subscript};
use osh_hir::AssignScope;
use osh_state::{ShellState, StateError, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{BuiltinServices, EvalHost, VmError};
use std::sync::Arc;

use crate::util::{eval_arith_int_arg, is_valid_ident, write_builtin_stderr, write_shell_stderr};

fn split_target(target: &[u8], dialect: DialectId) -> Option<(&[u8], &[u8])> {
    if dialect == DialectId::Bash {
        let open = target.iter().position(|&b| b == b'[')?;
        if target.ends_with(b"]") && is_valid_ident(&target[..open]) {
            return Some((&target[..open], &target[open + 1..target.len() - 1]));
        }
        return None;
    }
    split_subscript(target)
}

/// Returns `true` if `target` is `name` or `name[subscript]`, and reports it otherwise.
pub(crate) fn check_target<W: OsWorld>(
    cmd: &str,
    target: &[u8],
    state: &ShellState,
    world: &mut W,
) -> bool {
    let name = split_target(target, state.core.options.dialect).map_or(target, |(name, _)| name);
    if is_valid_ident(name) {
        return true;
    }
    let text = String::from_utf8_lossy(target);
    if state.core.options.dialect == DialectId::Zsh {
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

/// Assigns a string to a target accepted by [`check_target`]. Returns `false` if the array has no
/// such element, and reports it.
pub(crate) fn assign_target<W: OsWorld>(
    target: &[u8],
    text: SmallBytes,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    let policy = state.core.options;
    let Some((name, subscript)) = split_target(target, policy.dialect) else {
        let sym = state.intern(target);
        BuiltinServices::store_text(sym, text, state, world, host)?;
        return Ok(true);
    };
    let sym = state.intern(name);
    let text = BuiltinServices::element_text(sym, text, state, world, host)?;
    let (value, flags) = state
        .core
        .scopes
        .get(sym)
        .map_or((None, VarFlags::empty()), |slot| {
            (slot.value.clone(), slot.flags)
        });
    let mut container = value.unwrap_or_else(|| {
        if flags.contains(VarFlags::ASSOC) {
            Value::AssocArray(Arc::default())
        } else {
            Value::indexed(Vec::new(), policy.sparse_arrays())
        }
    });
    if matches!(container, Value::AssocArray(_)) {
        container.set_assoc(SmallBytes::from_slice(subscript), text);
    } else {
        if state.core.options.dialect == DialectId::Bash && matches!(subscript, b"@" | b"*") {
            return report_bad_element(StateError::BadSubscript, name, subscript, state, world);
        }
        let index = eval_arith_int_arg(subscript, state, world, host)?;
        if let Err(err) = container.set_indexed(index, policy.array_base(), text) {
            return report_bad_element(err, name, subscript, state, world);
        }
    }
    state
        .core
        .scopes
        .set_var(sym, container, AssignScope::Default, &policy)?;
    Ok(true)
}

/// Reports a subscript that lies before the first element and returns `false`.
pub(crate) fn report_bad_element<W: OsWorld>(
    err: StateError,
    name: &[u8],
    subscript: &[u8],
    state: &ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    match name_element(err, name, subscript) {
        VmError::Runtime(message) => {
            write_shell_stderr(state, world, &message);
            Ok(false)
        }
        err => Err(err),
    }
}

fn name_element(err: StateError, name: &[u8], subscript: &[u8]) -> VmError {
    match err {
        StateError::BadSubscript => VmError::Runtime(format!(
            "{}[{}]: {err}",
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(subscript),
        )),
        err => VmError::State(err),
    }
}

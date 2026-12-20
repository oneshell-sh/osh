//! `typeset name[subscript]=value`.

use osh_core::{ArrayBase, DialectId, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{Message, ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, StoreAttr, VmError};
use std::sync::Arc;

use super::apply::{TypesetOpts, find_slot_location, report_var_state_err};
use crate::util::{eval_arith_int_arg, write_builtin_stderr, write_shell_stderr};
use crate::var_target::report_bad_element;

#[expect(
    clippy::too_many_arguments,
    reason = "typeset subscript assignment carries flags, key/value slices, scope, and eval host"
)]
pub(super) fn apply_typeset_subscript<W: OsWorld>(
    cmd_name: &str,
    base: &[u8],
    key: &[u8],
    val: &[u8],
    append: bool,
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    let base_idx = state.policy.array_base;
    let existing_loc = state
        .interner
        .lookup(base)
        .and_then(|sym| find_slot_location(state, sym, make_local));

    let old_flags = existing_loc.map_or(VarFlags::empty(), |(fi, si)| {
        match &state.scopes.frames[fi].slots[si] {
            ScopeCell::Slot(slot) => slot.flags,
            _ => VarFlags::empty(),
        }
    });
    let attr = StoreAttr::of_elements(opts.applied_to(old_flags), state.policy.dialect);
    let val = attr.element(SmallBytes::from_slice(val), |raw| {
        host.eval_arith(state, world, raw)
    })?;
    let Some((fi, si)) = existing_loc else {
        if make_local {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{}[{}]: can't create local array elements",
                    String::from_utf8_lossy(base),
                    String::from_utf8_lossy(key)
                ),
            );
            return Ok(false);
        }
        let sym = state.intern(base);
        let new_val = if opts.assoc {
            let mut map = rustc_hash::FxHashMap::default();
            map.insert(SmallBytes::from_slice(key), val);
            Value::AssocArray(Arc::new(map))
        } else {
            let n = eval_arith_int_arg(key, state, world, host)?;
            let mut arr = if state.policy.dialect == DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            };
            if let Err(err) = arr.set_indexed(n, base_idx, val) {
                return report_bad_element(err, base, key, state, world);
            }
            arr
        };
        let policy = state.policy.clone();
        if let Err(err) = state
            .scopes
            .set_var(sym, new_val, AssignScope::Global, &policy)
        {
            report_var_state_err(state, world, cmd_name, &err);
            return Ok(false);
        }
        return Ok(true);
    };

    let (is_readonly, kind) = match &state.scopes.frames[fi].slots[si] {
        ScopeCell::Slot(slot) => (
            slot.flags.contains(VarFlags::READONLY),
            match slot.value.as_ref() {
                Some(Value::AssocArray(_)) => 0u8,
                Some(Value::DenseArray(_) | Value::SparseArray(_)) => 1u8,
                Some(Value::Scalar(_)) => 2u8,
                Some(_) if state.policy.dialect == DialectId::Bash => 2u8,
                None if opts.assoc || slot.flags.contains(VarFlags::ASSOC) => 0u8,
                None => 1u8,
                _ => 3u8,
            },
        ),
        _ => return Ok(true),
    };
    if is_readonly {
        write_shell_stderr(
            state,
            world,
            &state.message(Message::Readonly {
                name: &String::from_utf8_lossy(base),
            }),
        );
        return Ok(false);
    }
    let parsed_idx = if kind == 1 || kind == 2 {
        let n = eval_arith_int_arg(key, state, world, host)?;
        Some(n)
    } else {
        None
    };

    let old = match &state.scopes.frames[fi].slots[si] {
        ScopeCell::Slot(slot) if append => slot.value.as_ref().and_then(|value| match parsed_idx {
            None => value.get_assoc(key),
            Some(0) if !value.is_array() => Some(value.to_scalar_bytes(b' ')),
            Some(_) if !value.is_array() => None,
            Some(idx) => value.get_indexed(idx, base_idx),
        }),
        _ => None,
    };
    let val = match old {
        Some(old) => attr.join(old, &val, |raw| host.eval_arith(state, world, raw))?,
        None => val,
    };
    let is_bash = state.policy.dialect == DialectId::Bash;
    let mut stored = Ok(());
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        let cur = slot.value.get_or_insert_with(|| {
            if kind == 0 {
                Value::AssocArray(Arc::default())
            } else if state.policy.dialect == DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            }
        });
        match cur {
            Value::AssocArray(m) => {
                Arc::make_mut(m).insert(SmallBytes::from_slice(key), val);
            }
            _ if is_bash || cur.is_array() => {
                if let Some(n) = parsed_idx {
                    stored = cur.set_indexed(n, base_idx, val);
                }
            }
            Value::Scalar(s) => {
                if let Some(n) = parsed_idx {
                    let raw = s.as_bytes();
                    let pos = if base_idx == ArrayBase::OneBased {
                        n.saturating_sub(1).max(0) as usize
                    } else {
                        n.max(0) as usize
                    };
                    let mut out = Vec::with_capacity(raw.len() + val.len());
                    if pos >= raw.len() {
                        out.extend_from_slice(raw);
                        out.extend_from_slice(val.as_bytes());
                    } else {
                        out.extend_from_slice(&raw[..pos]);
                        out.extend_from_slice(val.as_bytes());
                        out.extend_from_slice(&raw[pos + 1..]);
                    }
                    *s = SmallBytes::from(out);
                }
            }
            _ => {}
        }
    }
    match stored {
        Ok(()) => Ok(true),
        Err(err) => report_bad_element(err, base, key, state, world),
    }
}

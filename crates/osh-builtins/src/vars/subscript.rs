//! `typeset name[subscript]=value` and Bash quoted compound array helpers.

use osh_core::{ArrayBase, DialectId, ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{Message, ScopeCell, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::{BuiltinServices, EvalHost, VmError};
use std::sync::Arc;

use super::apply::{
    GLOBAL_FRAME_IDX, TypesetOpts, find_slot_location, report_var_state_err, update_slot_flags,
};
use crate::util::{eval_arith_int_arg, is_valid_ident, write_builtin_stderr, write_shell_stderr};
use crate::var_target::report_bad_element;

/// Splits a Bash `declare` argument into `(name_or_name[sub][+], Some(val))` or `(raw, None)`.
pub(super) fn split_name_val_bash(bytes: &[u8], no_expand: bool) -> (&[u8], Option<&[u8]>) {
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'=' => return (&bytes[..i], Some(&bytes[i + 1..])),
            b'+' if bytes.get(i + 1) == Some(&b'=') => {
                return (&bytes[..i + 1], Some(&bytes[i + 2..]));
            }
            b'[' if i > 0 => {
                let Some(close) = skip_bash_subscript_end(bytes, i, no_expand) else {
                    return (bytes, None);
                };
                i = close + 1;
                if bytes.get(i) == Some(&b'=') {
                    return (&bytes[..i], Some(&bytes[i + 1..]));
                }
                if bytes.get(i) == Some(&b'+') && bytes.get(i + 1) == Some(&b'=') {
                    return (&bytes[..i + 1], Some(&bytes[i + 2..]));
                }
                return (bytes, None);
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => i += 1,
            _ => return (bytes, None),
        }
    }
    (bytes, None)
}

/// Finds the closing `]` matching the opening `[` at `open` using Bash `skip_matched_pair`.
pub(super) fn skip_bash_subscript_end(raw: &[u8], open: usize, no_expand: bool) -> Option<usize> {
    let mut i = open + 1;
    if no_expand {
        while i < raw.len() {
            if raw[i] == b']' {
                return Some(i);
            }
            i += 1;
        }
        return None;
    }
    let mut depth = 1usize;
    while i < raw.len() {
        match raw[i] {
            b'\\' => {
                if i + 1 >= raw.len() {
                    return None;
                }
                i += 2;
                continue;
            }
            b'\'' => {
                i += 1;
                while i < raw.len() && raw[i] != b'\'' {
                    i += 1;
                }
                if i >= raw.len() {
                    return None;
                }
            }
            b'"' => {
                i += 1;
                while i < raw.len() && raw[i] != b'"' {
                    if raw[i] == b'\\' && i + 1 < raw.len() {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i >= raw.len() {
                    return None;
                }
            }
            b'`' => {
                i += 1;
                while i < raw.len() && raw[i] != b'`' {
                    if raw[i] == b'\\' && i + 1 < raw.len() {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i >= raw.len() {
                    return None;
                }
            }
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits `name[subscript]` using Bash `skipsubscript` bracket balancing.
pub(super) fn split_bash_subscript(raw: &[u8], no_expand: bool) -> Option<(&[u8], &[u8])> {
    let open = raw.iter().position(|&b| b == b'[')?;
    let base = &raw[..open];
    if !is_valid_ident(base) {
        return None;
    }
    let close = skip_bash_subscript_end(raw, open, no_expand)?;
    (close + 1 == raw.len()).then_some((base, &raw[open + 1..close]))
}

fn eval_bash_subscript_idx<W: OsWorld>(
    key: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<i64, VmError> {
    if state.core.options.dialect == DialectId::Bash {
        if state.get_bash_shopt("array_expand_once") == Some(true)
            && (key.windows(2).any(|w| w == b"$(") || key.contains(&b'`'))
        {
            let tok = String::from_utf8_lossy(key);
            return Err(VmError::Arith(format!(
                "{tok}: arithmetic syntax error: operand expected (error token is \"{tok}\")"
            )));
        }
        let trimmed = key.trim_ascii();
        if trimmed.len() >= 2
            && ((trimmed[0] == b'"' && trimmed[trimmed.len() - 1] == b'"')
                || (trimmed[0] == b'\'' && trimmed[trimmed.len() - 1] == b'\''))
        {
            return eval_arith_int_arg(&trimmed[1..trimmed.len() - 1], state, world, host);
        }
    }
    eval_arith_int_arg(key, state, world, host)
}

#[expect(
    clippy::too_many_arguments,
    reason = "quoted compound array assignment needs target name, rhs, options, scope, and eval host"
)]
pub(super) fn exec_quoted_compound_array<W: OsWorld>(
    cmd_name: &str,
    name_b: &[u8],
    rhs: &[u8],
    append: bool,
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let sym = state.intern(name_b);
    let is_global = opts.global_flag == Some(true) && state.core.options.dialect == DialectId::Bash;
    let existing_readonly = if make_local {
        find_slot_location(state, sym, true).is_some_and(|(fi, si)| {
            matches!(&state.core.scopes.frames[fi].slots[si], ScopeCell::Slot(s) if s.flags.contains(VarFlags::READONLY))
        })
    } else if is_global {
        state.core.scopes.frames[GLOBAL_FRAME_IDX]
            .find_slot(sym)
            .is_some_and(|si| {
                matches!(
                    &state.core.scopes.frames[GLOBAL_FRAME_IDX].slots[si],
                    ScopeCell::Slot(s) if s.flags.contains(VarFlags::READONLY)
                )
            })
    } else {
        state
            .core
            .scopes
            .get(sym)
            .is_some_and(|s| s.flags.contains(VarFlags::READONLY))
    };
    if existing_readonly {
        let name = String::from_utf8_lossy(name_b);
        let msg = state.message(Message::Readonly { name: &name });
        if matches!(cmd_name, "declare" | "local" | "typeset") || opts.array || opts.assoc {
            write_builtin_stderr(state, world, cmd_name, &msg);
        } else {
            write_shell_stderr(state, world, &msg);
        }
        return Ok(ExitStatus::FAILURE);
    }

    let kind_flag = if opts.assoc {
        VarFlags::ASSOC
    } else if opts.array {
        VarFlags::ARRAY
    } else {
        VarFlags::empty()
    };
    let non_ro_add = (opts.add_flags | kind_flag).difference(VarFlags::READONLY);
    let ensure_empty = |is_assoc: bool| {
        if is_assoc {
            Value::AssocArray(Arc::default())
        } else {
            Value::SparseArray(Box::default())
        }
    };
    if make_local {
        let loc = find_slot_location(state, sym, true);
        let mut effective_add = non_ro_add;
        let mut inherited_val = None;
        if loc.is_none()
            && state.core.options.dialect == DialectId::Bash
            && let Some((ov, oflags)) = super::inherit::inherited_slot_for_local(sym, opts, state)
        {
            inherited_val = ov;
            effective_add |= oflags.difference(opts.remove_flags);
        }
        let is_assoc_effective = effective_add.contains(VarFlags::ASSOC)
            || matches!(inherited_val, Some(Value::AssocArray(_)));
        if loc.is_none() {
            let empty_val = if !append {
                Some(ensure_empty(is_assoc_effective))
            } else {
                inherited_val
            };
            if let Err(err) = state
                .core
                .scopes
                .declare_local(sym, empty_val, effective_add)
            {
                report_var_state_err(state, world, cmd_name, &err);
                return Ok(ExitStatus::FAILURE);
            }
        }
        let _ = update_slot_flags(state, sym, effective_add, opts.remove_flags, None, true);
    } else if is_global {
        let exists = state.core.scopes.frames[GLOBAL_FRAME_IDX]
            .find_slot(sym)
            .is_some_and(|si| {
                matches!(
                    &state.core.scopes.frames[GLOBAL_FRAME_IDX].slots[si],
                    ScopeCell::Slot(_)
                )
            });
        if !exists {
            state.core.scopes.note_export_sym(sym);
            let slot = VarSlot::new(sym, Some(ensure_empty(opts.assoc)), non_ro_add);
            state.core.scopes.frames[GLOBAL_FRAME_IDX].put_slot(slot);
        } else if let Some(si) = state.core.scopes.frames[GLOBAL_FRAME_IDX].find_slot(sym) {
            state.core.scopes.note_export_sym(sym);
            if let ScopeCell::Slot(ref mut slot) =
                state.core.scopes.frames[GLOBAL_FRAME_IDX].slots[si]
            {
                slot.flags.remove(opts.remove_flags);
                slot.flags |= non_ro_add;
                state.core.scopes.mark_export_change(GLOBAL_FRAME_IDX);
            }
        }
    } else {
        let exists = state.core.scopes.get(sym).is_some();
        if !exists {
            let slot = VarSlot::new(sym, Some(ensure_empty(opts.assoc)), non_ro_add);
            state.core.scopes.frames[GLOBAL_FRAME_IDX].put_slot(slot);
        }
        let _ = update_slot_flags(state, sym, non_ro_add, opts.remove_flags, None, false);
    }

    let hidden_locals = if is_global {
        state.core.scopes.hide_non_global_cells(sym)
    } else {
        Vec::new()
    };

    let pad = state.core.current_lineno.saturating_sub(1) as usize;
    let mut script = vec![b'\n'; pad];
    script.reserve(name_b.len() + rhs.len() + 4);
    script.extend_from_slice(name_b);
    script.extend_from_slice(if append { b"+=" } else { b"=" });
    script.extend_from_slice(rhs);
    let eval_res = host.eval_bytes(state, world, DialectId::Bash, &script);
    state
        .core
        .scopes
        .restore_non_global_cells(sym, hidden_locals);
    let st = eval_res?;
    if !st.is_success() {
        return Ok(st);
    }
    if opts.add_flags.contains(VarFlags::READONLY) {
        if is_global {
            if let Some(si) = state.core.scopes.frames[GLOBAL_FRAME_IDX].find_slot(sym)
                && let ScopeCell::Slot(ref mut slot) =
                    state.core.scopes.frames[GLOBAL_FRAME_IDX].slots[si]
            {
                slot.flags |= VarFlags::READONLY;
            }
        } else if let Err(err) = update_slot_flags(
            state,
            sym,
            VarFlags::READONLY,
            VarFlags::empty(),
            None,
            make_local,
        ) {
            write_builtin_stderr(state, world, cmd_name, &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    }
    Ok(ExitStatus::SUCCESS)
}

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
    if state.core.options.dialect == DialectId::Bash && key.is_empty() {
        write_shell_stderr(
            state,
            world,
            &format!("{}[]: bad array subscript", String::from_utf8_lossy(base)),
        );
        return Ok(false);
    }
    let base_idx = state.core.options.array_base();
    if state.core.options.dialect == DialectId::Bash
        && let Some(base_sym) = state.core.interner.lookup(base)
    {
        let nr = if make_local && opts.global_flag != Some(true) && state.in_function() {
            let lf = super::apply::local_frame_idx(state);
            state
                .core
                .scopes
                .lookup_nameref_in_frame(lf, base_sym)
                .map(|(_, t, _, f)| (lf, t, f))
        } else {
            state
                .core
                .scopes
                .lookup_nameref_cell(base_sym)
                .map(|(fi, _, t, _, f)| (fi, t, f))
        };
        if let Some((nr_fi, nr_target, nr_flags)) = nr {
            if nr_flags.contains(VarFlags::READONLY) && nr_target.is_some() {
                let text = String::from_utf8_lossy(base);
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{text}: readonly variable"),
                );
                return Ok(false);
            }
            write_shell_stderr(
                state,
                world,
                &format!(
                    "warning: {}: removing nameref attribute",
                    String::from_utf8_lossy(base)
                ),
            );
            state.core.scopes.remove_nameref_attr(
                nr_fi,
                base_sym,
                None,
                VarFlags::empty(),
                VarFlags::empty(),
            );
        }
    }
    let existing_loc = state
        .core
        .interner
        .lookup(base)
        .and_then(|sym| find_slot_location(state, sym, make_local));

    let old_flags = existing_loc.map_or(VarFlags::empty(), |(fi, si)| {
        match &state.core.scopes.frames[fi].slots[si] {
            ScopeCell::Slot(slot) => slot.flags,
            _ => VarFlags::empty(),
        }
    });
    let elem_flags = opts.applied_to(old_flags);
    let val = BuiltinServices::eval_element_value(
        elem_flags,
        None,
        SmallBytes::from_slice(val),
        state,
        world,
        host,
    )?;
    let Some((fi, si)) = existing_loc else {
        if make_local && !state.core.options.dialect.caps().bash_ext {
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
            let n = match eval_bash_subscript_idx(key, state, world, host) {
                Ok(n) => n,
                Err(err) => {
                    if state.core.options.dialect == DialectId::Bash && !make_local {
                        let policy = state.core.options;
                        let _ = state.core.scopes.set_var(
                            sym,
                            Value::SparseArray(Box::default()),
                            AssignScope::Global,
                            &policy,
                        );
                        let _ = super::apply::update_slot_flags(
                            state,
                            sym,
                            opts.add_flags | VarFlags::ARRAY,
                            opts.remove_flags,
                            opts.justify_width,
                            false,
                        );
                    }
                    return Err(err);
                }
            };
            let mut arr = if state.core.options.dialect == DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            };
            if let Err(err) = arr.set_indexed(n, base_idx, val) {
                return report_bad_element(err, base, key, state, world);
            }
            arr
        };
        if make_local {
            let flags = opts.add_flags
                | if opts.assoc {
                    VarFlags::ASSOC
                } else {
                    VarFlags::ARRAY
                };
            if let Err(err) = state.core.scopes.declare_local(sym, Some(new_val), flags) {
                report_var_state_err(state, world, cmd_name, &err);
                return Ok(false);
            }
            return Ok(true);
        }
        let policy = state.core.options;
        if let Err(err) = state
            .core
            .scopes
            .set_var(sym, new_val, AssignScope::Global, &policy)
        {
            report_var_state_err(state, world, cmd_name, &err);
            return Ok(false);
        }
        return Ok(true);
    };

    let (is_readonly, kind) = match &state.core.scopes.frames[fi].slots[si] {
        ScopeCell::Slot(slot) => (
            slot.flags.contains(VarFlags::READONLY),
            match slot.value.as_ref() {
                Some(Value::AssocArray(_)) => 0u8,
                Some(Value::DenseArray(_) | Value::SparseArray(_)) => 1u8,
                Some(Value::Scalar(_)) => 2u8,
                Some(_) if state.core.options.dialect == DialectId::Bash => 2u8,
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
        let n = match eval_bash_subscript_idx(key, state, world, host) {
            Ok(n) => n,
            Err(err) => {
                if state.core.options.dialect == DialectId::Bash {
                    if let Some(sym) = state.core.scopes.frames[fi].slots[si].name() {
                        state.core.scopes.note_export_sym(sym);
                    }
                    if let ScopeCell::Slot(slot) = &mut state.core.scopes.frames[fi].slots[si] {
                        slot.flags = opts.applied_to(slot.flags);
                    }
                }
                return Err(err);
            }
        };
        Some(n)
    } else {
        None
    };

    let old = match &state.core.scopes.frames[fi].slots[si] {
        ScopeCell::Slot(slot) if append => slot.value.as_ref().and_then(|value| match parsed_idx {
            None => value.get_assoc(key),
            Some(0) if !value.is_array() => Some(value.to_scalar_bytes(b' ')),
            Some(_) if !value.is_array() => None,
            Some(idx) => value.get_indexed(idx, base_idx),
        }),
        _ => None,
    };
    let val = match old {
        Some(old) => {
            BuiltinServices::eval_element_value(elem_flags, Some(old), val, state, world, host)?
        }
        None => val,
    };
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let mut stored = Ok(());
    if let ScopeCell::Slot(ref mut slot) = state.core.scopes.frames[fi].slots[si] {
        let cur = slot.value.get_or_insert_with(|| {
            if kind == 0 {
                Value::AssocArray(Arc::default())
            } else if state.core.options.dialect == DialectId::Bash {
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

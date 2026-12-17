//! Helpers for `typeset` option parsing, subscript assignment, and slot flag updates.

use osh_core::{ArrayBase, ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use super::format::{
    FLOAT_FIXED_BIT, FLOAT_PREC_MASK, INT_BASE_MASK, collect_visible_slots, encode_float_fmt,
    encode_int_base, format_var_assign_only,
};
use super::tied::{ensure_special_tied_initialized, special_tied_peer};
use crate::util::{eval_arith_int_arg, is_valid_ident, parse_int_arg, write_all_fd, write_stderr};

#[derive(Default)]
pub(super) struct TypesetOpts {
    pub(super) add_flags: VarFlags,
    pub(super) remove_flags: VarFlags,
    pub(super) int_base: Option<u8>,
    pub(super) float_fixed: Option<bool>,
    pub(super) float_prec: Option<u8>,
    pub(super) justify_width: Option<u16>,
    pub(super) global_flag: Option<bool>,
    pub(super) force_local: bool,
    pub(super) has_attr_flags: bool,
    pub(super) array: bool,
    pub(super) assoc: bool,
    pub(super) tied: bool,
    pub(super) untie_error: bool,
    pub(super) nameref: bool,
    pub(super) print_mode: bool,
    pub(super) print_one_per_line: bool,
    pub(super) functions: bool,
    pub(super) functions_names_only: bool,
    pub(super) func_tab_spaces: Option<usize>,
    pub(super) func_trace: Option<bool>,
    pub(super) func_trace_local: Option<bool>,
    pub(super) func_warn_nested: Option<bool>,
    pub(super) pattern_mode: bool,
    pub(super) pattern_plus: bool,
    pub(super) unexport: bool,
}

/// Global frame index inside `ScopeStack::frames` (`Universal = 0`, `Global = 1`).
pub(super) const GLOBAL_FRAME_IDX: usize = 1;

pub(super) fn local_frame_idx(state: &ShellState) -> usize {
    for (idx, frame) in state.scopes.frames.iter().enumerate().rev() {
        if !matches!(frame.kind, ScopeKind::TempEnv) {
            return idx;
        }
    }
    GLOBAL_FRAME_IDX
}

pub(super) fn parse_opt_num(
    b: &[u8],
    ci: usize,
    args: &[SmallBytes],
    idx: usize,
    consumed_next: &mut bool,
    min: i64,
    max: i64,
) -> Option<i64> {
    if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
        return parse_int_arg(&b[ci + 1..]).filter(|v| (min..=max).contains(v));
    }
    if ci + 1 == b.len()
        && let Some(next) = args.get(idx + 1)
        && !next.is_empty()
        && next.as_bytes().iter().all(u8::is_ascii_digit)
    {
        *consumed_next = true;
        return parse_int_arg(next.as_bytes()).filter(|v| (min..=max).contains(v));
    }
    None
}

pub(super) fn apply_typeset_subscript<W: OsWorld>(
    cmd_name: &str,
    base: &[u8],
    key: &[u8],
    val: &[u8],
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    let err_msg = || {
        format!(
            "{}[{}]: can't create local array elements",
            String::from_utf8_lossy(base),
            String::from_utf8_lossy(key)
        )
    };
    let Some(sym) = state.interner.lookup(base) else {
        write_stderr(world, cmd_name, &err_msg());
        return Ok(false);
    };
    let fi = if make_local {
        let lfi = local_frame_idx(state);
        if state.scopes.frames[lfi].find_slot(sym).is_none() {
            write_stderr(world, cmd_name, &err_msg());
            return Ok(false);
        }
        lfi
    } else {
        let Some((found_fi, _)) = state
            .scopes
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, f)| f.find_slot(sym).map(|si| (i, si)))
        else {
            write_stderr(world, cmd_name, &err_msg());
            return Ok(false);
        };
        found_fi
    };
    let Some(si) = state.scopes.frames[fi].find_slot(sym) else {
        return Ok(false);
    };
    let base_idx = state.policy.array_base;
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        let cur = slot.value.get_or_insert_with(Value::default);
        match cur {
            Value::AssocArray(m) => {
                m.insert(SmallBytes::from_slice(key), SmallBytes::from_slice(val));
            }
            Value::DenseArray(_) | Value::SparseArray(_) => {
                if let Some(n) = parse_int_arg(key) {
                    cur.set_indexed(n, base_idx, SmallBytes::from_slice(val));
                }
            }
            Value::Scalar(s) => {
                if let Some(n) = parse_int_arg(key) {
                    let raw = s.as_bytes();
                    let pos = if base_idx == ArrayBase::OneBased {
                        n.saturating_sub(1).max(0) as usize
                    } else {
                        n.max(0) as usize
                    };
                    let mut out = Vec::with_capacity(raw.len() + val.len());
                    if pos >= raw.len() {
                        out.extend_from_slice(raw);
                        out.extend_from_slice(val);
                    } else {
                        out.extend_from_slice(&raw[..pos]);
                        out.extend_from_slice(val);
                        out.extend_from_slice(&raw[pos + 1..]);
                    }
                    *s = SmallBytes::from(out);
                }
            }
            _ => {}
        }
    }
    Ok(true)
}

pub(super) fn update_slot_flags(
    state: &mut ShellState,
    sym: Symbol,
    add: VarFlags,
    remove: VarFlags,
    justify_width: Option<u16>,
    local_only: bool,
) -> Result<(), VmError> {
    let target_loc = if local_only {
        let fi = local_frame_idx(state);
        state.scopes.frames[fi].find_slot(sym).map(|si| (fi, si))
    } else {
        let mut found = None;
        for (fi, frame) in state.scopes.frames.iter().enumerate().rev() {
            if let Some(si) = frame.find_slot(sym) {
                found = Some((fi, si));
                break;
            }
        }
        found
    };
    let Some((fi, si)) = target_loc else {
        return Ok(());
    };
    let mut resync_tied: Option<Value> = None;
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        if slot.flags.contains(VarFlags::READONLY) && !remove.is_empty() {
            return Err(VmError::State(osh_state::StateError::ReadonlyVariable {
                name: sym,
            }));
        }
        slot.flags.remove(remove);
        slot.flags |= add;
        if add.contains(VarFlags::PRIVATE) {
            state.scopes.has_private_vars = true;
        }
        if let Some(w) = justify_width {
            slot.justify_width = w;
        }
        if let Some(ref mut val) = slot.value {
            if slot.flags.contains(VarFlags::INTEGER) {
                *val = Value::Integer(val.to_int());
            } else if slot.flags.contains(VarFlags::FLOAT) {
                *val = Value::Float(val.to_float());
            }
            if slot.flags.contains(VarFlags::UNIQUE) {
                val.apply_unique();
                if slot.tied_peer.is_some() {
                    resync_tied = Some(val.clone());
                }
            }
        }
    }
    if let Some(val) = resync_tied {
        let policy = state.policy.clone();
        let scope = if local_only {
            AssignScope::Local
        } else {
            AssignScope::Default
        };
        let _ = state.scopes.set_var(sym, val, scope, &policy);
    }
    Ok(())
}

pub(super) fn split_name_val(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    match bytes.iter().position(|&b| b == b'=') {
        Some(pos) => (&bytes[..pos], Some(&bytes[pos + 1..])),
        None => (bytes, None),
    }
}

/// Applies `typeset`/`local` attribute declarations to all currently visible variables matching
/// the pattern(s) in `pats` (e.g. `typeset -h +g -m '*'`).
pub(super) fn apply_typeset_pattern_decl<W: OsWorld>(
    cmd_name: &str,
    pats: &[SmallBytes],
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let popts = PatternOpts {
        extended_glob: state.syntax.extended_glob,
        ksh_glob: state.syntax.ksh_glob,
        nocase: state.policy.glob_nocase,
    };
    let visible = collect_visible_slots(state);
    let mut matched: Vec<(Symbol, Option<Value>, VarFlags)> = Vec::new();
    for pat_arg in pats {
        let pat = compile_pattern_bytes(pat_arg.as_bytes(), popts);
        for (&sym, slot_opt) in &visible {
            let Some(slot) = slot_opt else { continue };
            let Some(name) = state.interner.try_resolve(sym) else {
                continue;
            };
            if pat.is_match(name) && !matched.iter().any(|(s, _, _)| *s == sym) {
                matched.push((sym, slot.value.clone(), slot.flags));
            }
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for (sym, existing_val, existing_flags) in matched {
        if make_local {
            let target_frame = local_frame_idx(state);
            let exists_in_local = state.scopes.frames[target_frame].find_slot(sym).is_some();
            if exists_in_local {
                if let Err(err) = update_slot_flags(
                    state,
                    sym,
                    opts.add_flags,
                    opts.remove_flags,
                    opts.justify_width,
                    true,
                ) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                }
            } else {
                let mut new_flags = existing_flags | opts.add_flags;
                new_flags.remove(opts.remove_flags);
                new_flags.remove(VarFlags::READONLY);
                if opts.add_flags.contains(VarFlags::READONLY) {
                    new_flags |= VarFlags::READONLY;
                }
                if opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
                    new_flags.remove(VarFlags::SPECIAL);
                }
                let val_to_set = if opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
                    Some(Value::Scalar(SmallBytes::empty()))
                } else {
                    existing_val
                };
                if let Err(err) = state.scopes.declare_local(sym, val_to_set, new_flags) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                }
            }
        } else if let Err(err) = update_slot_flags(
            state,
            sym,
            opts.add_flags,
            opts.remove_flags,
            opts.justify_width,
            false,
        ) {
            write_stderr(world, cmd_name, &err.to_string());
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

pub(super) fn apply_typeset_args<W: OsWorld>(
    cmd_name: &str,
    rest: &[SmallBytes],
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let typeset_to_unset = state.hot_opt(osh_state::HotOptions::TYPESET_TO_UNSET);
    let typeset_silent = state.hot_opt(osh_state::HotOptions::TYPESET_SILENT);
    let mut status = ExitStatus::SUCCESS;

    for arg in rest {
        let (name_b, val_opt) = split_name_val(arg.as_bytes());
        if let Some(lb) = name_b.iter().position(|&b| b == b'[')
            && name_b.ends_with(b"]")
            && is_valid_ident(&name_b[..lb])
        {
            if !apply_typeset_subscript(
                cmd_name,
                &name_b[..lb],
                &name_b[lb + 1..name_b.len() - 1],
                val_opt.unwrap_or(b""),
                make_local,
                state,
                world,
            )? {
                status = ExitStatus::FAILURE;
            }
            continue;
        }
        if !is_valid_ident(name_b) {
            write_stderr(
                world,
                cmd_name,
                &format!("not valid identifier: {}", String::from_utf8_lossy(name_b)),
            );
            status = ExitStatus::FAILURE;
            continue;
        }

        if !make_local && !opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
            ensure_special_tied_initialized(state, name_b);
        }

        let sym = state.intern(name_b);

        if opts.nameref {
            if let Some(target_b) = val_opt {
                let target = state.intern(target_b);
                state.scopes.declare_nameref(sym, target, opts.add_flags);
            }
            continue;
        }

        if val_opt.is_none()
            && !opts.has_attr_flags
            && opts.add_flags.is_empty()
            && opts.remove_flags.is_empty()
            && opts.global_flag.is_none()
            && !make_local
            && !typeset_silent
            && matches!(cmd_name, "typeset" | "declare")
            && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        {
            let mut out = Vec::new();
            format_var_assign_only(state, name_b, slot, &mut out);
            write_all_fd(world, Fd::STDOUT, &out)?;
            continue;
        }

        let existing_in_target = if make_local {
            let tf = local_frame_idx(state);
            state.scopes.frames[tf].find_slot(sym).and_then(|si| {
                match &state.scopes.frames[tf].slots[si] {
                    ScopeCell::Slot(s) => Some(s),
                    _ => None,
                }
            })
        } else {
            state.scopes.get(sym, state.policy.scope_mode)
        };
        let existing_is_assoc = existing_in_target.is_some_and(|s| {
            s.flags.contains(VarFlags::ASSOC) || matches!(s.value, Some(Value::AssocArray(_)))
        });
        let existing_is_arr = existing_in_target.is_some_and(|s| {
            s.flags.contains(VarFlags::ARRAY)
                || matches!(s.value, Some(Value::DenseArray(_) | Value::SparseArray(_)))
        });
        let existing_is_private =
            existing_in_target.is_some_and(|s| s.flags.contains(VarFlags::PRIVATE));

        if make_local
            && existing_is_private
            && !opts.add_flags.contains(VarFlags::PRIVATE)
            && (((existing_is_arr || existing_is_assoc)
                && !opts.array
                && !opts.assoc
                && val_opt.is_some())
                || (opts.array && !existing_is_arr)
                || (opts.assoc && !existing_is_assoc))
        {
            write_stderr(
                world,
                cmd_name,
                &format!(
                    "{}: inconsistent type for assignment",
                    String::from_utf8_lossy(name_b)
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        }

        let is_local_special_arr = make_local
            && !opts.add_flags.contains(VarFlags::HIDE_SPECIAL)
            && !opts.assoc
            && !opts
                .add_flags
                .intersects(VarFlags::INTEGER | VarFlags::FLOAT)
            && matches!(special_tied_peer(name_b), Some((_, false)));

        let initial_val = match val_opt {
            Some(v) => Some(if opts.assoc {
                Value::AssocArray(FxHashMap::default())
            } else if opts.array || is_local_special_arr {
                if is_local_special_arr && v.is_empty() {
                    Value::DenseArray(Vec::new())
                } else {
                    Value::DenseArray(vec![SmallBytes::from_slice(v)])
                }
            } else if opts.add_flags.contains(VarFlags::INTEGER) {
                let n = if v.iter().all(u8::is_ascii_whitespace) {
                    0
                } else if let Some(simple) = parse_int_arg(v) {
                    simple
                } else {
                    eval_arith_int_arg(v, state, world, host)?
                        .unwrap_or_else(|| Value::Scalar(SmallBytes::from_slice(v)).to_int())
                };
                Value::Integer(n)
            } else if opts.add_flags.contains(VarFlags::FLOAT) {
                let f = if v.iter().all(u8::is_ascii_whitespace) {
                    0.0
                } else {
                    Value::Scalar(SmallBytes::from_slice(v)).to_float()
                };
                Value::Float(f)
            } else {
                Value::Scalar(SmallBytes::from_slice(v))
            }),
            None => {
                if opts.assoc {
                    if existing_is_assoc || typeset_to_unset {
                        None
                    } else {
                        Some(Value::AssocArray(FxHashMap::default()))
                    }
                } else if opts.array {
                    if existing_is_arr || typeset_to_unset {
                        None
                    } else {
                        Some(Value::DenseArray(Vec::new()))
                    }
                } else {
                    None
                }
            }
        };

        if make_local {
            let target_frame = local_frame_idx(state);
            let exists_in_local = state.scopes.frames[target_frame].find_slot(sym).is_some();
            let val_to_set = match initial_val {
                Some(v) => Some(v),
                None if exists_in_local => None,
                None if typeset_to_unset => None,
                None if name_b == b"OPTIND" => Some(Value::Integer(1)),
                None if opts.add_flags.contains(VarFlags::INTEGER) => Some(Value::Integer(0)),
                None if opts.add_flags.contains(VarFlags::FLOAT) => Some(Value::Float(0.0)),
                None if is_local_special_arr => Some(Value::DenseArray(Vec::new())),
                None => Some(Value::Scalar(SmallBytes::empty())),
            };
            let mut effective_add = match opts.int_base {
                Some(b) => opts.add_flags | encode_int_base(b),
                None => opts.add_flags,
            };
            if is_local_special_arr {
                effective_add |= VarFlags::ARRAY;
            }
            if let Some(fixed) = opts.float_fixed {
                effective_add |= encode_float_fmt(fixed, opts.float_prec);
            }
            if exists_in_local && val_to_set.is_none() && (existing_is_assoc || existing_is_arr) {
                if let Err(err) = update_slot_flags(
                    state,
                    sym,
                    effective_add,
                    opts.remove_flags,
                    opts.justify_width,
                    true,
                ) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else {
                if let Err(err) = state.scopes.declare_local(sym, val_to_set, effective_add) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                    continue;
                }
                if opts.int_base.is_some()
                    || opts.float_fixed.is_some()
                    || opts.justify_width.is_some()
                    || !opts.remove_flags.is_empty()
                    || opts.add_flags.contains(VarFlags::UNIQUE)
                {
                    let mut clear = opts.remove_flags;
                    if opts.int_base.is_some() {
                        clear |= VarFlags::from_bits_retain(INT_BASE_MASK);
                    }
                    if opts.float_fixed.is_some() {
                        clear |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
                    }
                    if opts.float_prec.is_some() {
                        clear |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
                    }
                    let mut add_b = opts.int_base.map_or(VarFlags::empty(), encode_int_base);
                    if let Some(fixed) = opts.float_fixed {
                        add_b |= encode_float_fmt(fixed, opts.float_prec);
                    }
                    let _ = update_slot_flags(state, sym, add_b, clear, opts.justify_width, true);
                }
            }
        } else {
            let mode = state.policy.scope_mode;
            let already_exists = state.scopes.get(sym, mode).is_some();
            let is_global_explicit = opts.global_flag == Some(true);
            if let Some(val) = initial_val {
                let policy = state.policy.clone();
                let scope = if is_global_explicit {
                    AssignScope::Global
                } else {
                    AssignScope::Default
                };
                if let Err(err) = state.scopes.set_var(sym, val, scope, &policy) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else if !already_exists {
                let default_val = if typeset_to_unset {
                    None
                } else if opts.add_flags.contains(VarFlags::INTEGER) {
                    Some(Value::Integer(0))
                } else if opts.add_flags.contains(VarFlags::FLOAT) {
                    Some(Value::Float(0.0))
                } else if opts.add_flags.contains(VarFlags::READONLY)
                    && state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS)
                {
                    None
                } else {
                    Some(Value::Scalar(SmallBytes::empty()))
                };
                if let Some(v) = default_val {
                    let policy = state.policy.clone();
                    let _ = state.scopes.set_var(sym, v, AssignScope::Global, &policy);
                } else {
                    let slot = VarSlot::new(sym, None, opts.add_flags);
                    state.scopes.frames[GLOBAL_FRAME_IDX]
                        .slots
                        .push(ScopeCell::Slot(slot));
                    state.scopes.frames[GLOBAL_FRAME_IDX].index = None;
                    state.scopes.frames[GLOBAL_FRAME_IDX].ensure_index();
                }
            }
            let mut effective_add = match opts.int_base {
                Some(b) => opts.add_flags | encode_int_base(b),
                None => opts.add_flags,
            };
            if let Some(fixed) = opts.float_fixed {
                effective_add |= encode_float_fmt(fixed, opts.float_prec);
            }
            let mut effective_remove = opts.remove_flags;
            if opts.int_base.is_some() {
                effective_remove |= VarFlags::from_bits_retain(INT_BASE_MASK);
            }
            if opts.float_fixed.is_some() {
                effective_remove |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
            }
            if opts.float_prec.is_some() {
                effective_remove |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
            }
            if (!effective_add.is_empty()
                || !effective_remove.is_empty()
                || opts.justify_width.is_some())
                && let Err(err) = update_slot_flags(
                    state,
                    sym,
                    effective_add,
                    effective_remove,
                    opts.justify_width,
                    false,
                )
            {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
                continue;
            }
        }

        if name_b == b"PATH" {
            state.path_cache.clear();
        }
    }

    Ok(status)
}

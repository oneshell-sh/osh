//! Helpers for `typeset` option parsing, subscript assignment, and slot flag updates.

use osh_core::{ArrayBase, ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::format::{
    FLOAT_FIXED_BIT, FLOAT_PREC_MASK, INT_BASE_MASK, collect_visible_slots, encode_float_fmt,
    encode_int_base, format_var_assign_only,
};
use super::tied::{
    check_local_special_decl, ensure_special_tied_initialized, materialize_unhidden_lazy_special,
    special_tied_peer,
};
use crate::util::{
    eval_arith_int_arg, is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr,
    write_shell_stderr,
};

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
    pub(super) func_autoload_zsh: Option<bool>,
    pub(super) func_autoload_ksh: Option<bool>,
    pub(super) pattern_mode: bool,
    pub(super) pattern_plus: bool,
    pub(super) unexport: bool,
}

impl TypesetOpts {
    fn format_flag_masks(&self) -> (VarFlags, VarFlags) {
        let mut add = self.int_base.map_or(VarFlags::empty(), encode_int_base);
        if let Some(fixed) = self.float_fixed {
            add |= encode_float_fmt(fixed, self.float_prec);
        }
        let mut clear = self.remove_flags;
        if self.int_base.is_some() {
            clear |= VarFlags::from_bits_retain(INT_BASE_MASK);
        }
        if self.float_fixed.is_some() {
            clear |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
        }
        if self.float_prec.is_some() {
            clear |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
        }
        (add, clear)
    }
}

/// Global frame index inside `ScopeStack::frames`.
pub(super) const GLOBAL_FRAME_IDX: usize = 0;

pub(super) fn local_frame_idx(state: &ShellState) -> usize {
    for (idx, frame) in state.scopes.frames.iter().enumerate().rev() {
        if !matches!(frame.kind, ScopeKind::TempEnv) {
            return idx;
        }
    }
    GLOBAL_FRAME_IDX
}

fn find_slot_location(state: &ShellState, sym: Symbol, local_only: bool) -> Option<(usize, usize)> {
    if local_only {
        let fi = local_frame_idx(state);
        state.scopes.frames[fi].find_slot(sym).map(|si| (fi, si))
    } else {
        state
            .scopes
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(fi, f)| f.find_slot(sym).map(|si| (fi, si)))
    }
}

fn report_var_state_err<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    err: &osh_state::StateError,
) {
    let msg = err.format_with_interner(&state.interner);
    if matches!(err, osh_state::StateError::ReadonlyVariable { .. }) {
        write_shell_stderr(state, world, &msg);
    } else {
        write_builtin_stderr(state, world, cmd_name, &msg);
    }
}

fn report_var_vm_err<W: OsWorld>(state: &ShellState, world: &mut W, cmd_name: &str, err: &VmError) {
    match err {
        VmError::State(se) => report_var_state_err(state, world, cmd_name, se),
        other => write_builtin_stderr(state, world, cmd_name, &other.to_string()),
    }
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
            map.insert(SmallBytes::from_slice(key), SmallBytes::from_slice(val));
            Value::AssocArray(Box::new(map))
        } else {
            let Some(n) = eval_arith_int_arg(key, state, world, host)? else {
                return Err(VmError::Runtime(format!(
                    "bad math expression: {}",
                    String::from_utf8_lossy(key)
                )));
            };
            let mut arr = if state.policy.dialect == osh_core::DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            };
            arr.set_indexed(n, base_idx, SmallBytes::from_slice(val))?;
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
                None if opts.assoc => 0u8,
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
            &format!("read-only variable: {}", String::from_utf8_lossy(base)),
        );
        return Ok(false);
    }
    let parsed_idx = if kind == 1 || kind == 2 {
        let Some(n) = eval_arith_int_arg(key, state, world, host)? else {
            return Err(VmError::Runtime(format!(
                "bad math expression: {}",
                String::from_utf8_lossy(key)
            )));
        };
        Some(n)
    } else {
        None
    };

    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        let cur = slot.value.get_or_insert_with(|| {
            if opts.assoc {
                Value::AssocArray(Box::default())
            } else if state.policy.dialect == osh_core::DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            }
        });
        match cur {
            Value::AssocArray(m) => {
                m.insert(SmallBytes::from_slice(key), SmallBytes::from_slice(val));
            }
            Value::DenseArray(_) | Value::SparseArray(_) => {
                if let Some(n) = parsed_idx {
                    cur.set_indexed(n, base_idx, SmallBytes::from_slice(val))?;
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
    let Some((fi, si)) = find_slot_location(state, sym, local_only) else {
        return Ok(());
    };
    let mut resync_tied: Option<Value> = None;
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        let non_hide_rem = remove.difference(VarFlags::HIDE_SPECIAL);
        if slot.flags.contains(VarFlags::READONLY) && !non_hide_rem.is_empty() {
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
    let mut matched: Vec<(Symbol, Option<Value>, VarFlags)> = Vec::new();
    let mut lazy_special_matches: Vec<(&'static [u8], VarFlags)> = Vec::new();
    {
        let visible = collect_visible_slots(state);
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
            for &(name, flags) in &[
                (
                    b"zsh_eval_context".as_slice(),
                    VarFlags::ARRAY | VarFlags::READONLY | VarFlags::SPECIAL,
                ),
                (
                    b"ZSH_EVAL_CONTEXT".as_slice(),
                    VarFlags::READONLY | VarFlags::SPECIAL,
                ),
            ] {
                let already_visible = state
                    .interner
                    .lookup(name)
                    .is_some_and(|sym| visible.contains_key(&sym));
                if !already_visible
                    && pat.is_match(name)
                    && !lazy_special_matches.iter().any(|&(n, _)| n == name)
                {
                    lazy_special_matches.push((name, flags));
                }
            }
        }
    }
    for (name, flags) in lazy_special_matches {
        let sym = state.intern(name);
        if !matched.iter().any(|(s, _, _)| *s == sym) {
            matched.push((sym, None, flags));
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for (sym, existing_val, existing_flags) in matched {
        if make_local {
            let target_frame = local_frame_idx(state);
            let exists_in_local = state.scopes.frames[target_frame]
                .find_slot(sym)
                .is_some_and(|si| {
                    matches!(
                        state.scopes.frames[target_frame].slots[si],
                        ScopeCell::Slot(_)
                    )
                });
            if exists_in_local {
                if let Err(err) = update_slot_flags(
                    state,
                    sym,
                    opts.add_flags,
                    opts.remove_flags,
                    opts.justify_width,
                    true,
                ) {
                    report_var_vm_err(state, world, cmd_name, &err);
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
                    new_flags.remove(VarFlags::SPECIAL | VarFlags::ARRAY | VarFlags::ASSOC);
                }
                let val_to_set = if opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
                    Some(Value::Scalar(SmallBytes::empty()))
                } else {
                    existing_val
                };
                if let Err(err) = state.scopes.declare_local(sym, val_to_set, new_flags) {
                    report_var_state_err(state, world, cmd_name, &err);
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
            report_var_vm_err(state, world, cmd_name, &err);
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
    let is_bash = state.policy.dialect == osh_core::DialectId::Bash;
    let typeset_to_unset = state.hot_opt(osh_state::HotOptions::TYPESET_TO_UNSET) || is_bash;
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
                opts,
                make_local,
                state,
                world,
                host,
            )? {
                status = ExitStatus::FAILURE;
            }
            continue;
        }
        if !is_valid_ident(name_b) {
            let reason = if name_b.first().is_some_and(u8::is_ascii_digit) {
                "not an identifier"
            } else {
                "not valid in this context"
            };
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("{reason}: {}", String::from_utf8_lossy(name_b)),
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
                super::bash_format::declare_nameref_arg(state, sym, target_b, opts.add_flags);
            }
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

        if val_opt.is_none()
            && !opts.has_attr_flags
            && opts.add_flags.is_empty()
            && opts.remove_flags.is_empty()
            && opts.global_flag.is_none()
            && !typeset_silent
            && state.policy.dialect != osh_core::DialectId::Bash
            && matches!(cmd_name, "typeset" | "declare" | "local")
            && let Some(slot) = existing_in_target
        {
            let mut out = Vec::new();
            format_var_assign_only(state, name_b, slot, &mut out);
            write_all_fd(world, Fd::STDOUT, &out)?;
            continue;
        }
        let existing_is_assoc = existing_in_target.is_some_and(|s| {
            s.flags.contains(VarFlags::ASSOC) || matches!(s.value, Some(Value::AssocArray(_)))
        });
        let existing_is_arr = existing_in_target.is_some_and(|s| {
            s.flags.contains(VarFlags::ARRAY)
                || matches!(s.value, Some(Value::DenseArray(_) | Value::SparseArray(_)))
        });
        let existing_is_private =
            existing_in_target.is_some_and(|s| s.flags.contains(VarFlags::PRIVATE));
        let exists_in_target_slot = existing_in_target.is_some();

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
            write_builtin_stderr(
                state,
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
                Value::AssocArray(Box::default())
            } else if opts.array || is_local_special_arr {
                if is_local_special_arr && v.is_empty() {
                    Value::DenseArray(Vec::new())
                } else if is_bash {
                    Value::SparseArray(Box::new(std::collections::BTreeMap::from([(
                        0,
                        SmallBytes::from_slice(v),
                    )])))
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
            None if opts.assoc && !existing_is_assoc && !typeset_to_unset => {
                Some(Value::AssocArray(Box::default()))
            }
            None if opts.array && !existing_is_arr && !typeset_to_unset => {
                Some(Value::DenseArray(Vec::new()))
            }
            None => None,
        };

        if make_local {
            let exists_in_local = exists_in_target_slot;
            if !exists_in_local
                && check_local_special_decl(name_b, sym, val_opt.is_some(), opts, state, world)?
            {
                continue;
            }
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
            let (fmt_add, clear) = opts.format_flag_masks();
            let mut effective_add = opts.add_flags | fmt_add;
            if is_local_special_arr {
                effective_add |= VarFlags::ARRAY;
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
                    report_var_vm_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else {
                if let Err(err) = state.scopes.declare_local(sym, val_to_set, effective_add) {
                    report_var_state_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                    continue;
                }
                if !fmt_add.is_empty()
                    || !clear.is_empty()
                    || opts.justify_width.is_some()
                    || opts.add_flags.contains(VarFlags::UNIQUE)
                {
                    let _ = update_slot_flags(state, sym, fmt_add, clear, opts.justify_width, true);
                }
            }
        } else {
            let mode = state.policy.scope_mode;
            let already_exists = state.scopes.get(sym, mode).is_some();
            // Bash `-g` targets the global frame; Zsh `-g` only suppresses `local`, so it still
            // writes an enclosing function's local.
            let is_global_explicit =
                opts.global_flag == Some(true) && state.policy.dialect == osh_core::DialectId::Bash;
            if let Some(val) = initial_val {
                let policy = state.policy.clone();
                let scope = if is_global_explicit {
                    AssignScope::Global
                } else {
                    AssignScope::Default
                };
                if let Err(err) = state.scopes.set_var(sym, val, scope, &policy) {
                    report_var_state_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else if !already_exists {
                if opts.remove_flags.contains(VarFlags::HIDE_SPECIAL)
                    && materialize_unhidden_lazy_special(name_b, false, state, world)
                {
                    continue;
                }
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
            let (fmt_add, effective_remove) = opts.format_flag_masks();
            let effective_add = opts.add_flags | fmt_add;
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
                report_var_vm_err(state, world, cmd_name, &err);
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
